# Engine idle time and sweep interval

Measurement only, not meant for `main`. It asks two questions before
building an engine that sleeps instead of polling a whole core:

1. How much of the time does `pylond`'s engine (Plane 2) have nothing to
   do?
2. What does it cost the VMs if the engine sweeps less often?

## Method

The build on this branch adds, for measurement only:

- `ENGINE_ACTIONS` in `pylond`, counting the engine's writes and signals
  (`kick`, `write_owner`, `signal_vcpu`, `set_assigned_pcpu`,
  `request_park`, `kick_revoke_irqfd`).
- `EngineStats` in the engine loop. A sweep is *active* if it wrote or
  signalled anything or changed a core's state, and *in flight* if a
  revocation or a wake is pending after it. A *quiet stretch* is a run of
  sweeps that are neither. Every 10 s `pylond` logs `ENGINE-STATS`: the
  sweep counts, the sweep cost, and the share of time spent in quiet
  stretches at least 0, 10, 50, 100, 500, 1000, 4000 and 10000 µs long.
- `PYLON_SWEEP_NS`, overriding the 333 ns sweep interval.
- In the overcommit suite, `PYLON_SWEEP_NS` and `METRICS_PORT` are passed
  to the test host, and `pylond`'s metrics are saved at the end of each
  run (`metrics.txt`).

`matrix.sh` runs the five overcommit scenarios under Pylon at sweeps of
333 ns, 10 µs, 50 µs and 100 µs, twice, the second time in reverse order.
`condense.sh` keeps what `analyze.py` reads; `analyze.py results` prints
`summary.md`.

The test host was a nested VM (16 vCPUs, nested KVM, Linux 7.0) with its
own `pylond` and `scx_pylon`, managing CPUs 2-4 with the engine on CPU 1,
and two 4-vCPU L2 guests. Each run: 150 s load, measured from 40 s.

## Results

See `summary.md` for all tables. In short:

- **The engine is idle about 98% of the time under load.** At the default
  sweep, 400 to 1,640 sweeps a second change something, under 1% of
  sweeps have a revocation or wake in flight, and 98.3% to 99.3% of the
  time falls in quiet stretches of 50 µs or more.
- **Sweeping every 10, 50 or 100 µs made no difference beyond noise.**
  Work per second stayed within 97.4% to 101.4% of the default, while two
  runs at one setting differ by up to about 3%. `noisy`'s median round
  trip moved from 298 µs to 305-316 µs, inside the spread of single runs
  (287-339 µs); its p99.9 ranged from 1.0 to 4.5 ms at every setting.
- **`pylond`'s latency histograms didn't move**: handoff about 96 µs
  median and 210-300 µs p99, wake 36-44 µs, park 44-48 µs, at every
  interval. About 14,100 handoffs per run at every interval: the
  time quantum drives handoffs, not how fast the engine notices demand.

## Why, and what it means

A handoff takes about 100 µs, most of it the VMM's 40-60 µs park and
wake (#54). Up to 100 µs of extra engine delay is hidden behind that.
Once handoffs approach the 3-6 µs target, a 50-100 µs sweep would be the
largest delay, so an adaptive engine should spin while a revocation or
wake is in flight and otherwise sleep until a deadline or a demand event,
with a 50-100 µs fallback sweep, rather than rely on a slow sweep alone.

## Caveats

- Nested: one sweep costs about 2.3 µs here against well under 1 µs on
  bare metal, so the "333 ns" baseline actually swept about every
  2.6 µs.
- Two VMs on three CPUs; two repeats per setting.
- The histograms start at the revocation request, so they don't capture
  the delay before the engine notices demand; work per second and
  `noisy`'s round trip are the end-to-end measures.
- Confirm on bare metal once an adaptive engine exists and #54 has
  landed.
