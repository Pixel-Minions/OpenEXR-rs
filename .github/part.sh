#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Copyright Contributors to the OpenEXR Project.
#
# One part of the checks, from the root of the checkout they run on (.github/workflows/checks.yml).
# `rest` finds the test files itself, so that one no part names is run, not missed.
set -euo pipefail
part="$1"
heavy=(cargo test --workspace --release --no-fail-fast --features "$FEATURES")
read_tests="heavy_deep heavy_read heavy_chunks heavy_levels"
named=" $read_tests heavy_decode heavy_harness heavy_zstd_big "

tests() { # the --test flags of the names that exist on this commit
    flags=()
    for t in "$@"; do
        if compgen -G "crates/*/tests/$t.rs" >/dev/null; then flags+=(--test "$t"); fi
    done
}

rc=0
case "$part" in
    fast)
        cargo xtask gate || rc=1
        cargo clippy --workspace --all-targets --features "$FEATURES" -- -D warnings || rc=1
        ;;
    rest)
        others=()
        for t in $(ls crates/*/tests/*.rs | xargs -n1 basename | sed 's/\.rs$//' | sort -u); do
            case "$named" in *" $t "*) ;; *) others+=("$t") ;; esac
        done
        tests "${others[@]}"
        "${heavy[@]}" --lib --bins --examples "${flags[@]}" || rc=1
        "${heavy[@]}" --doc || rc=1
        ;;
    read) tests $read_tests; "${heavy[@]}" "${flags[@]}" || rc=1 ;;
    decode | harness | zstd_big) "${heavy[@]}" --test "heavy_$part" || rc=1 ;;
    sde-*)
        cpu="${part#sde-}"
        lib=internal_dwa
        # On Linux SDE stops at an instruction the CPU lacks: the other unit tests need F16C itself
        case "$(uname -s)-$cpu" in Linux-nhm | Linux-snb) lib=internal_dwa_direct ;; esac
        core=(cargo test -p openexr-rs-core --release --features heavy --no-fail-fast)
        scripts/sde.sh "$cpu" "${core[@]}" --lib "$lib" || rc=1
        scripts/sde.sh "$cpu" "${core[@]}" --test dwa_direct --test heavy_decode || rc=1
        ;;
    *) echo "no part $part" >&2; rc=2 ;;
esac
echo "part $part: exit $rc"
exit $rc
