#!/usr/bin/env bash
# Copyright © 2027 CMKL-APEX
#
# SPDX-License-Identifier: Apache-2.0
#
# Checks that a VM with no core answers packets (#57), on the test host, from a directory that
# holds this script, the VMM, pylond and pylon-guest-agent. Boots two VMs on the same managed
# CPUs: VM 1 is busy on every vCPU and VM 2 is idle, so pylond gives VM 2 no core. Pings VM 2
# while sampling its core count from pylond, then stops everything.
#
# Environment (defaults in brackets):
#   PARK          --pylon park= for both VMs [kvm]
#   CPUS          host CPUs pylond manages [2-4]
#   IMAGE         guest disk image (a cloud image cloud-init boots)
#   FIRMWARE      firmware to boot it with
#   COUNT         pings, 200 ms apart [300]
set -u
D=$(dirname "$(readlink -f "$0")")
cd "$D" || exit 1

PARK=${PARK:-kvm}
CPUS=${CPUS:-2-4}
COUNT=${COUNT:-300}
TAP=pylonping0
HOST_IP=192.168.249.1
GUEST_IP=192.168.249.2
VM_PIDS=()
PYLOND_PID=

log() { echo "[$(date +%T)] $*"; }
stats() { echo '{"action":"stats","vm_id":2}' | sudo socat -t 2 - UNIX-CONNECT:"$D/pylond.sock"; }
field() { stats | jq -r ".vms[0].$1"; }

cleanup() {
    for p in "${VM_PIDS[@]}"; do sudo kill "$p" 2>/dev/null; done
    sleep 1
    [ -n "$PYLOND_PID" ] && sudo kill -TERM "$PYLOND_PID" 2>/dev/null
    sudo ip link del "$TAP" 2>/dev/null
    sudo rm -f disk1.raw disk2.raw
}
trap cleanup EXIT

sudo ip tuntap add "$TAP" mode tap
sudo ip addr add "$HOST_IP/24" dev "$TAP"
sudo ip link set "$TAP" up

# The agent reports demand. VM 1 also runs a busy loop on every vCPU.
start='mkdir -p /mnt/seed && mount -L CIDATA /mnt/seed && cp /mnt/seed/pylon-guest-agent /usr/local/bin/ && (nohup /usr/local/bin/pylon-guest-agent >/dev/null 2>&1 &)'
# shellcheck disable=SC2016 # the guest expands $i
busy='for i in 0 1 2 3; do nohup taskset -c $i sh -c "while :; do :; done" >/dev/null 2>&1 & done'
for v in 1 2; do
    qemu-img convert -O raw "$IMAGE" disk$v.raw && truncate -s 8G disk$v.raw
    {
        printf '#cloud-config\nruncmd:\n  - |\n    %s\n' "$start"
        [ $v = 1 ] && printf '    %s\n' "$busy"
        printf '    echo PINGTEST ready >/dev/ttyS0\n'
    } >user-data
    printf 'instance-id: ping-%s\nlocal-hostname: ping-%s\n' $v $v >meta-data
    printf 'version: 2\nethernets:\n  net0:\n    match: {name: "en*"}\n    addresses: [%s/24]\n' "$GUEST_IP" >network-config
    rm -f seed$v.img serial$v.log
    mkfs.vfat -n CIDATA -C seed$v.img 16384 >/dev/null
    mcopy -i seed$v.img user-data meta-data network-config pylon-guest-agent ::
done

# shellcheck disable=SC2024 # the log belongs to the user
sudo env RUST_LOG=info "$D/pylond" --socket "$D/pylond.sock" --cores "$CPUS" >pylond.log 2>&1 &
for _ in $(seq 30); do
    grep -q "scx_pylon attached successfully" pylond.log && break
    sleep 1
done
PYLOND_PID=$(pgrep -f "^$D/pylond")
grep -q "scx_pylon attached successfully" pylond.log || {
    log "ABORT: scx_pylon not attached"
    exit 1
}
for v in 1 2; do
    net=()
    [ $v = 2 ] && net=(--net "tap=$TAP")
    # shellcheck disable=SC2024,SC2054
    sudo "$D/cloud-hypervisor" --firmware "$FIRMWARE" --memory size=2G --cpus boot=4,core_scheduling=off \
        --disk "path=disk$v.raw,image_type=raw" "path=seed$v.img,image_type=raw" "${net[@]}" \
        --serial file="$D/serial$v.log" --console off \
        --pylon "socket=$D/pylond.sock,vm_id=$v,initial_active_vcpus=1,min_cores=0,max_cores=3,park=$PARK" >ch$v.log 2>&1 &
done
sleep 1
for v in 1 2; do VM_PIDS+=("$(pgrep -f "^$D/cloud-hypervisor.*disk$v.raw")"); done

for _ in $(seq 180); do
    [ "$(sudo grep -al "PINGTEST ready" serial1.log serial2.log 2>/dev/null | wc -l)" = 2 ] && break
    sleep 1
done
log "ready: $(sudo grep -al "PINGTEST ready" serial1.log serial2.log | tr '\n' ' ')"
sleep 30

before=$(stats)
ping -n -i 0.2 -c "$COUNT" -W 2 "$GUEST_IP" >ping.log &
ping_pid=$!
: >cores.log
while kill -0 $ping_pid 2>/dev/null; do
    field current_cores >>cores.log
    sleep 0.02
done
after=$(stats)
delta() { echo $(($(jq ".vms[0].$1" <<<"$after") - $(jq ".vms[0].$1" <<<"$before"))); }

echo "park=$PARK"
tail -2 ping.log
echo "VM 2's cores while pinged (samples, cores):"
sort cores.log | uniq -c
echo "VM 2: core time $(delta allocated_core_microseconds) us, woken with no core $(delta woken_unowned_microseconds) us," \
    "woken sharing a core $(delta woken_shared_microseconds) us"
echo "sched_ext: $(cat /sys/kernel/sched_ext/state) $(cat /sys/kernel/sched_ext/root/ops 2>/dev/null)"
echo "guest lockups: $(sudo cat serial1.log serial2.log | grep -a -c -i -E 'soft lockup|rcu.*stall|hung task')"
