// Copyright © 2026 CMKL-APEX
//
// SPDX-License-Identifier: Apache-2.0
//

//! `pylon-kick`: the PCI device that delivers Pylon revocations to the guest as interrupts
//! (`spec/06-guest-kick-path.md` §4.2).
//!
//! Each vCPU has one MSI-X vector. The device hands `pylond`, through [`PylonVmmState`], the
//! vectors' `irqfd`s as the vCPUs' kick `EventFd`s, so a kick from `pylond` is injected by
//! KVM, with no VMM thread on the way. While the guest hasn't enabled a vector, or has masked
//! it, the vector's `irqfd` is out of KVM: a kick waits in it, and KVM injects it once the
//! guest unmasks the vector. A rebooted or restored VM gets a new device with new `irqfd`s,
//! which replace the old ones in `pylond`.
//!
//! BAR0 holds the read-only identification registers and the park doorbell. BAR1 holds the
//! MSI-X table and pending bit array. BAR2 is memory: the guest's shared page, mapped where the
//! guest places the BAR. A VM that came running from a VMM up to v0.0.13 has no BAR2, as its
//! guest uses the page at a fixed address; it gets one when it reboots.
//!
//! A snapshot saves the device's PCI and MSI-X state and the guest's shared page; a restore
//! writes back what the guest wrote there (`spec/12-snapshot-restore.md` §3.3, §3.4).

use std::any::Any;
use std::sync::{Arc, Barrier, Mutex};
use std::{io, result};

use log::{debug, error};
use pci::{
    MSIX_CONFIG_ID, MSIX_TABLE_ENTRY_SIZE, MsixCap, MsixConfig, PCI_CONFIGURATION_ID,
    PciBarConfiguration, PciBarPrefetchable, PciBarRegion, PciBarRegionType, PciBdf, PciClassCode,
    PciConfiguration, PciDevice, PciDeviceError, PciSubclass, UNASSIGNED_BAR_ADDRESS,
};
use pylon_abi::{
    MAX_VCPUS, PYLON_ABI_VERSION, PYLON_KICK_BAR0_SIZE, PYLON_KICK_DEVICE_ID, PYLON_KICK_PAGE_BAR,
    PYLON_KICK_PAGE_BAR_SIZE, PYLON_KICK_REG_ABI_VERSION, PYLON_KICK_REG_MAGIC,
    PYLON_KICK_REG_NUM_VCPUS, PYLON_KICK_REG_PARK_DOORBELL, PYLON_KICK_REG_SHM_GPA_HI,
    PYLON_KICK_REG_SHM_GPA_LO, PYLON_KICK_VENDOR_ID, PYLON_MAGIC,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use vm_allocator::MemorySlotAllocator;
use vm_device::Resource;
use vm_device::interrupt::{
    InterruptIndex, InterruptManager, InterruptSourceConfig, InterruptSourceGroup,
    MsiIrqGroupConfig, MsiIrqSourceConfig,
};
use vm_memory::GuestAddress;
use vm_migration::{
    Migratable, MigratableError, Pausable, Snapshot, Snapshottable, Transportable, state_from_id,
};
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

#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to create the pylon-kick MSI-X interrupt group")]
    CreateInterruptGroup(#[source] io::Error),

    #[error("Failed to get the irqfd of MSI-X vector {0}")]
    Irqfd(u32, #[source] io::Error),

    #[error("MSI-X vector {0} has no irqfd")]
    NoIrqfd(u32),

    #[error("Failed to read the saved pylon-kick state")]
    RestoreState(#[source] MigratableError),

    #[error("Failed to restore the pylon-kick MSI-X state: {0}")]
    RestoreMsix(String),

    #[error("Failed to restore the Pylon shared page")]
    RestorePage(#[source] pylon::Error),

    #[error("Failed to create the Pylon shared page's BAR")]
    PageBar(#[source] pylon::Error),
}

/// Where the guest finds the shared page.
pub enum SharedPage {
    /// In `PYLON_KICK_PAGE_BAR`, made of these regions.
    Bar([PciBarRegion; 2]),
    /// At this address, where the memory manager mapped it (`PylonConfig::gpa`).
    Fixed(u64),
}

impl SharedPage {
    pub fn new(
        state: &PylonVmmState,
        vm: &Arc<dyn hypervisor::Vm>,
        memory_slots: &Arc<MemorySlotAllocator>,
    ) -> result::Result<Self, Error> {
        match state.fixed_gpa() {
            Some(gpa) => Ok(Self::Fixed(gpa)),
            None => state
                .bar_regions(vm, memory_slots)
                .map(Self::Bar)
                .map_err(Error::PageBar),
        }
    }

    /// The page's guest physical address, or 0 while it isn't mapped.
    fn gpa(&self) -> u64 {
        match self {
            Self::Bar([page, _]) => page.guest_address().map_or(0, |gpa| gpa.0),
            Self::Fixed(gpa) => *gpa,
        }
    }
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

/// The `pylon-kick` PCI device.
pub struct PylonKickDevice {
    id: String,
    bdf: PciBdf,
    num_vcpus: u32,
    page: SharedPage,
    configuration: PciConfiguration,
    msix_config: Arc<Mutex<MsixConfig>>,
    interrupt_group: Arc<dyn InterruptSourceGroup>,
    /// The VM's Pylon state, whose guest page a snapshot saves.
    pylon: Arc<PylonVmmState>,
}

impl PylonKickDevice {
    /// Creates the device for `state`'s VM, and makes its MSI-X `irqfd`s the vCPUs' kick
    /// `EventFd`s, so that `pylond` raises vector *i* by writing vCPU *i*'s. With `snapshot`,
    /// the device's own snapshot, it restores the saved PCI and MSI-X state and writes back
    /// the guest's part of the shared page.
    pub fn create(
        id: String,
        bdf: PciBdf,
        state: &Arc<PylonVmmState>,
        page: SharedPage,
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
        let irqfds = (0..num_vcpus)
            .map(|vector| {
                group
                    .notifier(vector as InterruptIndex)
                    .map_err(|e| Error::Irqfd(vector, e))?
                    .ok_or(Error::NoIrqfd(vector))
            })
            .collect::<result::Result<Vec<EventFd>, Error>>()?;

        let device = Self::new(id, bdf, Arc::clone(state), page, group, snapshot)?;
        state.replace_kick_irqfds(irqfds);
        Ok(device)
    }

    fn new(
        id: String,
        bdf: PciBdf,
        pylon: Arc<PylonVmmState>,
        page: SharedPage,
        interrupt_group: Arc<dyn InterruptSourceGroup>,
        snapshot: Option<&Snapshot>,
    ) -> result::Result<Self, Error> {
        let num_vcpus = pylon.max_vcpus();
        let msix_state = state_from_id(snapshot, MSIX_CONFIG_ID).map_err(Error::RestoreState)?;
        let pci_state =
            state_from_id(snapshot, PCI_CONFIGURATION_ID).map_err(Error::RestoreState)?;
        let msix_config = Arc::new(Mutex::new(
            MsixConfig::new(
                num_vcpus as u16,
                Arc::clone(&interrupt_group),
                bdf.into(),
                msix_state,
            )
            .map_err(|e| Error::RestoreMsix(e.to_string()))?,
        ));
        let configuration = PciConfiguration::new(
            PYLON_KICK_VENDOR_ID,
            PYLON_KICK_DEVICE_ID,
            0x1,
            PciClassCode::BaseSystemPeripheral,
            &PylonKickSubclass::Other,
            None,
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
            page,
            configuration,
            msix_config,
            interrupt_group,
            pylon,
        })
    }

    fn register(&self, offset: u64) -> u32 {
        match offset {
            PYLON_KICK_REG_MAGIC => PYLON_MAGIC as u32,
            PYLON_KICK_REG_ABI_VERSION => PYLON_ABI_VERSION,
            PYLON_KICK_REG_NUM_VCPUS => self.num_vcpus,
            PYLON_KICK_REG_SHM_GPA_LO => self.page.gpa() as u32,
            PYLON_KICK_REG_SHM_GPA_HI => (self.page.gpa() >> 32) as u32,
            _ => 0,
        }
    }

    fn read_registers(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            let offset = offset + i as u64;
            *byte = self.register(offset & !3).to_le_bytes()[(offset & 3) as usize];
        }
    }

    /// Writes the MSI-X table, and takes a vector's irqfd out of KVM when the guest masks it.
    ///
    /// `MsixConfig` only reroutes unmasked vectors: it relies on a device to check the mask
    /// before it triggers one. `pylond` writes the kick `EventFd` directly, so a masked vector
    /// would still fire. Without its irqfd, a kick waits in the `EventFd`; the guest's next
    /// unmask puts the irqfd back, and KVM then delivers it.
    fn write_msix_table(&self, offset: u64, data: &[u8]) {
        let mut msix = self.msix_config.lock().unwrap();
        let index = (offset / MSIX_TABLE_ENTRY_SIZE as u64) as usize;
        let was_masked = msix.table_entries.get(index).map(|entry| entry.masked());
        msix.write_table(offset, data);

        let entry = &msix.table_entries[..];
        if was_masked == Some(false) && entry[index].masked() && msix.enabled() && !msix.masked() {
            let config = MsiIrqSourceConfig {
                high_addr: entry[index].msg_addr_hi,
                low_addr: entry[index].msg_addr_lo,
                data: entry[index].msg_data,
                devid: msix.devid,
            };
            if let Err(e) = self.interrupt_group.update(
                index as InterruptIndex,
                InterruptSourceConfig::MsiIrq(config),
                true,
                true,
            ) {
                error!("pylon-kick: failed to mask MSI-X vector {index}: {e}");
            }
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
        // A configuration with a fixed address, for a guest that uses the BAR.
        if let SharedPage::Fixed(_) = self.page
            && let Some(resource) = resources.iter().flatten().find(
                |r| matches!(r, Resource::PciBar { index, .. } if *index == PYLON_KICK_PAGE_BAR),
            )
        {
            return Err(PciDeviceError::InvalidResource(resource.clone()));
        }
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
        let mut layout = vec![
            (
                REGISTERS_BAR,
                PYLON_KICK_BAR0_SIZE,
                PciBarRegionType::Memory32BitRegion,
                PciBarPrefetchable::NotPrefetchable,
            ),
            (
                MSIX_BAR,
                MSIX_BAR_SIZE,
                PciBarRegionType::Memory32BitRegion,
                PciBarPrefetchable::NotPrefetchable,
            ),
        ];
        if let SharedPage::Bar(_) = self.page {
            layout.push((
                PYLON_KICK_PAGE_BAR,
                PYLON_KICK_PAGE_BAR_SIZE,
                PciBarRegionType::Memory64BitRegion,
                PciBarPrefetchable::Prefetchable,
            ));
        }
        let mut bars = Vec::new();
        for (idx, size, region_type, prefetchable) in layout {
            let addr = base(idx)?;
            let bar = PciBarConfiguration::default()
                .set_index(idx)
                .set_address(addr)
                .set_size(size)
                .set_region_type(region_type)
                .set_prefetchable(prefetchable);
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
            MSIX_BAR if offset < MSIX_PBA_OFFSET => {
                self.write_msix_table(offset - MSIX_TABLE_OFFSET, data);
            }
            MSIX_BAR => self
                .msix_config
                .lock()
                .unwrap()
                .write_pba(offset - MSIX_PBA_OFFSET, data),
            _ => {}
        }
        None
    }

    fn move_bar(&mut self, bar_idx: usize, new_base: u64) -> io::Result<()> {
        if bar_idx == PYLON_KICK_PAGE_BAR
            && let SharedPage::Bar(regions) = &mut self.page
        {
            for region in regions {
                if new_base == UNASSIGNED_BAR_ADDRESS {
                    region.unassign()
                } else {
                    region.assign(GuestAddress(new_base))
                }
                .map_err(io::Error::other)?;
            }
        }
        Ok(())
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
    use std::sync::atomic::Ordering;

    use pylon_abi::PCPU_UNASSIGNED;
    use vm_device::PciBarType;
    use vm_device::interrupt::InterruptSourceConfig;

    use super::*;
    #[cfg(all(any(target_arch = "x86_64", target_arch = "aarch64"), feature = "kvm"))]
    use crate::interrupt::MsiInterruptManager;
    use crate::pylon::PylonConfig;

    const NUM_VCPUS: u32 = 4;
    const SHM_GPA: u64 = 0x1_FEDF_0000;

    /// A group whose vectors' `irqfd`s are plain `EventFd`s.
    struct TestInterruptSourceGroup {
        irqfds: Vec<EventFd>,
    }

    impl TestInterruptSourceGroup {
        fn new() -> Self {
            TestInterruptSourceGroup {
                irqfds: (0..NUM_VCPUS)
                    .map(|_| EventFd::new(libc::EFD_NONBLOCK).unwrap())
                    .collect(),
            }
        }
    }

    impl InterruptSourceGroup for TestInterruptSourceGroup {
        fn trigger(&self, index: InterruptIndex) -> io::Result<()> {
            self.irqfds[index as usize].write(1)
        }
        fn notifier(&self, index: InterruptIndex) -> io::Result<Option<EventFd>> {
            self.irqfds[index as usize].try_clone().map(Some)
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

    /// Returns a device with its BARs configured, and its interrupt group.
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
        let group = Arc::new(TestInterruptSourceGroup::new());
        let mut device = PylonKickDevice::new(
            "kick".to_string(),
            PciBdf::new(0, 0, 5, 0),
            pylon,
            SharedPage::Fixed(SHM_GPA),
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

    /// `create` makes the device's MSI-X `irqfd`s the vCPUs' kick `EventFd`s: `pylond`
    /// writing vCPU *i*'s writes vector *i*'s `irqfd`. A new device, as at a reboot, replaces
    /// them.
    #[test]
    fn create_makes_the_msix_irqfds_the_kicks() {
        let state = pylon_state(1);
        let create = |group: &Arc<TestInterruptSourceGroup>| {
            PylonKickDevice::create(
                "kick".to_string(),
                PciBdf::new(0, 0, 5, 0),
                &state,
                SharedPage::Fixed(SHM_GPA),
                &TestInterruptManager(Arc::clone(group)),
                None,
            )
            .unwrap()
        };

        let group = Arc::new(TestInterruptSourceGroup::new());
        let device = create(&group);
        state.kick_eventfd(3).unwrap().write(1).unwrap();
        assert_eq!(group.irqfds[3].read().unwrap(), 1);
        group.irqfds[0].read().unwrap_err();

        drop(device);
        let rebooted = Arc::new(TestInterruptSourceGroup::new());
        let _device = create(&rebooted);
        state.kick_eventfd(3).unwrap().write(1).unwrap();
        assert_eq!(rebooted.irqfds[3].read().unwrap(), 1);
        group.irqfds[3].read().unwrap_err();
    }

    /// A kick is the vCPU's kick `EventFd`, the vector's `irqfd`, which `pylond` writes.
    /// While the guest hasn't enabled the vector, or has masked it, the kick stays in the
    /// `EventFd`; once it has, KVM takes it, which leaves the counter at zero. On aarch64 the
    /// vector's message goes to the GICv3 ITS (`spec/07-aarch64-support.md` §4.7).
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
        let manager = MsiInterruptManager::new(allocator, Arc::clone(&vm));

        let cfg = PylonConfig::parse("park=vmm").unwrap();
        let state = PylonVmmState::new(&cfg, 2, 2).unwrap();
        let mut device = PylonKickDevice::create(
            "kick".to_string(),
            PciBdf::new(0, 0, 5, 0),
            &state,
            SharedPage::Fixed(SHM_GPA),
            &manager,
            None,
        )
        .unwrap();
        device.configure_bars(None).unwrap();
        let kick = state.kick_eventfd(1).unwrap();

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

        kick.write(1).unwrap();
        assert_eq!(
            kick.read().unwrap(),
            1,
            "a kick before MSI-X is enabled waits"
        );

        set_msix_control(&mut device, 1 << 15);
        kick.write(1).unwrap();
        assert_eq!(
            kick.read().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "KVM's irqfd took the kick"
        );

        // Masking the vector leaves later kicks in the EventFd, and unmasking it hands them
        // to KVM again.
        device.write_bar(MSIX_BAR, entry + 12, &1u32.to_le_bytes());
        kick.write(1).unwrap();
        assert_eq!(kick.read().unwrap(), 1, "a kick to a masked vector waits");
        device.write_bar(MSIX_BAR, entry + 12, &0u32.to_le_bytes());
        kick.write(1).unwrap();
        assert_eq!(
            kick.read().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "KVM's irqfd took the kick after the unmask"
        );

        // Disabling MSI-X takes every vector out.
        set_msix_control(&mut device, 0);
        kick.write(1).unwrap();
        assert_eq!(kick.read().unwrap(), 1, "a kick with MSI-X disabled waits");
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

    /// The shared page is mapped where the guest places BAR2, and BAR0 says where that is. A
    /// device restored with it keeps the address, and one configured for a page at a fixed
    /// address refuses the BAR.
    #[cfg(feature = "kvm")]
    #[test]
    fn the_shared_page_follows_bar2() {
        use std::sync::atomic::AtomicU32;

        use hypervisor::HypervisorVmConfig;

        let Ok(hv) = hypervisor::new() else {
            eprintln!("Skipping real KVM test because /dev/kvm is not accessible");
            return;
        };
        let vm = hv
            .create_vm(HypervisorVmConfig::default())
            .expect("failed to create KVM VM");
        let slots = Arc::new(MemorySlotAllocator::new(
            Arc::new(AtomicU32::new(0)),
            Arc::new(Mutex::new(Vec::new())),
        ));
        let state = pylon_state(1);
        let device = |page| {
            PylonKickDevice::new(
                "kick".to_string(),
                PciBdf::new(0, 0, 5, 0),
                Arc::clone(&state),
                page,
                Arc::new(TestInterruptSourceGroup::new()),
                None,
            )
            .unwrap()
        };
        let gpa = |device: &mut PylonKickDevice| {
            let mut gpa = [0u8; 8];
            device.read_bar(REGISTERS_BAR, PYLON_KICK_REG_SHM_GPA_LO, &mut gpa);
            u64::from_le_bytes(gpa)
        };

        let mut kick = device(SharedPage::new(&state, &vm, &slots).unwrap());
        let bars = kick.configure_bars(None).unwrap();
        assert_eq!(bars[2].idx(), PYLON_KICK_PAGE_BAR);
        assert_eq!(bars[2].size(), PYLON_KICK_PAGE_BAR_SIZE);
        assert_eq!(gpa(&mut kick), 0);

        for base in [0x40_0000_0000, 0x40_0001_0000] {
            kick.move_bar(PYLON_KICK_PAGE_BAR, base).unwrap();
            assert_eq!(gpa(&mut kick), base);
            let SharedPage::Bar([page, rest]) = &kick.page else {
                unreachable!()
            };
            assert_eq!(page.guest_address(), Some(GuestAddress(base)));
            assert_eq!(rest.guest_address(), Some(GuestAddress(base + page.len())));
            assert_eq!(page.len() + rest.len(), PYLON_KICK_PAGE_BAR_SIZE);
            // SAFETY: the region maps the whole shared page, which starts with its magic.
            let magic = unsafe { page.as_ptr().cast::<[u8; 8]>().read_volatile() };
            assert_eq!(u64::from_ne_bytes(magic), PYLON_MAGIC);
        }
        kick.move_bar(PYLON_KICK_PAGE_BAR, UNASSIGNED_BAR_ADDRESS)
            .unwrap();
        assert_eq!(gpa(&mut kick), 0);

        let saved: Vec<Resource> = bars
            .iter()
            .map(|bar| Resource::PciBar {
                index: bar.idx(),
                base: 0x40_0000_0000 + 0x1_0000 * bar.idx() as u64,
                size: bar.size(),
                type_: bar.region_type().into(),
                prefetchable: bar.prefetchable().into(),
            })
            .collect();
        let mut restored = device(SharedPage::new(&state, &vm, &slots).unwrap());
        let bars = restored.configure_bars(Some(saved.clone())).unwrap();
        assert_eq!(bars[2].addr(), 0x40_0002_0000);
        // v0.0.13 saved no BAR2.
        assert!(matches!(
            restored.configure_bars(Some(saved[..2].to_vec())),
            Err(PciDeviceError::MissingResource(PYLON_KICK_PAGE_BAR))
        ));
        assert!(matches!(
            device(SharedPage::Fixed(SHM_GPA)).configure_bars(Some(saved)),
            Err(PciDeviceError::InvalidResource(_))
        ));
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
                SharedPage::Fixed(SHM_GPA),
                Arc::new(TestInterruptSourceGroup::new()),
                Some(&snapshot),
            ),
            Err(Error::RestorePage(pylon::Error::SavedPageSize(100)))
        ));
    }
}
