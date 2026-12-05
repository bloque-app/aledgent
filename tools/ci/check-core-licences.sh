#!/usr/bin/env bash
# Copyright (c) 2026 Pagos Cube LLC
# SPDX-License-Identifier: Apache-2.0 OR MIT
# The MIT core's licence gate: `cargo deny` with deny-core.toml (permissive licences only, no
# exception, no VOS, no service, no VOS-linked CipherClerk feature), once per core crate so each
# crate's own dependency graph is checked rather than the whole workspace's.
#
# Usage: tools/ci/check-core-licences.sh [<repository root>]
# Exit codes: 0 clean, 1 a violation, 2 the check could not run.
set -uo pipefail

root=${1:-$(cd "$(dirname "$0")/../.." && pwd)}
cd "$root" || exit 2
command -v cargo-deny >/dev/null || { echo "check-core-licences: cargo-deny is not installed" >&2; exit 2; }
[[ -f deny-core.toml ]] || { echo "check-core-licences: no deny-core.toml at $root" >&2; exit 2; }

# The core crates (deny-core.toml says which, and why).
crates=(compact-smt ledger-kernel ledger-core verify core-binding shards leaf-store audit-store authn guest-heap)

status=0
for c in "${crates[@]}"; do
  [[ -f crates/$c/Cargo.toml ]] || { echo "check-core-licences: no crate $c" >&2; exit 2; }
  echo "== $c"
  if ! cargo deny --manifest-path "crates/$c/Cargo.toml" --all-features \
      --config deny-core.toml check licenses bans; then
    status=1
  fi
done
exit $status
