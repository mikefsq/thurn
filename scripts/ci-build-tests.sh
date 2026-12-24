#!/usr/bin/env bash
# Compile each graph used by the Linux suites before handing it to another job.
set -euo pipefail
mkdir -p target/ci-reports
export CARGO_LOG=cargo::core::compiler::fingerprint=info
run() {
    local label=$1; shift
    local start=$SECONDS
    cargo "$@" --timings 2>&1 | tee "target/ci-reports/$label.log"
    if [[ -n ${GITHUB_STEP_SUMMARY:-} ]]; then
        echo "- $label: $((SECONDS - start)) seconds" >> "$GITHUB_STEP_SUMMARY"
    fi
    if [[ -f ${CARGO_TARGET_DIR:-target}/cargo-timings/cargo-timing.html ]]; then
        cp "${CARGO_TARGET_DIR:-target}/cargo-timings/cargo-timing.html" "target/ci-reports/$label.html"
    fi
}
run tests test --locked --workspace --features thurn-app/test-support --no-run
# Explicitly prepare the narrowed target graphs as well: Cargo can unify their
# features differently from a workspace test build.
run calendar test --locked --workspace --features thurn-app/test-support --lib --bin thurn-cli --no-run
run crypto test --locked --workspace --features thurn-app/test-support --test crypto_roundtrip --no-run
run gui-tests test --locked --workspace --features thurn-app/test-support --bin thurn --no-run
run integration-lib test --locked --workspace --features thurn-app/test-support --lib --no-run
run integration-dav test --locked --workspace --features thurn-app/test-support --test radicale --no-run
run binaries build --locked --features thurn-app/test-support --bin thurn --bin thurn-cli
bash scripts/ci-cargo-cache.sh record
