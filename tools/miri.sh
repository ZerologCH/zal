#!/bin/bash
# Runs the zal-vm tests under Miri with strict provenance.
# Needs a nightly with the miri and rust-src components; set RUSTUP_HOME and
# CARGO_HOME to keep it apart from the pinned toolchain.
# Usage: tools/miri.sh [test target] [test filter]    (default: abi, helpers, secret)
#
# Not covered: Miri cannot run JIT code, so the native paths run through the
# fake backend only (`helpers`), not Cranelift or x64 output. The two
# `file_store_*` journal tests need fsync. Tests with tight time limits and the
# fuzz tests in `language` are too slow under Miri; filter to single tests there.
set -euo pipefail
cd "$(dirname "$0")/.."
export MIRIFLAGS="${MIRIFLAGS:--Zmiri-disable-isolation -Zmiri-strict-provenance}"
if [ $# -gt 0 ]; then
  exec cargo +nightly miri test -p zal-vm --test "$1" -- "${@:2}"
fi
for t in abi helpers secret; do cargo +nightly miri test -p zal-vm --test "$t"; done
