# Metrics

With `--metrics-port`, `pylond` serves Prometheus text-format metrics at
`http://<metrics-addr>:<port>/metrics` (and at `/`); any other path gets a 404. Every metric has one
label, `vm_id`, and one series per registered VM, except the engine's
metrics below.

| Metric | Type | Meaning |
|---|---|---|
| `pylon_vm_allocated_cores` | gauge | vCPUs that currently have a managed CPU and aren't parked. |
| `pylon_vm_core_microseconds_total` | counter | Core-microseconds of managed CPU assigned to the VM. |
| `pylon_vm_cooperative_yields_total` | counter | Revocations completed because the donor parked within the grace period. |
| `pylon_vm_forced_preemptions_total` | counter | Revocations whose grace period ran out before the donor parked. |
| `pylon_vm_handoffs_without_park_total` | counter | Revocations where the core was handed over although the donor never parked, `--force-handoff-us` (50 µs) after it was first signalled. |
| `pylon_vm_park_latency_microseconds` | histogram | Time from a revocation request to the donor parking, counting only donors that parked before the handoff: `pylon_vm_handoffs_without_park_total` counts the rest. Buckets (`le`): every microsecond up to 16 µs, then eight per doubling up to 4,096 µs, `+Inf`, plus `_sum` and `_count`. |
| `pylon_vm_wake_latency_microseconds` | histogram | Time from assigning a managed CPU to one of the VM's vCPUs to that vCPU running, for every assignment. Same buckets. |
| `pylon_vm_handoff_latency_microseconds` | histogram | Time from a revocation request to the recipient vCPU (of this VM) running on the revoked CPU. Same buckets. |
| `pylon_vm_woken_vcpu_microseconds_total` | counter | Time the VM's parked vCPUs spent woken by KVM and runnable, for VMs that park inside KVM (spec 08); 0 for other VMs. Label `cores`: `owned` while the VM owned a managed CPU, where they share it; `none` while it owned none, where they run on other CPUs. |
| `pylon_vm_runnable_threads` | gauge | Runnable threads the guest last reported. |
| `pylon_vm_min_cores` | gauge | Current `min_cores`. |
| `pylon_vm_max_cores` | gauge | Current `max_cores`. |

These metrics describe `pylond`'s engine itself and have no `vm_id` label:

| Metric | Type | Meaning |
|---|---|---|
| `pylon_engine_busy_seconds_total` | counter | Time the engine spent in its sweeps, not counting the pauses between them. Updated once a millisecond. |
| `pylon_engine_sweeps_total` | counter | Sweeps the engine ran. Updated once a millisecond. |
| `pylon_engine_sleep_seconds_total` | counter | Time the engine spent asleep (`--engine-mode adaptive`; 0 when polling). |
| `pylon_engine_wakeups_total` | counter | Times the adaptive engine woke from a sleep. Label `reason`: `deadline`, a time it computed in its last sweep; `fallback`, `--engine-fallback-us` after its last sweep; `doorbell`, a VMM that published a vCPU state while the engine slept; `bpf`, `scx_pylon` reporting a parked vCPU that KVM woke. |
| `pylon_engine_wake_latency_microseconds` | histogram | How late the adaptive engine woke against the time it asked for, for `deadline` and `fallback` wake-ups. Same buckets as the VM histograms. |
| `pylon_engine_event_latency_microseconds` | histogram | Time from the `scx_pylon` record that woke the adaptive engine (for a woken vCPU) to the end of its sleep, from the earliest record when several arrive. Same buckets. Doorbell wake-ups take the same path in the kernel and aren't timed. |

Their rates give the engine's busy fraction and its mean sweep cost:
`rate(pylon_engine_busy_seconds_total[1m])` and
`rate(pylon_engine_busy_seconds_total[1m]) / rate(pylon_engine_sweeps_total[1m])`.

The latency histograms are measured by `pylond`'s engine, which sees each step in its sweep: a value is late by at most one sweep (333 ns).

Counters reset when `pylond` restarts or the VM registers again.

Example (abridged):

```text
# HELP pylon_vm_allocated_cores Current physical cores assigned to VM
# TYPE pylon_vm_allocated_cores gauge
pylon_vm_allocated_cores{vm_id="17"} 3
pylon_vm_core_microseconds_total{vm_id="17"} 81234567
...
```

The same values are available over the control socket's
[stats request](control-socket.md#stats).
