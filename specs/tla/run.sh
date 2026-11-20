#!/usr/bin/env bash
# Model-check every TLA+ module in this directory with TLC.
#
# Each entry below is "<module> <cfg> <expect>": `pass` means TLC must find no
# error; `violation:<Name>` means TLC must report exactly that invariant violated
# (the counterexample is a documented finding, docs/tla-lifecycle.md).  The
# script exits non-zero when any run disagrees with its expectation.
#
# Usage: specs/tla/run.sh [cfg-name-filter]
set -euo pipefail

TLA_VERSION=v1.7.4
TLA_SHA256=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88
TLA_URL="https://github.com/tlaplus/tlaplus/releases/download/${TLA_VERSION}/tla2tools.jar"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
jar="$here/tools/tla2tools.jar"
java="${JAVA:-}"
if [[ -z "$java" ]]; then
    if [[ -x /usr/lib64/openjdk-25/bin/java ]]; then
        java=/usr/lib64/openjdk-25/bin/java
    else
        java="$(command -v java)" || { echo "run.sh: no java (set JAVA=)" >&2; exit 2; }
    fi
fi

if [[ ! -f "$jar" ]] || ! echo "$TLA_SHA256  $jar" | sha256sum --check --status; then
    mkdir -p "$here/tools"
    tmp="$(mktemp "$here/tools/.tla2tools.XXXXXX")"
    trap 'rm -f "$tmp"' EXIT
    echo "run.sh: downloading tla2tools.jar $TLA_VERSION"
    curl -fsSL -o "$tmp" "$TLA_URL"
    if ! echo "$TLA_SHA256  $tmp" | sha256sum --check --status; then
        echo "run.sh: SHA-256 mismatch for $TLA_URL" >&2
        exit 2
    fi
    mv -f "$tmp" "$jar"
    trap - EXIT
fi

runs=(
    "SupervisorLease SupervisorLease pass"
    "SupervisorLease SupervisorLease_stall violation:LiveLeaseNeverReclaimed"
    "SupervisorLease SupervisorLease_stall_serving violation:NoTwoActiveServers"
    "SupervisorLease SupervisorLease_stall_unlink violation:LiveSocketNeverUnlinked"
    "SupervisorLease SupervisorLease_stall_fixed pass"
    "SessionLease SessionLease pass"
    "SessionLease SessionLease_stall violation:SingleLiveOwner"
    "SessionLease SessionLease_window violation:SingleLiveOwner"
    "SessionLease SessionLease_stall_fixed pass"
    "WorkerRelaunch WorkerRelaunch pass"
    "WorkerRelaunch WorkerRelaunch_retry violation:NoHealthyGiveUp"
    "WorkerRelaunch WorkerRelaunch_retry_fixed pass"
    "ChildAdoption ChildAdoption pass"
    "ChildAdoption ChildAdoption_concurrent pass"
    "ChildAdoption ChildAdoption_concurrent_answer violation:IdempotentAnswer"
    "ChildAdoption ChildAdoption_concurrent_unknown violation:NoConcurrentUnknown"
    "ChildAdoption ChildAdoption_concurrent_fixed pass"
    "SteerFold SteerFold pass"
    "SteerFold SteerFold_passivate violation:NoGracefulLoss"
    "SteerFold SteerFold_passivate_fixed pass"
    "SteerFold SteerFold_crash violation:NoCrashLoss"
    "SteerFold SteerFold_crash_fixed pass"
    "SteerFold SteerFold_stop violation:NoGracefulLoss"
    "SteerFold SteerFold_stop_fixed pass"
)

filter="${1:-}"
meta="$(mktemp -d)"
trap 'rm -rf "$meta"' EXIT
failed=0
for entry in "${runs[@]}"; do
    read -r module cfg expect <<<"$entry"
    [[ -n "$filter" && "$cfg" != *"$filter"* ]] && continue
    log="$meta/$cfg.log"
    start=$(date +%s)
    set +e
    (cd "$here" && "$java" -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers auto \
        -metadir "$meta/$cfg" -config "$cfg.cfg" "$module.tla") >"$log" 2>&1
    set -e
    secs=$(( $(date +%s) - start ))
    stats="$(grep -E '^[0-9]+ states generated' "$log" | tail -1 || true)"
    depth="$(grep -E 'depth of the complete state graph' "$log" | tail -1 | sed 's/.* is //; s/\.$//' || true)"
    got=pass
    if grep -q '^Error:' "$log"; then
        name="$(grep -oE '^Error: (Invariant|Temporal properties|Action property) [A-Za-z0-9_]* *(is|were) violated' "$log" \
            | head -1 | awk '{print $3}')"
        got="violation:${name:-other}"
    fi
    if [[ "$got" == "$expect" ]]; then verdict=ok; else verdict=MISMATCH; failed=1; fi
    printf '%-9s %-38s expect=%-36s got=%-36s %s; depth %s; %ss\n' \
        "$verdict" "$cfg" "$expect" "$got" "$stats" "$depth" "$secs"
    if [[ "$verdict" == MISMATCH ]]; then
        sed 's/^/    /' "$log" | tail -40
    fi
done
exit "$failed"
