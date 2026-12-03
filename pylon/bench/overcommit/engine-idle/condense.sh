#!/bin/bash
# Keeps what analyze.py reads from a matrix.sh tree: result.txt, the
# metrics without comments, the engine's ENGINE-STATS lines and each
# guest's result line. Leaves out the full logs, which name the host.
set -euo pipefail
src=$1 dst=$2
for r in "$src"/sw*/rep*/*/pylon-1; do
    rel=${r#"$src"/}
    o=$dst/${rel%/pylon-1}
    mkdir -p "$o"
    cp "$r/result.txt" "$o/"
    sed '/^#/d' "$r/metrics.txt" >"$o/metrics.txt"
    grep -E 'ENGINE-STATS|Plane 2 \(Matrix Engine\) started' "$r/pylond.log" |
        sed 's/^.*\] //' >"$o/engine.log"
    for v in 1 2; do
        grep -aoE 'PYLONBENCH \w+ result .*' "$r/serial$v.log" | tr -d '\r' >"$o/guest$v.txt"
    done
done
