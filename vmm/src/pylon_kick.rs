// Copyright © 2026 CMKL-APEX
//
// SPDX-License-Identifier: Apache-2.0
//

//! `pylon-kick`: the PCI device that delivers Pylon revocations to the guest as interrupts
//! (`spec/06-guest-kick-path.md` §4.2).
//!
//! Each vCPU has one MSI-X vector, raised when `pylond` writes the vCPU's kick `EventFd` from
//! [`PylonVmmState`], which the VMM hands to `pylond` at registration. A relay thread waits
//! on the kick `EventFd`s and raises the vector, or, while the guest has masked it or hasn't
//! enabled MSI-X, sets its pending bit, which `MsixConfig` delivers once the guest unmasks it.
//! The `EventFd`s outlive the device: a rebooted VM gets a new device, and a new relay, for
//! the same `EventFd`s, and `pylond` keeps the ones it has.
//!
//! BAR0 holds the read-only identification registers and the park doorbell. BAR1 holds the
//! MSI-X table and pending bit array.
//!
//! A snapshot saves the device's PCI and MSI-X state and the guest's shared page; a restore
//! writes back what the guest wrote there (`spec/12-snapshot-restore.md` §3.3, §3.4).

use std::any::Any;
use std::os::fd::AsRawFd;
use std::sync::{Arc, Barrier, Mutex};
use std::{io, result, thread};

use log::{debug, error};
use pci::{
    MSIX_CONFIG_ID, MSIX_TABLE_ENTRY_SIZE, MsixCap, MsixConfig, MsixTableEntry,
    PCI_CONFIGURATION_ID, PciBarConfiguration, PciBarPrefetchable, PciBarRegionType, PciBdf,
    PciClassCode, PciConfiguration, PciDevice, PciDeviceError, PciHeaderType, PciSubclass,
    UNASSIGNED_BAR_ADDRESS,
};
use pylon_abi::{
    MAX_VCPUS, PYLON_ABI_VERSION, PYLON_KICK_BAR0_SIZE, PYLON_KICK_DEVICE_ID,
    PYLON_KICK_REG_ABI_VERSION, PYLON_KICK_REG_MAGIC, PYLON_KICK_REG_NUM_VCPUS,
    PYLON_KICK_REG_PARK_DOORBELL, PYLON_KICK_REG_SHM_GPA_HI, PYLON_KICK_REG_SHM_GPA_LO,
    PYLON_KICK_VENDOR_ID, PYLON_MAGIC,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use vm_device::Resource;
use vm_device::interrupt::{
    InterruptIndex, InterruptManager, InterruptSourceGroup, MsiIrqGroupConfig,
};
use vm_migration::{
    Migratable, MigratableError, Pausable, Snapshot, Snapshottable, Transportable, state_from_id,
};
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::pylon::{self, PylonVmmState};

/// BAR index of the identification registers and the park doorbell.
const REGISTERS_BAR: usize = 0;
/// BAR index of the MSI-X table and pending bit array.
const MSIX_BAR: usize = 1;
/// Size of the MSI-X BAR: the table in the first half, the pending bit array in the second.
const MSIX_BAR_SIZE: u64 = 0x1000;
const MSIX_TABLE_OFFSET: u64 = 0;
const MSIX_PBA_OFFSET: u64 = MSIX_BAR_SIZE / 2;

// One table entry per vCPU has to fit in the table's half of the BAR.
const _: () = assert!(MAX_VCPUS * MSIX_TABLE_ENTRY_SIZE <= MSIX_PBA_OFFSET as usize);

/// The relay's epoll token for its stop `EventFd`; a kick's token is its vector.
const STOP_TOKEN: u64 = u64::MAX;

#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to create the pylon-kick MSI-X interrupt group")]
    CreateInterruptGroup(#[source] io::Error),

    #[error("Failed to clone the kick EventFd of vCPU {0}")]
    CloneKick(u32, #[source] io::Error),

    #[error("Failed to start the pylon-kick relay thread")]
    StartRelay(#[source] io::Error),

    #[error("Failed to read the saved pylon-kick state")]
    RestoreState(#[source] MigratableError),

    #[error("Failed to restore the pylon-kick MSI-X state: {0}")]
    RestoreMsix(String),

    #[error("Failed to restore the Pylon shared page")]
    RestorePage(#[source] pylon::Error),
}

/// What a snapshot of the device holds besides its PCI and MSI-X state.
#[derive(Serialize, Deserialize)]
pub struct PylonKickState {
    /// The guest's shared page, `PylonVmmState::guest_page_bytes`.
    guest_page: Vec<u8>,
}

#[derive(Copy, Clone)]
enum PylonKickSubclass {
    Other = 0x80,
}

impl PciSubclass for PylonKickSubclass {
    fn get_register_value(&self) -> u8 {
        *self as u8
    }
}

/// Raises MSI-X `vector` for a kick, as a device does for its own interrupt: while the guest
/// has the vector or the whole function masked, or MSI-X disabled, it sets the vector's
/// pending bit instead, and `MsixConfig` delivers it when the guest unmasks the vector.
fn deliver_kick(
    msix_config: &Mutex<MsixConfig>,
    group: &dyn InterruptSourceGroup,
    vector: u16,
) -> io::Result<()> {
    let mut msix = msix_config.lock().unwrap();
    let masked = !msix.enabled()
        || msix.masked()
        || msix
            .table_entries
            .get(usize::from(vector))
            .is_none_or(MsixTableEntry::masked);
    if masked {
        msix.set_pba_bit(vector, false);
        return Ok(());
    }
    group.trigger(InterruptIndex::from(vector))
}

/// The thread that turns writes to the kick `EventFd`s into MSI-X interrupts. It inherits the
/// VMM thread's seccomp filter, as Pylon's session thread does. Dropping it stops the thread.
struct KickRelay {
    stop: EventFd,
    thread: Option<thread::JoinHandle<()>>,
}

impl KickRelay {
    /// Starts relaying `kicks`, each the kick `EventFd` for its vector.
    fn spawn(
        kicks: Vec<(u16, EventFd)>,
        msix_config: Arc<Mutex<MsixConfig>>,
        group: Arc<dyn InterruptSourceGroup>,
    ) -> io::Result<Self> {
        let stop = EventFd::new(libc::EFD_NONBLOCK)?;
        let epoll = Epoll::new()?;
        for (vector, kick) in &kicks {
            epoll.ctl(
                ControlOperation::Add,
                kick.as_raw_fd(),
                EpollEvent::new(EventSet::IN, u64::from(*vector)),
            )?;
        }
        epoll.ctl(
            ControlOperation::Add,
            stop.as_raw_fd(),
            EpollEvent::new(EventSet::IN, STOP_TOKEN),
        )?;

        let thread = thread::Builder::new()
            .name("pylon_kick".to_string())
            .spawn(move || {
                let mut events = vec![EpollEvent::default(); kicks.len() + 1];
                loop {
                    let ready = match epoll.wait(-1, &mut events) {
                        Ok(ready) => ready,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            error!("pylon-kick: the relay stopped: {e}");
                            return;
                        }
                    };
                    for event in &events[..ready] {
                        if event.data() == STOP_TOKEN {
                            return;
                        }
                        let Some((vector, kick)) = kicks
                            .iter()
                            .find(|(vector, _)| u64::from(*vector) == event.data())
                        else {
                            continue;
                        };
                        // The kick `EventFd`s don't block: another reader may have drained it.
                        if kick.read().is_ok()
                            && let Err(e) = deliver_kick(&msix_config, group.as_ref(), *vector)
                        {
                            error!("pylon-kick: failed to raise MSI-X vector {vector}: {e}");
                        }
                    }
                }
            })?;
        Ok(KickRelay {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for KickRelay {
    fn drop(&mut self) {
        if let Err(e) = self.stop.write(1) {
            error!("pylon-kick: failed to stop the relay: {e}");
            return;
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!("pylon-kick: the relay thread panicked");
        }
    }
}

/// The `pylon-kick` PCI device.
pub struct PylonKickDevice {
    id: String,
    bdf: PciBdf,
    num_vcpus: u32,
    shm_gpa: u64,
    configuration: PciConfiguration,
    msix_config: Arc<Mutex<MsixConfig>>,
    /// The VM's Pylon state, whose guest page a snapshot saves.
    pylon: Arc<PylonVmmState>,
    /// Relays kicks to the MSI-X vectors until the device is dropped, as at a reboot.
    relay: Option<KickRelay>,
}

impl PylonKickDevice {
    /// Creates the device for `state`'s VM. Its MSI-X vector *i* is raised by writing vCPU
    /// *i*'s kick `EventFd`. With `snapshot`, the device's own snapshot, it restores the saved
    /// PCI and MSI-X state and writes back the guest's part of the shared page.
    pub fn create(
        id: String,
        bdf: PciBdf,
        state: &Arc<PylonVmmState>,
        interrupt_manager: &dyn InterruptManager<GroupConfig = MsiIrqGroupConfig>,
        snapshot: Option<&Snapshot>,
    ) -> result::Result<Self, Error> {
        let num_vcpus = state.max_vcpus();
        let group = interrupt_manager
            .create_group(MsiIrqGroupConfig {
                base: 0,
                count: num_vcpus as InterruptIndex,
            })
            .map_err(Error::CreateInterruptGroup)?;
        let mut kicks = Vec::with_capacity(num_vcpus as usize);
        for vcpu_id in 0..num_vcpus {
            if let Some(kick) = state.kick_eventfd(vcpu_id) {
                let kick = kick.try_clone().map_err(|e| Error::CloneKick(vcpu_id, e))?;
                kicks.push((vcpu_id as u16, kick));
            }
        }

        let mut device = Self::new(
            id,
            bdf,
            Arc::clone(state),
            state.config().gpa,
            Arc::clone(&group),
            snapshot,
        )?;
        device.relay = Some(
            KickRelay::spawn(kicks, Arc::clone(&device.msix_config), group)
                .map_err(Error::StartRelay)?,
        );
        Ok(device)
    }

    fn new(
        id: String,
        bdf: PciBdf,
        pylon: Arc<PylonVmmState>,
        shm_gpa: u64,
        interrupt_group: Arc<dyn InterruptSourceGroup>,
        snapshot: Option<&Snapshot>,
    ) -> result::Result<Self, Error> {
        let num_vcpus = pylon.max_vcpus();
        let msix_state = state_from_id(snapshot, MSIX_CONFIG_ID).map_err(Error::RestoreState)?;
        let pci_state =
            state_from_id(snapshot, PCI_CONFIGURATION_ID).map_err(Error::RestoreState)?;
        let msix_config = Arc::new(Mutex::new(
            MsixConfig::new(num_vcpus as u16, interrupt_group, bdf.into(), msix_state)
                .map_err(|e| Error::RestoreMsix(e.to_string()))?,
        ));
        let configuration = PciConfiguration::new(
            PYLON_KICK_VENDOR_ID,
            PYLON_KICK_DEVICE_ID,
            0x1,
            PciClassCode::BaseSystemPeripheral,
            &PylonKickSubclass::Other,
            None,
            PciHeaderType::Device,
            PYLON_KICK_VENDOR_ID,
            PYLON_KICK_DEVICE_ID,
            Some(Arc::clone(&msix_config)),
            pci_state,
        );

        if let Some(snapshot) = snapshot {
            let state: PylonKickState = snapshot.to_state().map_err(Error::RestoreState)?;
            pylon
                .restore_guest_page(&state.guest_page)
                .map_err(Error::RestorePage)?;
        }

        Ok(PylonKickDevice {
            id,
            bdf,
            num_vcpus,
            shm_gpa,
            configuration,
            msix_config,
            pylon,
            relay: None,
        })
    }

    fn register(&self, offset: u64) -> u32 {
        match offset {
            PYLON_KICK_REG_MAGIC => PYLON_MAGIC as u32,
            PYLON_KICK_REG_ABI_VERSION => PYLON_ABI_VERSION,
            PYLON_KICK_REG_NUM_VCPUS => self.num_vcpus,
            PYLON_KICK_REG_SHM_GPA_LO => self.shm_gpa as u32,
            PYLON_KICK_REG_SHM_GPA_HI => (self.shm_gpa >> 32) as u32,
            _ => 0,
        }
    }

    fn read_registers(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            let offset = offset + i as u64;
            *byte = self.register(offset & !3).to_le_bytes()[(offset & 3) as usize];
        }
    }

    fn write_registers(&self, offset: u64, data: &[u8]) {
        // The exit that brought the write here is the doorbell; the post-exit hook in
        // `vmm/src/cpu.rs` parks the vCPU. Blocking here would hold the device's lock and
        // serialize every vCPU that touches the device (spec 06 §4.3).
        if offset == PYLON_KICK_REG_PARK_DOORBELL {
            let mut value = [0u8; 4];
            let len = data.len().min(value.len());
            value[..len].copy_from_slice(&data[..len]);
            debug!(
                "pylon-kick: park doorbell from vCPU {}",
                u32::from_le_bytes(value)
            );
        }
    }
}

impl PciDevice for PylonKickDevice {
    fn write_config_register(
        &mut self,
        reg_idx: usize,
        offset: u64,
        data: &[u8],
    ) -> Option<Arc<Barrier>> {
        self.configuration
            .write_config_register(reg_idx, offset, data);
        None
    }

    fn read_config_register(&mut self, reg_idx: usize) -> u32 {
        self.configuration.read_reg(reg_idx)
    }

    fn bar_address(&self, bar_idx: usize) -> Option<u64> {
        self.configuration.bar_address(bar_idx)
    }

    fn configure_bars(
        &mut self,
        resources: Option<Vec<Resource>>,
    ) -> result::Result<Vec<PciBarConfiguration>, PciDeviceError> {
        // A restored device keeps the addresses the guest saw, and its configuration space
        // already has the BARs and the MSI-X capability. A new one leaves its BARs for the
        // guest to place.
        let restoring = resources.is_some();
        let base = |idx: usize| -> result::Result<u64, PciDeviceError> {
            let Some(resources) = &resources else {
                return Ok(UNASSIGNED_BAR_ADDRESS);
            };
            resources
                .iter()
                .find_map(|resource| match resource {
                    Resource::PciBar { index, base, .. } if *index == idx => Some(*base),
                    _ => None,
                })
                .ok_or(PciDeviceError::MissingResource(idx))
        };
        let mut bars = Vec::new();
        for (idx, size) in [
            (REGISTERS_BAR, PYLON_KICK_BAR0_SIZE),
            (MSIX_BAR, MSIX_BAR_SIZE),
        ] {
            let addr = base(idx)?;
            let bar = PciBarConfiguration::default()
                .set_index(idx)
                .set_address(addr)
                .set_size(size)
                .set_region_type(PciBarRegionType::Memory32BitRegion)
                .set_prefetchable(PciBarPrefetchable::NotPrefetchable);
            if !restoring {
                self.configuration
                    .add_pci_bar(&bar)
                    .map_err(|e| PciDeviceError::IoRegistrationFailed(addr, e))?;
            }
            bars.push(bar);
        }
        if restoring {
            return Ok(bars);
        }

        let msix_cap = MsixCap::new(
            MSIX_BAR as u8,
            self.num_vcpus as u16,
            MSIX_TABLE_OFFSET as u32,
            MSIX_BAR as u8,
            MSIX_PBA_OFFSET as u32,
        );
        self.configuration
            .add_capability(&msix_cap)
            .map_err(PciDeviceError::CapabilitiesSetup)?;
        Ok(bars)
    }

    fn read_bar(&mut self, bar_idx: usize, offset: u64, data: &mut [u8]) {
        match bar_idx {
            REGISTERS_BAR => self.read_registers(offset, data),
            MSIX_BAR if offset < MSIX_PBA_OFFSET => self
                .msix_config
                .lock()
                .unwrap()
                .read_table(offset - MSIX_TABLE_OFFSET, data),
            MSIX_BAR => self
                .msix_config
                .lock()
                .unwrap()
                .read_pba(offset - MSIX_PBA_OFFSET, data),
            _ => data.fill(0),
        }
    }

    fn write_bar(&mut self, bar_idx: usize, offset: u64, data: &[u8]) -> Option<Arc<Barrier>> {
        match bar_idx {
            REGISTERS_BAR => self.write_registers(offset, data),
            MSIX_BAR if offset < MSIX_PBA_OFFSET => self
                .msix_config
                .lock()
                .unwrap()
                .write_table(offset - MSIX_TABLE_OFFSET, data),
            MSIX_BAR => self
                .msix_config
                .lock()
                .unwrap()
                .write_pba(offset - MSIX_PBA_OFFSET, data),
            _ => {}
        }
        None
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn id(&self) -> Option<String> {
        Some(self.id.clone())
    }

    fn bdf(&self) -> PciBdf {
        self.bdf
    }
}

impl Pausable for PylonKickDevice {}

impl Snapshottable for PylonKickDevice {
    fn id(&self) -> String {
        self.id.clone()
    }

    /// Saves the guest's shared page with the PCI and MSI-X state. Not `pylond`'s
    /// registration or the core assignment: a restored VM registers as a new one
    /// (`spec/12-snapshot-restore.md` §3.3). Migration is refused before it gets here (§3.6).
    fn snapshot(&mut self) -> result::Result<Snapshot, MigratableError> {
        let mut snapshot = Snapshot::new_from_state(&PylonKickState {
            guest_page: self.pylon.guest_page_bytes(),
        })?;
        snapshot.add_snapshot(self.configuration.id(), self.configuration.snapshot()?);
        let mut msix_config = self.msix_config.lock().unwrap();
        snapshot.add_snapshot(msix_config.id(), msix_config.snapshot()?);
        Ok(snapshot)
    }
}

impl Transportable for PylonKickDevice {}
impl Migratable for PylonKickDevice {}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use pylon_abi::PCPU_UNASSIGNED;
    use vm_device::PciBarType;
    use vm_device::interrupt::InterruptSourceConfig;

    use super::*;
    #[cfg(all(any(target_arch = "x86_64", target_arch = "aarch64"), feature = "kvm"))]
    use crate::interrupt::MsiInterruptManager;
    use crate::pylon::PylonConfig;

    const NUM_VCPUS: u32 = 4;
    const SHM_GPA: u64 = 0x1_FEDF_0000;

    /// Counts the interrupts raised on each vector.
    #[derive(Default)]
    struct TestInterruptSourceGroup {
        triggered: [AtomicUsize; NUM_VCPUS as usize],
    }

    impl TestInterruptSourceGroup {
        fn triggered(&self, vector: usize) -> usize {
            self.triggered[vector].load(Ordering::Acquire)
        }
    }

    impl InterruptSourceGroup for TestInterruptSourceGroup {
        fn trigger(&self, index: InterruptIndex) -> io::Result<()> {
            self.triggered[index as usize].fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn notifier(&self, _index: InterruptIndex) -> io::Result<Option<EventFd>> {
            Ok(None)
        }
        fn update(
            &self,
            _index: InterruptIndex,
            _config: InterruptSourceConfig,
            _masked: bool,
            _set_gsi: bool,
        ) -> io::Result<()> {
            Ok(())
        }
        fn set_gsi(&self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Hands out one `TestInterruptSourceGroup`.
    struct TestInterruptManager(Arc<TestInterruptSourceGroup>);

    impl InterruptManager for TestInterruptManager {
        type GroupConfig = MsiIrqGroupConfig;

        fn create_group(
            &self,
            _config: MsiIrqGroupConfig,
        ) -> io::Result<Arc<dyn InterruptSourceGroup>> {
            Ok(Arc::clone(&self.0) as _)
        }
    }

    /// A VM's Pylon state with `NUM_VCPUS` vCPUs.
    fn pylon_state(vm_id: u64) -> Arc<PylonVmmState> {
        let config = PylonConfig::parse(&format!("vm_id={vm_id},park=vmm")).unwrap();
        PylonVmmState::new(&config, NUM_VCPUS, NUM_VCPUS).unwrap()
    }

    /// Returns a device with its BARs configured, and the group that counts its interrupts.
    fn device() -> (PylonKickDevice, Arc<TestInterruptSourceGroup>) {
        let (device, group, _) = device_for(pylon_state(1), None, None);
        (device, group)
    }

    /// Like `device`, for `pylon`, restored from `snapshot` with the BARs at `resources`. Also
    /// returns the BARs' addresses.
    fn device_for(
        pylon: Arc<PylonVmmState>,
        snapshot: Option<&Snapshot>,
        resources: Option<Vec<Resource>>,
    ) -> (PylonKickDevice, Arc<TestInterruptSourceGroup>, [u64; 2]) {
        let group = Arc::new(TestInterruptSourceGroup::default());
        let mut device = PylonKickDevice::new(
            "kick".to_string(),
            PciBdf::new(0, 0, 5, 0),
            pylon,
            SHM_GPA,
            Arc::clone(&group) as _,
            snapshot,
        )
        .unwrap();
        let bars = device.configure_bars(resources).unwrap();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].idx(), REGISTERS_BAR);
        assert_eq!(bars[1].idx(), MSIX_BAR);
        (device, group, [bars[0].addr(), bars[1].addr()])
    }

    fn read_u32(device: &mut PylonKickDevice, bar: usize, offset: u64) -> u32 {
        let mut data = [0u8; 4];
        device.read_bar(bar, offset, &mut data);
        u32::from_le_bytes(data)
    }

    #[test]
    fn registers_identify_the_device_and_the_shared_page() {
        let (mut device, _) = device();

        assert_eq!(
            read_u32(&mut device, REGISTERS_BAR, PYLON_KICK_REG_MAGIC),
            PYLON_MAGIC as u32
        );
        assert_eq!(
            read_u32(&mut device, REGISTERS_BAR, PYLON_KICK_REG_ABI_VERSION),
            PYLON_ABI_VERSION
        );
        assert_eq!(
            read_u32(&mut device, REGISTERS_BAR, PYLON_KICK_REG_NUM_VCPUS),
            NUM_VCPUS
        );
        assert_eq!(
            read_u32(&mut device, REGISTERS_BAR, PYLON_KICK_REG_SHM_GPA_LO),
            0xFEDF_0000
        );
        assert_eq!(
            read_u32(&mut device, REGISTERS_BAR, PYLON_KICK_REG_SHM_GPA_HI),
            1
        );
        assert_eq!(
            read_u32(&mut device, REGISTERS_BAR, PYLON_KICK_REG_PARK_DOORBELL),
            0
        );
        assert_eq!(read_u32(&mut device, REGISTERS_BAR, 0x800), 0);

        // Narrower and wider reads see the same little-endian registers.
        let mut byte = [0u8; 1];
        device.read_bar(REGISTERS_BAR, PYLON_KICK_REG_MAGIC + 1, &mut byte);
        assert_eq!(byte[0], (PYLON_MAGIC >> 8) as u8);
        let mut gpa = [0u8; 8];
        device.read_bar(REGISTERS_BAR, PYLON_KICK_REG_SHM_GPA_LO, &mut gpa);
        assert_eq!(u64::from_le_bytes(gpa), SHM_GPA);
    }

    #[test]
    fn doorbell_writes_change_nothing() {
        let (mut device, _) = device();

        assert!(
            device
                .write_bar(
                    REGISTERS_BAR,
                    PYLON_KICK_REG_PARK_DOORBELL,
                    &2u32.to_le_bytes()
                )
                .is_none()
        );
        device.write_bar(
            REGISTERS_BAR,
            PYLON_KICK_REG_NUM_VCPUS,
            &99u32.to_le_bytes(),
        );
        assert_eq!(
            read_u32(&mut device, REGISTERS_BAR, PYLON_KICK_REG_NUM_VCPUS),
            NUM_VCPUS
        );
    }

    #[test]
    fn config_space_has_the_ids_and_an_msix_capability_in_bar1() {
        let (mut device, _) = device();
        let ids = u32::from(PYLON_KICK_VENDOR_ID) | (u32::from(PYLON_KICK_DEVICE_ID) << 16);
        assert_eq!(device.read_config_register(0), ids);
        // Subsystem vendor and subsystem ID, at 0x2C.
        assert_eq!(device.read_config_register(11), ids);

        // Walk the capability list (pointer at 0x34) to the MSI-X capability (ID 0x11).
        let mut cap = (device.read_config_register(13) & 0xfc) as usize;
        let msix = loop {
            assert_ne!(cap, 0, "no MSI-X capability");
            let header = device.read_config_register(cap / 4);
            if header & 0xff == 0x11 {
                break cap;
            }
            cap = ((header >> 8) & 0xfc) as usize;
        };
        let header = device.read_config_register(msix / 4);
        assert_eq!((header >> 16) & 0x7ff, NUM_VCPUS - 1, "table size");
        let table = device.read_config_register(msix / 4 + 1);
        assert_eq!(table, MSIX_TABLE_OFFSET as u32 | MSIX_BAR as u32);
        let pba = device.read_config_register(msix / 4 + 2);
        assert_eq!(pba, MSIX_PBA_OFFSET as u32 | MSIX_BAR as u32);
    }

    #[test]
    fn msix_table_and_pba_live_in_bar1() {
        let (mut device, _) = device();

        // Entry 2's message address, then read it back through the BAR.
        let entry = 2 * MSIX_TABLE_ENTRY_SIZE as u64;
        device.write_bar(MSIX_BAR, entry, &0xFEE0_0000u32.to_le_bytes());
        assert_eq!(read_u32(&mut device, MSIX_BAR, entry), 0xFEE0_0000);
        assert_eq!(
            device.msix_config.lock().unwrap().table_entries[2].msg_addr_lo,
            0xFEE0_0000
        );
        // Vector control starts masked.
        assert_eq!(read_u32(&mut device, MSIX_BAR, entry + 12), 1);
        assert_eq!(read_u32(&mut device, MSIX_BAR, MSIX_PBA_OFFSET), 0);

        // The register BAR is unaffected.
        assert_eq!(
            read_u32(&mut device, REGISTERS_BAR, PYLON_KICK_REG_MAGIC),
            PYLON_MAGIC as u32
        );
    }

    /// Writes the MSI-X message control register through config space.
    fn set_msix_control(device: &mut PylonKickDevice, value: u16) {
        let mut cap = (device.read_config_register(13) & 0xfc) as usize;
        while device.read_config_register(cap / 4) & 0xff != 0x11 {
            cap = ((device.read_config_register(cap / 4) >> 8) & 0xfc) as usize;
        }
        device.write_config_register(cap / 4, 2, &value.to_le_bytes());
    }

    /// Programs vector `vector` with a message and leaves it unmasked.
    fn unmask_vector(device: &mut PylonKickDevice, vector: u64) {
        let entry = vector * MSIX_TABLE_ENTRY_SIZE as u64;
        device.write_bar(MSIX_BAR, entry, &0xFEE0_0000u32.to_le_bytes());
        device.write_bar(MSIX_BAR, entry + 4, &0u32.to_le_bytes());
        device.write_bar(MSIX_BAR, entry + 8, &0x30u32.to_le_bytes());
        device.write_bar(MSIX_BAR, entry + 12, &0u32.to_le_bytes());
    }

    fn pending(device: &mut PylonKickDevice) -> u32 {
        read_u32(device, MSIX_BAR, MSIX_PBA_OFFSET)
    }

    /// A kick raises its vector only while the guest has MSI-X enabled and the vector and the
    /// function unmasked. Otherwise it leaves the vector pending, and the guest's unmask
    /// raises it.
    #[test]
    fn a_kick_waits_while_its_vector_is_masked() {
        let (mut device, group) = device();
        let kick = |device: &PylonKickDevice| {
            deliver_kick(&device.msix_config, group.as_ref(), 1).unwrap();
        };

        // MSI-X disabled: pending.
        unmask_vector(&mut device, 1);
        kick(&device);
        assert_eq!((group.triggered(1), pending(&mut device)), (0, 0b10));

        // Enabled with the function masked: still pending. Clearing the function mask
        // raises it.
        set_msix_control(&mut device, (1 << 15) | (1 << 14));
        kick(&device);
        assert_eq!(group.triggered(1), 0);
        set_msix_control(&mut device, 1 << 15);
        assert_eq!((group.triggered(1), pending(&mut device)), (1, 0));

        // Enabled and unmasked: raised at once.
        kick(&device);
        assert_eq!(group.triggered(1), 2);

        // The vector masked: pending, then raised by the unmask.
        let control = MSIX_TABLE_ENTRY_SIZE as u64 + 12;
        device.write_bar(MSIX_BAR, control, &1u32.to_le_bytes());
        kick(&device);
        assert_eq!((group.triggered(1), pending(&mut device)), (2, 0b10));
        device.write_bar(MSIX_BAR, control, &0u32.to_le_bytes());
        assert_eq!((group.triggered(1), pending(&mut device)), (3, 0));

        // Another vector is untouched.
        assert_eq!(group.triggered(2), 0);
    }

    /// Waits up to a second for `done`.
    fn wait_for(done: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while !done() {
            if start.elapsed() > Duration::from_secs(1) {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }

    /// `pylond` writes a vCPU's kick `EventFd`; the relay raises that vCPU's vector. Once the
    /// device is dropped, as at a reboot, nothing reads the `EventFd` any more, and the next
    /// device's relay takes over.
    #[test]
    fn the_relay_raises_the_kicked_vcpus_vector_until_the_device_goes() {
        let state = pylon_state(1);
        let group = Arc::new(TestInterruptSourceGroup::default());
        let manager = TestInterruptManager(Arc::clone(&group));
        let mut device = PylonKickDevice::create(
            "kick".to_string(),
            PciBdf::new(0, 0, 5, 0),
            &state,
            &manager,
            None,
        )
        .unwrap();
        device.configure_bars(None).unwrap();
        unmask_vector(&mut device, 3);
        set_msix_control(&mut device, 1 << 15);

        let kick = state.kick_eventfd(3).unwrap();
        kick.write(1).unwrap();
        assert!(
            wait_for(|| group.triggered(3) == 1),
            "the kick raised vector 3"
        );
        assert_eq!(group.triggered(0), 0);

        drop(device);
        kick.write(1).unwrap();
        thread::sleep(Duration::from_millis(20));
        assert_eq!(group.triggered(3), 1);
        assert_eq!(kick.read().unwrap(), 1, "no relay read the kick");

        let mut rebooted = PylonKickDevice::create(
            "kick".to_string(),
            PciBdf::new(0, 0, 5, 0),
            &state,
            &manager,
            None,
        )
        .unwrap();
        rebooted.configure_bars(None).unwrap();
        unmask_vector(&mut rebooted, 3);
        set_msix_control(&mut rebooted, 1 << 15);
        kick.write(1).unwrap();
        assert!(
            wait_for(|| group.triggered(3) == 2),
            "the new relay raised it"
        );
    }

    /// Whether `fd` has something to read, without reading it.
    #[cfg(all(any(target_arch = "x86_64", target_arch = "aarch64"), feature = "kvm"))]
    fn readable(fd: &EventFd) -> bool {
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid pollfd for one descriptor that outlives the call.
        let ret = unsafe { libc::poll(&mut pfd, 1, 0) };
        assert!(ret >= 0, "poll: {}", io::Error::last_os_error());
        ret == 1
    }

    /// Hands out real MSI groups and keeps the last one, so a test can watch its irqfds.
    #[cfg(all(any(target_arch = "x86_64", target_arch = "aarch64"), feature = "kvm"))]
    struct RecordingInterruptManager {
        inner: MsiInterruptManager,
        group: Mutex<Option<Arc<dyn InterruptSourceGroup>>>,
    }

    #[cfg(all(any(target_arch = "x86_64", target_arch = "aarch64"), feature = "kvm"))]
    impl InterruptManager for RecordingInterruptManager {
        type GroupConfig = MsiIrqGroupConfig;

        fn create_group(
            &self,
            config: MsiIrqGroupConfig,
        ) -> io::Result<Arc<dyn InterruptSourceGroup>> {
            let group = self.inner.create_group(config)?;
            *self.group.lock().unwrap() = Some(Arc::clone(&group));
            Ok(group)
        }
    }

    /// With a real KVM VM: a kick reaches KVM through the vector's irqfd once the guest has
    /// enabled MSI-X and unmasked the vector. KVM consumes the irqfd's count as it delivers
    /// the message, so the irqfd reads empty. Before that, and while the vector is masked or
    /// MSI-X disabled, the kick leaves the vector pending. On aarch64 the vector's message
    /// goes to the GICv3 ITS (`spec/07-aarch64-support.md` §4.7).
    #[cfg(all(any(target_arch = "x86_64", target_arch = "aarch64"), feature = "kvm"))]
    #[test]
    fn kicks_reach_kvm_once_the_guest_enables_the_vector() {
        #[cfg(target_arch = "aarch64")]
        use devices::gic::Gic;
        use hypervisor::HypervisorVmConfig;
        #[cfg(target_arch = "x86_64")]
        use vm_allocator::GsiApic;
        use vm_allocator::SystemAllocator;
        use vm_memory::GuestAddress;

        let Ok(hv) = hypervisor::new() else {
            eprintln!("Skipping real KVM test because /dev/kvm is not accessible");
            return;
        };
        let vm = hv
            .create_vm(HypervisorVmConfig::default())
            .expect("failed to create KVM VM");
        // Vector 1's message: a fixed interrupt to vector 0x30 on APIC 0 on x86_64; on
        // aarch64, event 1 written to the ITS's GITS_TRANSLATER, with the device ID that
        // the routing takes from the device's BDF.
        #[cfg(target_arch = "x86_64")]
        let (msg_addr, msg_data) = {
            vm.create_irq_chip().unwrap();
            (0xFEE0_0000u64, 0x30u32)
        };
        #[cfg(target_arch = "aarch64")]
        let (_vcpus, _gic, msg_addr, msg_data) = {
            // KVM sets up the vGIC for the vCPUs that exist when it is created.
            let vcpus: Vec<_> = (0..2).map(|i| vm.create_vcpu(i, None).unwrap()).collect();
            let config = Gic::create_config(2, None).unwrap();
            let gic = vm.create_vgic(&config).unwrap();
            (vcpus, gic, config.msi_addr + 0x1_0040, 1u32)
        };
        let allocator = Arc::new(Mutex::new(
            SystemAllocator::new(
                GuestAddress(0x1000_0000),
                0x1000_0000,
                GuestAddress(0x2000_0000),
                0x1000_0000,
                #[cfg(target_arch = "x86_64")]
                &[GsiApic::new(0, 24)],
                #[cfg(target_arch = "aarch64")]
                arch::IRQ_BASE,
            )
            .unwrap(),
        ));
        let manager = RecordingInterruptManager {
            inner: MsiInterruptManager::new(allocator, Arc::clone(&vm)),
            group: Mutex::new(None),
        };

        let cfg = PylonConfig::parse("park=vmm").unwrap();
        let state = PylonVmmState::new(&cfg, 2, 2).unwrap();
        let mut device = PylonKickDevice::create(
            "kick".to_string(),
            PciBdf::new(0, 0, 5, 0),
            &state,
            &manager,
            None,
        )
        .unwrap();
        device.configure_bars(None).unwrap();
        let irqfd = manager
            .group
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .notifier(1)
            .unwrap()
            .unwrap();
        let kick = state.kick_eventfd(1).unwrap();
        // Kicks vCPU 1 and waits for the relay to take the kick.
        let kick_and_wait = || {
            kick.write(1).unwrap();
            assert!(wait_for(|| !readable(kick)), "the relay took the kick");
        };

        // Vector 1, unmasked, while MSI-X is off.
        let entry = MSIX_TABLE_ENTRY_SIZE as u64;
        device.write_bar(MSIX_BAR, entry, &(msg_addr as u32).to_le_bytes());
        device.write_bar(
            MSIX_BAR,
            entry + 4,
            &((msg_addr >> 32) as u32).to_le_bytes(),
        );
        device.write_bar(MSIX_BAR, entry + 8, &msg_data.to_le_bytes());
        device.write_bar(MSIX_BAR, entry + 12, &0u32.to_le_bytes());

        kick_and_wait();
        assert_eq!(
            pending(&mut device),
            0b10,
            "a kick before MSI-X is enabled waits"
        );
        assert!(!readable(&irqfd));

        // Enabled: the kick goes to the irqfd, and KVM takes it from there.
        set_msix_control(&mut device, 1 << 15);
        kick_and_wait();
        assert!(!readable(&irqfd), "KVM's irqfd took the kick");

        // Masking the vector leaves the next kick pending, and unmasking it delivers it.
        device.write_bar(MSIX_BAR, entry + 12, &1u32.to_le_bytes());
        kick_and_wait();
        assert_eq!(
            pending(&mut device),
            0b10,
            "a kick to a masked vector waits"
        );
        device.write_bar(MSIX_BAR, entry + 12, &0u32.to_le_bytes());
        assert_eq!(pending(&mut device), 0, "the unmask delivered it");
        assert!(!readable(&irqfd), "KVM's irqfd took it");

        // Disabling MSI-X takes the irqfd out of KVM: a kick is left pending.
        set_msix_control(&mut device, 0);
        kick_and_wait();
        assert_eq!(
            pending(&mut device),
            0b10,
            "a kick with MSI-X disabled waits"
        );
    }

    /// A snapshot keeps the guest's view of the device: its configuration space, its MSI-X
    /// state and what it wrote in the shared page. A fork restored from it under another
    /// `vm_id` gets that back, and starts the VMM's and `pylond`'s fields over
    /// (`spec/12-snapshot-restore.md` §3.3, §3.4).
    #[test]
    fn a_snapshot_restores_the_guests_view_under_a_new_vm_id() {
        let parent = pylon_state(1);
        let (mut device, _, _) = device_for(Arc::clone(&parent), None, None);
        // Where the guest put the BARs, as the device tree records them.
        let (bar0, bar1) = (0xc000_0000, 0xc000_1000);
        set_msix_control(&mut device, 0x8000);
        let page = parent.shared_page();
        page.telemetry.guest_heartbeat.store(77, Ordering::Release);
        page.telemetry.runnable_threads.store(3, Ordering::Release);
        page.vcpus[2]
            .in_critical_section
            .store(1, Ordering::Release);
        page.vcpus[1].assigned_pcpu.store(5, Ordering::Release);
        page.vcpus[1].revoke_requested.store(1, Ordering::Release);
        page.vcpus[1].yield_count.store(9, Ordering::Release);

        // As in a snapshot's state.json.
        let snapshot = Snapshottable::snapshot(&mut device).unwrap();
        let snapshot: Snapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();

        let fork = pylon_state(2);
        let resources = vec![
            Resource::PciBar {
                index: REGISTERS_BAR,
                base: bar0,
                size: PYLON_KICK_BAR0_SIZE,
                type_: PciBarType::Mmio32,
                prefetchable: false,
            },
            Resource::PciBar {
                index: MSIX_BAR,
                base: bar1,
                size: MSIX_BAR_SIZE,
                type_: PciBarType::Mmio32,
                prefetchable: false,
            },
        ];
        let (mut restored, _, bars) =
            device_for(Arc::clone(&fork), Some(&snapshot), Some(resources));
        assert_eq!(bars, [bar0, bar1]);
        for reg in 0..64 {
            assert_eq!(
                restored.read_config_register(reg),
                device.read_config_register(reg),
                "config register {reg}"
            );
        }
        assert_eq!(
            read_u32(&mut restored, REGISTERS_BAR, PYLON_KICK_REG_MAGIC),
            PYLON_MAGIC as u32
        );

        let page = fork.shared_page();
        assert_eq!(page.header.vm_id.load(Ordering::Acquire), 2);
        assert_eq!(page.telemetry.guest_heartbeat.load(Ordering::Acquire), 77);
        assert_eq!(page.telemetry.runnable_threads.load(Ordering::Acquire), 3);
        assert_eq!(page.vcpus[2].in_critical_section.load(Ordering::Acquire), 1);
        assert_eq!(
            page.vcpus[1].assigned_pcpu.load(Ordering::Acquire),
            PCPU_UNASSIGNED
        );
        assert_eq!(page.vcpus[1].revoke_requested.load(Ordering::Acquire), 0);
        assert_eq!(page.vcpus[1].yield_count.load(Ordering::Acquire), 0);
    }

    /// A saved page of the wrong size isn't written back.
    #[test]
    fn a_saved_page_of_the_wrong_size_is_refused() {
        let snapshot = Snapshot::new_from_state(&PylonKickState {
            guest_page: vec![0; 100],
        })
        .unwrap();
        assert!(matches!(
            PylonKickDevice::new(
                "kick".to_string(),
                PciBdf::new(0, 0, 5, 0),
                pylon_state(1),
                SHM_GPA,
                Arc::new(TestInterruptSourceGroup::default()),
                Some(&snapshot),
            ),
            Err(Error::RestorePage(pylon::Error::SavedPageSize(100)))
        ));
    }
}
