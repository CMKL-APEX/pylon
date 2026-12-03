#!/bin/bash
# Runs the overcommit suite under Pylon at each engine sweep interval, twice,
# the second time in reverse order. Takes the same variables as ../run.sh
# (BENCH_HOST, IMAGE, FIRMWARE, PYLOND, AGENT, PYLON_VMM, ...); writes to
# $OUT_ROOT/sw<ns>/rep<n>. Needs the measurement build of pylond, which
# reads PYLON_SWEEP_NS and logs ENGINE-STATS.
set -euo pipefail
cd "$(dirname "$0")/../../.."
OUT_ROOT=${OUT_ROOT:-pylon/bench/overcommit/engine-idle/raw}
SWEEPS=${SWEEPS:-333 10000 50000 100000}
export REPS=1 SYSTEMS=pylon PYLOND_ARGS="--metrics-port ${METRICS_PORT:-9187}"
for rep in 1 2; do
    sweeps=$SWEEPS
    [ "$rep" = 2 ] && sweeps=$(echo "$SWEEPS" | tr ' ' '\n' | tac | tr '\n' ' ')
    for sw in $sweeps; do
        echo "=== rep $rep sweep $sw $(date +%T)"
        PYLON_SWEEP_NS=$sw OUT=$OUT_ROOT/sw$sw/rep$rep pylon/bench/overcommit/run.sh 2>&1 |
            grep -E 'restored|ABORT|no log' || true
    done
done
echo "MATRIX-DONE $(date +%T)"
