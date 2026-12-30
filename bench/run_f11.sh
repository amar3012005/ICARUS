#!/usr/bin/env bash
# F11 benchmark: what signing and encryption cost, against the plain engine path, on this
# machine and in one run. 10,000 records of 1024 dimensions, top-10 recall over 200 queries
# (three rounds), a key-file vault and a passphrase vault. Prints one JSON line and writes it
# to the file given (default: bench/f11-result.json). The machine is printed first, so that a
# result always travels with the machine that produced it. See BENCHMARKS.md, section F11.
#
# Usage: bash bench/run_f11.sh [result.json]
# Environment: F11_BENCH_DIR (scratch folder; default: a fresh folder under the system temp
# dir, removed at the end). Nothing is read from or written to ~/.icarus.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/.." && pwd)"
out="${1:-$here/f11-result.json}"

echo "# machine"
echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "commit: $(git -C "$repo" rev-parse --short HEAD 2>/dev/null || echo unknown)"
echo "uname: $(uname -srm)"
if command -v lscpu >/dev/null 2>&1; then
  lscpu | grep -E "Model name|^CPU\(s\)|Thread\(s\) per core" | sed 's/^/lscpu: /'
fi
if command -v free >/dev/null 2>&1; then
  echo "memory: $(free -g | awk '/^Mem:/ {print $2 " GB total"}')"
fi
echo "filesystem: $(df -T "$repo" | awk 'NR==2 {print $1 " " $2}')"
echo "rustc: $(rustc --version)"
echo "node: $(node --version 2>/dev/null || echo none)"
echo "load before: $(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || echo unknown)"
echo "# run"

cd "$repo/crate"
cargo run --release -p icarus-ledger --example f11_bench -- "$out"

echo "load after: $(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || echo unknown)"
echo "result: $out"
