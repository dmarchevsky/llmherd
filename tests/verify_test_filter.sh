#!/usr/bin/env bash
# Guard a `cargo test` filter: a filter that matches zero tests is a failure,
# not a silently green run. Lists the matching tests first; if none match, exit
# non-zero BEFORE running anything. Otherwise run the filter and propagate its
# exit code.
#
# Usage: tests/verify_test_filter.sh <test path>   e.g. scheduler::config::tests::mode
set -u

if [ "$#" -ne 1 ]; then
    echo "usage: $0 <test filter>" >&2
    exit 2
fi
filter="$1"

# A listing failure (bad filter syntax, compile error) is a failure too.
list_out="$(cargo test --locked -- "$filter" --list 2>&1)" || {
    printf '%s\n' "$list_out" >&2
    echo "verify_test_filter: 'cargo test -- $filter --list' failed" >&2
    exit 1
}

if ! printf '%s\n' "$list_out" | grep -q ': test$'; then
    echo "verify_test_filter: filter '$filter' matches zero tests" >&2
    echo "listing said:" >&2
    printf '%s\n' "$list_out" >&2
    exit 1
fi

printf '%s\n' "$list_out" | grep ': test$'
cargo test --locked -- "$filter"
