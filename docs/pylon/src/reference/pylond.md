# pylond

```text
pylond [--socket <path>] [--socket-group <group>] [--socket-mode <mode>]
       [--cores <list>] [--engine-cpu <cpu>] [--engine-mode <poll|adaptive>]
       [--engine-fallback-us <µs>] [--engine-spin-us <µs>] [--engine-linger-us <µs>]
       [--engine-resume-latency-us <µs>] [--enable-scx | --no-scx]
       [--core-sched-guard <auto|on|off>] [--core-sched-deny <eperm|enodev|off>]
       [--pcpu-map-file <path>] [--metrics-port <port>] [--metrics-addr <addr>]
```

| Option | Default | Meaning |
|---|---|---|
| `--socket <path>` | `/run/pylon/pylond.sock` | Control socket. Its parent directory is created if needed, and an existing file at the path is removed first. |
| `--socket-group <group>` | `pylond`'s group | Group that owns the socket: a name or a numeric GID. |
| `--socket-mode <mode>` | `pylond`'s umask | The socket's permission bits, in octal, such as `660` or `0o660`. VMMs need write permission to register. |
| `--cores <list>` | `2-7` | Managed host CPUs: a comma-separated list of CPUs and ranges, such as `2-7` or `4-15,20-31`. Must not include 0 or the engine CPU, which `pylond` uses itself. |
| `--engine-cpu <cpu>` | `1` | Host CPU the Plane 2 polling engine pins itself to. It busy-polls, so it should not be in `--cores`; `pylond` warns if it is. |
| `--engine-mode <mode>` | `poll` | How the engine waits between sweeps. `poll` sweeps every 333 ns and keeps its CPU busy. `adaptive` sweeps while a handoff is in flight and otherwise sleeps until its next deadline, at most `--engine-fallback-us` after the last sweep ([spec 11](https://github.com/CMKL-APEX/pylon/blob/main/spec/11-adaptive-engine.md)). Experimental. |
| `--engine-fallback-us <µs>` | `500` | With `adaptive`, the longest the engine sleeps after a sweep (1 to 100,000). Guest reports, and VMs giving cores back, are noticed within this long. |
| `--engine-spin-us <µs>` | `20` | With `adaptive`, the shortest sleep: closer wake-ups are waited for by sweeping (0 to 100,000). Must be less than `--engine-fallback-us`. |
| `--engine-linger-us <µs>` | `0` | With `adaptive`, how long the engine keeps sweeping after a handoff or a wake-up by a VMM or `scx_pylon` (0 to 100,000), so the next one is seen at polling speed. 200 suits latency-sensitive hosts: round trips as short as `poll` for about half its CPU ([spec 11 §3.10](https://github.com/CMKL-APEX/pylon/blob/main/spec/11-adaptive-engine.md)). |
| `--engine-resume-latency-us <µs>` | `10` | With `adaptive`, the limit set on how long the engine CPU takes to leave an idle state, through its PM QoS resume latency, and restored on exit; `0` leaves it alone. In `adaptive` mode the engine thread also runs at `SCHED_FIFO` priority 1. |
| `--enable-scx` | off | Attach `scx_pylon`, or exit with an error if it can't be attached. Conflicts with `--no-scx`. |
| `--no-scx` | off | Never attach `scx_pylon`. |
| `--core-sched-guard <mode>` | `auto` | Keep `scx_pylon` away from kernel core scheduling: `auto` on kernels that lack the fix for issue #15, `on` on every kernel that can core-schedule, `off` never ([Core scheduling](../operator-guide/sched-ext.md#core-scheduling)). |
| `--core-sched-deny <answer>` | `eperm` | With the guard, what a process asking for a core scheduling cookie gets while `scx_pylon` is attached: `eperm`, `enodev`, or `off` to let it through and disable `scx_pylon`. `eperm` and `enodev` need the bpf LSM. |
| `--revoke-grace-us <µs>` | `8` | How long a donor vCPU has to park after a revocation request before `pylond` signals it to park by force (1 to 100,000). |
| `--force-handoff-us <µs>` | `50` | How long after it first signals a donor that hasn't parked `pylond` hands the core over anyway (1 to 100,000). Lower values can shorten handoffs on x86_64 hosts, but not with single-core VMs ([Troubleshooting](../operator-guide/troubleshooting.md#handoffs-without-park-are-above-zero)). |
| `--pcpu-map-file <path>` | none | Keep the pCPU owner table in this existing file instead of in memory. Turns off automatic `scx_pylon` attachment. |
| `--metrics-port <port>` | none | Serve Prometheus metrics over HTTP on this port. |
| `--metrics-addr <addr>` | `127.0.0.1` | Address for the metrics server. |
| `--version`, `--help` | | |

Without `--enable-scx`, `--no-scx` or `--pcpu-map-file`, `pylond`
attaches `scx_pylon` when `/sys/kernel/sched_ext` exists. If that
fails, it logs a warning and continues.

## Startup

At start, `pylond` finds the host's counter rate and logs
`Host counter rate: <n> kHz`: on aarch64 it reads `CNTFRQ_EL0`, on
x86_64 it measures the TSC against the system clock for 50 ms. It uses
that rate to turn counter ticks into time for every VM whose shared-page
header gives none, which the VMM's doesn't. If it can't find it, it
assumes the architectural rate or, on x86_64, 3 GHz, and says so.

## Environment

| Variable | Meaning |
|---|---|
| `RUST_LOG` | Log level for `env_logger` (`error`, `warn`, `info`, `debug`, `trace`), default `info`. Logs go to standard error. |

Where a VM's vCPUs park is the VMM's `--pylon park=` key, not a `pylond`
option ([VMs that park inside KVM](../operator-guide/pylond.md#vms-that-park-inside-kvm)).

## Threads

| Thread | CPU | Role |
|---|---|---|
| main (Tokio, single-threaded) | 0 | Control plane and metrics server |
| `pylond-engine` | `--engine-cpu` (default 1) | Arbitration engine |

## Exit

`pylond` exits on `SIGTERM` or `SIGINT`, or when the control plane
fails, for example if it can't bind the socket. On a signal it stops the
control plane and the engine first, so the engine puts back the resume
latency limit of its CPU; a `pylond` killed with `SIGKILL` leaves the
limit in place.
`scx_pylon`, if attached, is detached by the kernel when the process
exits.
