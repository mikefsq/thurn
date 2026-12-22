#!/usr/bin/env bash
# Local Make entry points. Keep the test implementations shared with CI.
set -euo pipefail
cd "$(dirname "$0")/.."
native="workspace calendar crypto keyring maildir blitz gtk graph"
integration="storage mail security calendar graph"
case "$1" in
    help)
        echo
        echo "  make test TESTS=keyring,maildir,blitz    ($native)"
        echo "  make e2e  TESTS=storage,graph            ($integration)"
        echo "  Omit TESTS or set TESTS=all for every group in that suite."
        exit 0 ;;
    test) groups=$native ;;
    e2e) groups=$integration ;;
    *) exit 2 ;;
esac

# Check the complete request before starting a build or opening a keyring.
selection=${TESTS:-all}
if [[ $selection != all ]]; then
    list_pattern='^[a-z]+(,[a-z]+)*$'
    if [[ ! $selection =~ $list_pattern ]]; then
        echo "Expected comma-separated test groups. Choose from $groups" >&2
        exit 2
    fi
    IFS=, read -ra requested <<< "$selection"
    for name in "${requested[@]}"; do
        if [[ " $groups " != *" $name "* ]]; then
            echo "Unknown $1 group '$name'. Choose from $groups" >&2
            exit 2
        fi
    done
fi
selected() { [[ $selection == all || ,$selection, == *",$1,"* ]]; }

# Same parallel load on CI runners and local hosts: one test thread per online CPU.
RUST_TEST_THREADS=${RUST_TEST_THREADS:-$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN)}
export RUST_TEST_THREADS

if [[ $1 == e2e ]]; then
    # Start the services only after compiling both binaries. Reuse them across groups.
    assignments=$(python3 -I scripts/fixture.py env --profile dev)
    eval "$assignments"
    export THURN_TEST_CLI THURN_FIXTURE_CLI THURN_TEST_GRAPH_STALL=1
    # Full run checks fixture isolation and builds every test target before services start.
    if [[ $selection == all ]]; then scripts/e2e.sh prepare; fi
    set --
    for name in $integration; do
        if selected "$name"; then set -- "$@" "$name"; fi
    done
    exec scripts/testserver.sh run "$@"
fi

os=$(uname -s)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
native_path() {
    case "$os" in
        MINGW*|MSYS*) cygpath -aw "$1" ;;
        *) echo "$1" ;;
    esac
}
export THURN_KEYRING=0 GSK_RENDERER=cairo
# Space and non-ASCII name catch path quoting bugs.
export THURN_HOME="$(native_path "$work/Thurn Résumé")"
workspace_test() { cargo test --locked --workspace "$@"; }

# Take the executable path from Cargo, including custom target directories.
build_binary() {
    cargo build --locked --bin "$1" --message-format=json-render-diagnostics |
        python3 -I -c 'import json, sys
paths = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["target"]["name"] == sys.argv[1]]
path, = paths
print(path)' "$1"
}
gui_case() {
    local name=$1
    local THURN_HOME
    # macOS fixtures inspect the empty directory before profile discovery.
    # Windows needs to create the directory itself with a private ACL.
    if [[ $os == Darwin ]]; then
        THURN_HOME=$(mktemp -d "$work/gtk.XXXXXXXX")
    else
        THURN_HOME=$(native_path "$work/${name##*::}")
    fi
    export THURN_HOME
    if [[ $os == Darwin && $name != blitz::tests::offline_worker ]]; then
        workspace_test --features thurn-gui/macos-gui --test macos-gui -- --ignored "$name"
    else
        # A renamed case would otherwise pass with zero matches.
        workspace_test --bin thurn "$name" -- --ignored --exact | tee "$work/case.log"
        grep -q 'test result: ok. 1 passed' "$work/case.log"
    fi
}

if selected workspace; then
    workspace_test --no-fail-fast
    if [[ $os == MINGW* || $os == MSYS* ]]; then
        rustc --edition 2024 crates/thurn-core/tests/fixtures/filter.rs -o "$work/filter.exe"
        THURN_TEST_FILTER=$(native_path "$work/filter.exe") workspace_test --lib windows_filter_processes -- --ignored
    fi
fi
if selected calendar; then sh scripts/test-calendar-zones.sh; fi
if selected crypto; then bash scripts/test-crypto.sh; fi
if selected maildir || { selected keyring && [[ $os == Linux ]]; }; then
    THURN_TEST_CLI=$(build_binary thurn-cli)
    export THURN_TEST_CLI
fi
if selected keyring; then
    case "$os" in
        Linux) sh scripts/e2e_credentials.sh ;;
        Darwin) THURN_KEYRING=1 workspace_test --test macos_keychain -- --ignored ;;
        MINGW*|MSYS*) THURN_KEYRING=1 workspace_test --test windows_credentials -- --ignored ;;
        *) echo "No keyring tests for $os" >&2; exit 1 ;;
    esac
fi
if selected maildir; then sh scripts/test-installed-maildir.sh --cli-only; fi
if selected blitz; then
    if [[ $os == Linux ]]; then
        sh scripts/test-gui.sh --blitz-tests
    else
        THURN_TEST_BLITZ_BIN=$(build_binary thurn)
        export THURN_TEST_BLITZ_BIN
        gui_case blitz::tests::offline_worker
        gui_case blitz::tests::live_reader_switch
    fi
fi
if selected gtk; then
    if [[ $os == Linux ]]; then
        # CI arm64 runner set THURN_GTK_SUITE=--gtk-smoke.
        sh scripts/test-gui.sh "${THURN_GTK_SUITE:---gtk-tests}"
    else
        while read -r name; do gui_case "$name" </dev/null; done < scripts/gtk-smoke.txt
        if [[ $os == Darwin ]]; then gui_case tray::macos::dock_actions_and_background_lifetime; fi
    fi
fi
if selected graph; then
    cargo test --locked -p thurn-core --features graph-fixture
fi
