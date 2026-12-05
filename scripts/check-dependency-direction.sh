#!/usr/bin/env bash
set -euo pipefail

# The portable GQL crates moved to perforate-org/leaph, which gates their dependency direction.

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# Topology seam (ADR 0136): the Graph shard reaches its store, lara-graph, only
# through `crates/graph/src/facade/topology`: no other file imports `lara_graph`, and graph-kernel
# does not depend on it.
seam_status=0
while read -r file; do
  case "$file" in
    crates/graph/src/facade/topology.rs | crates/graph/src/facade/topology/*) continue ;;
  esac
  echo "error: $file reaches the topology store outside facade::topology (ADR 0136, Decision 11)" >&2
  seam_status=1
done < <(grep -rlE --include='*.rs' '\blara_graph\b' crates/graph/src crates/graph-kernel/src | sort)
if grep -qE '^lara-graph' crates/graph-kernel/Cargo.toml; then
  echo "error: crates/graph-kernel depends on the topology store (ADR 0136, Decision 11)" >&2
  seam_status=1
fi
if [[ $seam_status -eq 0 ]]; then
  echo "topology seam: ok"
fi

[[ $seam_status -eq 0 ]]
