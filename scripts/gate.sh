#!/usr/bin/env bash
# Keep check commands here so local runs and CI use the same verdicts.
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"
VECTOR_PYTHON="$ROOT/target/gate-python/bin/python3"

usage() {
  cat <<'HELP'
Usage: scripts/gate.sh {fast|lint|test|swift|ts|all} [check]

  fast   Formatting; committed crate versions; offline locked Cargo metadata;
         path-dependency policy and its tests; CortexKit layout (every tracked
         path under .cortexkit is on the allowlist); Markdown links and
         test citations; documentation pages of the modules released here; source-file size pins;
         when a push to master can rely on its pull request's tests; license notices set up for
         every release archive; every wire-vector generator and SHA256SUMS;
         installer ShellCheck, Unix installer contract, and shell self-tests
         for release and placement scripts. Fails at the first bad check.
  lint   Check that Linux release builds do not enable test-support, then run
         CI's workspace all-targets and release clippy, subc-core all-targets
         clippy, then both workspace invocations for x86_64-pc-windows-gnu, and
         subc-os checked on its own for that target, where no other crate can
         switch on a windows-sys feature it forgot to declare, and subc-os checked
         for x86_64-unknown-linux-musl, because the libc crate declares fewer
         functions for musl and modules link subc-os into static musl binaries.
         The untargeted checks use the host: run on Linux for CI's Linux verdict.
         Install the Windows Rust target beforehand; cross-checking is not a
         substitute for CI's native Windows/MSVC lint and execution.
  test   SLOW. Linux only; best on a machine with many cores.
         Build subc-core helper binaries first, then one whole-workspace
         --all-targets --locked --no-fail-fast test invocation for every crate
         but the daemon, the daemon's own targets with its dev approval
         surface, published wire compatibility tests, workspace doc tests,
         and CK alpha's setup, CLI and Unix inode selections with their nonzero-test
         guards. Independent checks still run after a failure.
         Requires CI's nats-server v2.15.0 on PATH (not a stand-in).
  swift  macOS + Xcode only: swift package resolve and swift test, plus generic
         iOS and macOS 13.0 xcodebuild builds with signing disabled.
  ts     CI's subc-client, store, log and POSIX private-files typechecks/tests;
         build the sibling packages first; prebuild ck-subc and run the live
         client suite with its nonzero-test guard. Use CI's Bun versions (latest
         for the main clients, 1.4.2 for private-files) for matching runtimes.
  all    Run fast, lint, test (Linux only), swift (macOS only), and ts, reporting
         a one-line PASS/FAIL/SKIP verdict for every stage; failure is nonzero.

Prerequisites / network:
  No tools are installed by this script. Provide Rust stable + clippy/rustfmt,
  Python 3, the pinned vector environment below, ShellCheck, jq, zip/unzip, and
  Bun with each client's frozen-lockfile dependencies already installed.
  Tool, pip, Bun dependency and pinned nats-server downloads remain CI setup:
  they require network. The gate itself does not do those downloads. Cargo
  lint/build/test and the path-policy checker can fetch crates; fast's lockfile
  metadata is locked AND offline.
  Swift's package has no external dependencies; resolving it is local.
  Vector regeneration uses ONLY target/gate-python/bin/python3, never system
  Python, so cryptographic dependency versions match CI. One-time setup:
    python3 -m venv target/gate-python && for requirements in vectors/*/requirements.txt; do target/gate-python/bin/pip install -r "$requirements"; done

Version comparisons:
  GATE_BASE=<ref> scripts/gate.sh fast
  Defaults to origin/master if available, otherwise HEAD^ (printed explicitly).
  Like CI, the version checker compares COMMITTED history through HEAD, not
  uncommitted source/manifests. Commit your candidate before trusting that check.
  No base is fetched by the gate; CI retains its event-base fetch/deepening.

CI adapters (optional [check], for the existing job boundaries and conditions):
  fast: fmt, versions, metadata, metadata-online, paths, layout, links,
        module-pages, citations, file-size, tested-run, notices, log-manifests, core-unsafe, unbound, vectors, vector <vectors/name/>, shellcheck,
        installer, shell-tests
  lint: linux-release-features, workspace, release, alpha, windows, windows-release, musl
  test: workspace, workspace-without-daemon, daemon, published-wire-compat, docs, alpha-setup,
        alpha-cli, alpha-inode, alpha-protection (whole updates and setups with settings
        protection; Linux and macOS, not part of a run without a check name)
  swift: test, ios, macos
  ts: subc-client, store, log, private-files, typecheck <pkg>, unit <pkg>, live
  metadata-online is CI's original --locked metadata (may fetch crates).

CI-only (not claimed by a local PASS):
  * Native Windows Rust tests/doctests, Windows self-update and PowerShell
    installer analysis/Pester/PATH/legacy tests: need Windows and its modules.
  * private-files MSVC x64/ARM64 prebuilds, PE/import/long-path checks and negative
    controls, ACL/second-user/module-path tests, Node/Bun runtime-version and
    emulated-x64 legs: need real Windows hosts, users and distribution artifacts.
  * private-files foreign-owner POSIX fixture and kernel cgroup tests: require
    root (and writable Linux cgroup v2 for the latter); no sudo in this gate.
  * CI's before/after build tree snapshot remains around the CI job; the local
    test stage also compares snapshots around its builds/tests.
  * Design approval: GitHub issue labels, PR/check writes and trusted no-checkout
    execution; never run contributor code in pull_request_target.
  * Tag/release-only work: tag/version assertions, registry publication/state,
    native release archives, glibc-2.28/architecture and Debian-10 Docker probes,
    signing/notarization, asset inventories/uploads and OIDC need release tags,
    release toolchains, services or credentials. release.yml reuses ci.yml;
    release-npm.yml's client typecheck/test commands are covered by ts.

Pins, golden conformance and manifest-count assertions implemented as Rust or
client tests stay in those suites; CI has no separate fast commands for them.
HELP
}

STAGE=${1:---help}
CHECK=${2:-}
CURRENT_STEP=initialization
CHECKS=0
SCRATCH=
finished=

finish() {
  local rc=$?
  if [ -n "$SCRATCH" ] && [ -f "$SCRATCH/tree-before.txt" ]; then
    if tree_check; then :; else
      echo '[gate] FAIL: build changed the tree snapshot' >&2
      rc=1
    fi
  fi
  if [ -n "$SCRATCH" ]; then rm -rf "$SCRATCH"; fi
  if [ "$rc" -eq 0 ] && [ "${finished:-}" != 1 ]; then
    echo '[gate] exited early without finishing (possible unbound variable)' >&2
    rc=1
  fi
  if [ "$rc" -eq 0 ]; then
    printf '[gate] PASS %s%s (%s checks)\n' "$STAGE" "${CHECK:+/$CHECK}" "$CHECKS"
  else
    printf '[gate] FAIL %s%s: %s (exit %s)\n' "$STAGE" "${CHECK:+/$CHECK}" "$CURRENT_STEP" "$rc" >&2
  fi
  exit "$rc"
}

step() {
  CURRENT_STEP=$1
  shift
  printf '\n[gate] %s: %s\n' "$STAGE" "$CURRENT_STEP"
  printf ' +'; printf ' %q' "$@"; printf '\n'
  "$@"
  CHECKS=$((CHECKS + 1))
}

scratch() {
  if [ -z "$SCRATCH" ]; then
    mkdir -p "$ROOT/target/scratch"
    SCRATCH=$(mktemp -d "$ROOT/target/scratch/gate.XXXXXX")
  fi
}

invalid_check() { echo "Unknown $STAGE check: $CHECK (see --help)" >&2; exit 2; }

versions() {
  local base=${GATE_BASE:-}
  if [ -z "$base" ]; then
    if git rev-parse --verify --quiet origin/master >/dev/null; then
      base=origin/master
    else
      base=HEAD^
    fi
  fi
  echo "Version comparison: $base...HEAD (committed changes only)"
  bash scripts/fleet/check-wire-crate-versions.sh "$base"
}

metadata() { cargo metadata --format-version 1 --locked "$@" >/dev/null; }

require_vector_python() {
  if [ ! -x "$VECTOR_PYTHON" ]; then
    echo 'Missing pinned vector Python: target/gate-python/bin/python3' >&2
    echo 'One-time setup (downloads the committed requirements; the gate never installs them):' >&2
    echo 'python3 -m venv target/gate-python && for requirements in vectors/*/requirements.txt; do target/gate-python/bin/pip install -r "$requirements"; done' >&2
    return 1
  fi
}

# The lines each module may log, which `ck doctor` reads. A changed log line needs a new
# manifest: run the same command without --check.
log_manifests() {
  if ! command -v cortexkit-log-manifest >/dev/null 2>&1; then
    echo '[gate] skipped: log manifests (cargo install --locked cortexkit-log-manifest); CI checks them'
    return 0
  fi
  local crate
  for crate in ck-bus ck-nats-server ck-inspect subc-mcp; do
    step "Log manifest of $crate" cortexkit-log-manifest --check --crate "crates/$crate"
  done
}

vectors() {
  local directory
  for directory in vectors/*/; do
    vector "$directory"
  done
}

vector() {
  local directory=$1
  if [ -f "${directory}generate.py" ]; then
    step 'Pinned vector Python prerequisite' require_vector_python
    step "Regenerate ${directory}" "$VECTOR_PYTHON" "${directory}generate.py" --check
  fi
  step "Checksums ${directory}" vector_sums "$directory"
}

vector_sums() (
  cd "$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum --check --strict SHA256SUMS
  else
    shasum -a 256 --check --strict SHA256SUMS
  fi
)

fast_check() {
  case "$1" in
    fmt) step 'Formatting (cargo fmt)' cargo fmt --all -- --check ;;
    versions) step 'Crate versions and sibling requirements' versions ;;
    metadata) step 'Locked offline Cargo metadata' metadata --offline ;;
    metadata-online) step 'Locked Cargo metadata' metadata ;;
    paths)
      step 'Path dependencies' bash scripts/checks/no-external-path-deps.sh
      step 'Path dependency checker tests' bash scripts/checks/no-external-path-deps.test.sh ;;
    layout) step 'CortexKit layout and tracked ignored files' bash scripts/check-cortexkit-layout.sh ;;
    links) step 'Markdown links' python3 scripts/checks/check-md-links.py ;;
    module-pages)
      step 'Module documentation pages' python3 scripts/checks/check-module-pages.py
      step 'Module documentation page check tests' python3 scripts/checks/test_module_pages.py ;;
    citations) step 'Documentation test citations' python3 scripts/checks/check-doc-test-citations.py ;;
    file-size)
      step 'Source file size checker tests' python3 scripts/checks/test_file_size.py
      step 'Source file size pins' python3 scripts/checks/check-file-size.py ;;
    tested-run) step 'Rules for relying on a tested pull request' python3 -B scripts/checks/test_ci_tested_run.py ;;
    notices)
      step 'License notices for release archives' python3 scripts/checks/check-release-notices.py
      step 'License notices script tests' python3 scripts/checks/test_release_notices.py
      step 'Recognised Alfonso release guard' python3 -B scripts/release/test_recognised_alfonso.py
      step 'Core release candidate rules' python3 -B scripts/release/test_core_candidate.py ;;
    log-manifests) log_manifests ;;
    core-unsafe) step 'Single subc-core unsafe exception' python3 scripts/checks/check-core-unsafe.py ;;
    unbound)
      step 'Unbound-variable fail-open hazards' bash scripts/checks/no-unbound-fail-open.sh
      step 'Unbound-variable checker tests' bash scripts/checks/no-unbound-fail-open.test.sh ;;
    vectors) vectors ;;
    vector) vector "${2:?vector directory required}" ;;
    shellcheck) step 'Installer ShellCheck' shellcheck --shell=bash scripts/install/install.sh scripts/install/tests/install.sh.test ;;
    installer) step 'Unix installer contract' bash scripts/install/tests/install.sh.test ;;
    shell-tests)
      step 'Release inventory fixtures' bash scripts/checks/ck-alpha-release-inventory.test
      step 'Crate version checker fixtures' bash scripts/fleet/tests/check-wire-crate-versions.sh.test
      step 'Module CLI face fixtures' bash scripts/fleet/tests/place-module-faces.sh
      step 'Module reexec guard fixtures' bash scripts/fleet/tests/place-module-reexec.sh
      step 'Module debuggable placement fixtures' bash scripts/fleet/tests/place-module-debuggable.sh
      step 'Module rollback fixtures' bash scripts/fleet/tests/place-module-rollback.sh
      step 'Module terminal placement fixtures' bash scripts/fleet/tests/place-module-terminal.sh
      step 'Development placement record fixtures' bash scripts/fleet/tests/write-dev-origin-record.sh
      step 'Store snapshot fixtures' bash scripts/fleet/tests/snapshot-store.sh
      step 'Signing identity fixtures (stubbed tools)' bash scripts/release/test-macos-sign-notarize.sh
      step 'macOS menu bundle fixtures' bash scripts/release/test-macos-menu-bundle.sh
      step 'Runner entitlement allowlist' python3 scripts/release/test-runner-entitlements.py
      step 'Unix release archive fixtures' bash scripts/release/test-package-unix-archives.sh
      step 'Unpublished crate detector fixtures' bash scripts/release/tests/unpublished-wire-crates.sh.test ;;
    *) invalid_check ;;
  esac
}

linux_release_features() {
  local target rc=0
  for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
    printf 'Checking Linux release features for %s\n' "$target"
    # Cover the packages in both Linux release builds and exclude dev-dependency edges.
    # Read each package's resolved features, not just individual feature edges.
    if ! cargo tree --locked -e features,normal,build --target "$target" \
      -p subc-core -p subc-mcp -p ck-nats-server -p ck-bus -p ck-menu \
      --prefix none --format '{p} [{f}]' | awk -v target="$target" '
        /^(subc-daemon|subc-core|cortexkit-release-index) v/ &&
        /\[([^]]*,)?test-support(,[^]]*)?\]( \(\*\))?$/ && !reported[$1] {
          printf "%s: %s has test-support enabled\n", target, $1
          reported[$1] = 1
          failed = 1
        }
        END { exit failed }
      ' >&2; then
      rc=1
    fi
  done
  return "$rc"
}

lint_check() {
  case "$1" in
    linux-release-features) step 'Linux release builds exclude test-support' linux_release_features ;;
    workspace) step 'Workspace clippy (all targets)' cargo clippy --workspace --all-targets --locked -- -D warnings ;;
    release) step 'Workspace clippy (release)' cargo clippy --workspace --release --locked -- -D warnings ;;
    alpha) step 'Alpha clippy' cargo clippy -p subc-core --all-targets --locked -- -D warnings ;;
    windows)
      step 'Windows workspace clippy (all targets)' cargo clippy --workspace --all-targets --locked --target x86_64-pc-windows-gnu -- -D warnings
      step 'Windows subc-os on its own (declared windows-sys features)' cargo check -p subc-os --locked --no-default-features --target x86_64-pc-windows-gnu ;;
    windows-release) step 'Windows workspace clippy (release)' cargo clippy --workspace --release --locked --target x86_64-pc-windows-gnu -- -D warnings ;;
    musl) step 'subc-os for linux-musl' cargo check -p subc-os --locked --target x86_64-unknown-linux-musl ;;
    *) invalid_check ;;
  esac
}

# A separate process preserves errexit even when the caller collects failures.
# Otherwise Bash disables errexit throughout a function used in an if condition.
collect() {
  local check rc=0
  for check in "$@"; do
    if bash "$ROOT/scripts/gate.sh" "$STAGE" "$check"; then
      CHECKS=$((CHECKS + 1))
    else
      rc=1
    fi
  done
  CURRENT_STEP='independent checks (see named failures above)'
  return "$rc"
}

alpha_logged() {
  local pattern=$1
  shift
  scratch
  "$@" 2>&1 | tee "$SCRATCH/alpha.log"
  grep -Eq "$pattern" "$SCRATCH/alpha.log"
}

test_check() {
  case "$1" in
    workspace|workspace-without-daemon|daemon)
      scratch
      git status --porcelain | sort > "$SCRATCH/tree-before.txt"
      # Daemon tests launch feature-gated fixtures from both packages. Cargo's
      # test scheduling does not guarantee those binaries exist before a test.
      step 'Build helper binaries (test-support)' cargo build --locked -p subc-core -p subc-daemon --bins --features subc-core/test-support,subc-daemon/test-support
      # ck-subc and ck-subc-under-test share src/main.rs, and `--bins` builds
      # only one target per source file, so name the daemon fixture itself.
      step 'Build the daemon fixture binary (test-support)' cargo build --locked -p subc-core --bin ck-subc-under-test --features test-support
      if [ "$1" != daemon ]; then
        # With --all-targets, Cargo builds an example only as a test of its own, not
        # as the program that the bus test kit's tests start.
        step 'Build the bus test programs' cargo build --locked -p ck-bus -p cortexkit-bus-testkit --bin ck-bus --example bus-test-module
        # The bus tests skip themselves where a program they start is missing. Here
        # all of them have to be there, nats-server too, so that is a failure.
        local target_dir=${CARGO_TARGET_DIR:-$ROOT/target}
        # ck-bus integration tests shorten the probe period and timeout of the
        # spawned ck-bus binary's health check.
        CK_SUBC_BIN=$target_dir/debug/ck-subc-under-test CK_BUS_BIN=$target_dir/debug/ck-bus CK_BUS_TESTKIT_REQUIRE=1 \
          step 'Whole-workspace tests (except the daemon)' cargo test --workspace --exclude subc-daemon --all-targets --locked --no-fail-fast --features ck-bus/test-support
      fi
      if [ "$1" != workspace-without-daemon ]; then
        # The config gate's approval tests approve settings changes from a desktop
        # app the daemon can't verify, which the daemon accepts only when built
        # with dev-desktop-approval (release daemons never are). Turning the
        # feature on in the workspace test would also change the daemon that
        # other crates' tests link, so the daemon's own targets run separately.
        step 'Daemon tests (test-support, dev-desktop-approval)' cargo test -p subc-daemon --all-targets --locked --no-fail-fast --features test-support,dev-desktop-approval
        # Tests marked cfg(not(feature = "dev-desktop-approval")) check release
        # behaviour (an unverified desktop app is refused). The run above
        # compiles them out, so run the daemon's unit tests once without it.
        step 'Daemon unit tests (test-support, release features)' cargo test -p subc-daemon --lib --locked --no-fail-fast --features test-support
        step 'Workspace scratch fence wrapper' bash scripts/checks/test-scratch-fence.sh
      fi ;;
    published-wire-compat) step 'Published wire decoder compatibility' cargo test --manifest-path crates/published-wire-compat/Cargo.toml --target-dir target/published-wire-compat --locked ;;
    docs) step 'Workspace doctests' cargo test --workspace --doc --locked ;;
    alpha-setup) step 'Alpha setup selection (nonzero tests)' alpha_logged 'test result: ok\. [1-9][0-9]* passed;' cargo test -p subc-core --lib --locked setup:: ;;
    alpha-cli)
      # Most of these tests wait for programs that they start, so more of them than there
      # are processors can run at once. CI installs nextest, whose settings say how many,
      # and which stops a test that never ends. The tests are the same without it.
      if command -v cargo-nextest >/dev/null 2>&1; then
        step 'Alpha CLI update-check contract' cargo nextest run --profile ci -p subc-core --test ck_cli --locked \
          --cargo-verbose --no-fail-fast --status-level slow --final-status-level fail
      else
        step 'Alpha CLI update-check contract' cargo test -p subc-core --test ck_cli --locked -v
      fi ;;
    alpha-inode)
      step 'Unix journaled self-update contract (exactly one test)' alpha_logged 'test result: ok\. 1 passed;' cargo test -p subc-core --lib --locked setup::install_journal::tests::crash::replacing_and_restoring_a_running_unix_ck_keeps_both_processes_alive -- --exact ;;
    alpha-protection)
      step 'Local MCP adapter for the scenarios' cargo build --locked -p mcp-stdio-adapter --bins
      # A service that has no desktop app to approve anything.
      step 'Service without a desktop app' cargo build --locked -p subc-core --bin ck-subc-under-test --features test-support
      cp target/debug/ck-subc-under-test target/debug/service-without-desktop
      UPDATES_WITHOUT_DESKTOP=$PWD/target/debug/service-without-desktop \
        UPDATES_MCP_ADAPTER=$PWD/target/debug/ck-mcp-stdio-adapter \
        step 'Updates and setups with settings protection' alpha_logged 'test result: ok\. [1-9][0-9]* passed;' \
        cargo test --locked -p subc-core --features test-support,subc-daemon/dev-desktop-approval \
        --test updates_with_settings_approval -- --ignored --test-threads 2 ;;
    *) invalid_check ;;
  esac
}

tree_check() {
  git status --porcelain | sort > "$SCRATCH/tree-after.txt"
  if ! diff -q "$SCRATCH/tree-before.txt" "$SCRATCH/tree-after.txt" >/dev/null; then
    echo 'the build rewrote tracked files:' >&2
    diff "$SCRATCH/tree-before.txt" "$SCRATCH/tree-after.txt" >&2 || true
    git diff >&2
    return 1
  fi
}

swift_command() (
  cd clients/subc-client-swift
  nice -n 10 "$@"
)

swift_check() {
  step 'Resolve Swift package dependencies' swift_command swift package resolve
  case "$1" in
    test) step 'Swift package tests' swift_command swift test ;;
    ios)
      step 'Generic iOS build' swift_command xcodebuild -scheme SubcFed -destination 'generic/platform=iOS' -derivedDataPath .build/xcode-derived CODE_SIGNING_ALLOWED=NO build ;;
    macos)
      step 'Generic macOS 13.0 build' swift_command xcodebuild -scheme SubcFed -destination 'generic/platform=macOS' -derivedDataPath .build/xcode-derived-macos MACOSX_DEPLOYMENT_TARGET=13.0 CODE_SIGNING_ALLOWED=NO build ;;
    *) invalid_check ;;
  esac
}

client_command() (
  case "$1" in subc-client|store|log|private-files) ;; *) invalid_check ;; esac
  cd "clients/$1"
  shift
  "$@"
)

live_suite() {
  scratch
  (
    cd clients/subc-client
    RUN_SUBC_LIVE=1 bun test tests/live-handshake.test.ts tests/live-provider.test.ts tests/live-streaming.test.ts 2>&1 | tee "$SCRATCH/live.log"
  )
  local passed
  # A skipped describe also exits zero; an absent pass line must count as zero.
  passed=$(sed -nE 's/^[[:space:]]*([0-9]+) pass.*/\1/p' "$SCRATCH/live.log" | head -1)
  if [ "${passed:-0}" -eq 0 ]; then
    echo 'live suite executed no tests -- RUN_SUBC_LIVE did not open the gate' >&2
    return 1
  fi
  echo "live suite executed ${passed} tests against a real daemon"
}

ts_check() {
  local pkg=$1 rc=0
  case "$pkg" in
    typecheck) step "Typecheck ${2:?package required}" client_command "$2" bun run typecheck ;;
    unit)
      if [ "${2:?package required}" = private-files ]; then
        step 'POSIX private-files tests' client_command private-files bun run test
      else
        step "Unit tests $2" client_command "$2" bun test
      fi ;;
    live) step 'Live daemon suite (nonzero tests)' live_suite ;;
    subc-client|store|log|private-files)
      case "$pkg" in
        store|log) step 'Build sibling private-files' client_command private-files bun run build ;;
      esac
      if [ "$pkg" = log ]; then step 'Build sibling store' client_command store bun run build; fi
      if [ "$pkg" = private-files ]; then step 'Bun version' bun --version; fi
      if bash "$ROOT/scripts/gate.sh" ts typecheck "$pkg"; then :; else rc=1; fi
      if bash "$ROOT/scripts/gate.sh" ts unit "$pkg"; then :; else rc=1; fi
      if [ "$pkg" = subc-client ] && [ "$(uname -s)" = Linux ]; then
        # The live scope-ownership test also spawns fake-aft-stub as its routed target.
        step 'Prebuild live daemon' cargo build --locked -p subc-core --bin ck-subc --bin fake-aft-stub
        if bash "$ROOT/scripts/gate.sh" ts live; then :; else rc=1; fi
      fi
      CURRENT_STEP="${pkg} checks (see named failures above)"
      return "$rc" ;;
    *) invalid_check ;;
  esac
}

case "$STAGE" in
  -h|--help|help) usage; finished=1; exit 0 ;;
  fast|lint|test|swift|ts|all) ;;
  *) usage >&2; exit 2 ;;
esac

if [ "$STAGE" = all ]; then
  result=0
  for stage in fast lint test swift ts; do
    case "$stage:$(uname -s)" in
      test:Linux|swift:Darwin|fast:*|lint:*|ts:*) ;;
      *) printf '[gate] SKIP %s (see --help for required host)\n' "$stage"; continue ;;
    esac
    if bash "$ROOT/scripts/gate.sh" "$stage"; then :; else result=1; fi
  done
  finished=1
  exit "$result"
fi

trap finish EXIT
case "$STAGE" in
  fast)
    if [ -n "$CHECK" ]; then fast_check "$CHECK" "${3:-}"; else
      step 'Pinned vector Python prerequisite' require_vector_python
      for check in fmt versions metadata paths layout links module-pages citations file-size tested-run notices log-manifests core-unsafe unbound vectors shellcheck installer shell-tests; do fast_check "$check"; done
    fi ;;
  lint)
    if [ -n "$CHECK" ]; then lint_check "$CHECK"; else collect linux-release-features workspace release alpha windows windows-release musl; fi ;;
  test)
    if [ -n "$CHECK" ]; then test_check "$CHECK"; else
      CURRENT_STEP='Linux build-server prerequisite'
      if [ "$(uname -s)" != Linux ]; then echo 'The test stage runs on Linux only; use a Linux machine with many cores.' >&2; exit 2; fi
      scratch
      git status --porcelain | sort > "$SCRATCH/tree-before.txt"
      collect workspace published-wire-compat docs alpha-setup alpha-cli alpha-inode
    fi ;;
  swift)
    CURRENT_STEP='macOS/Xcode prerequisite'
    if [ "$(uname -s)" != Darwin ]; then echo 'The swift stage requires macOS and Xcode.' >&2; exit 2; fi
    if [ -n "$CHECK" ]; then swift_check "$CHECK"; else collect test ios macos; fi ;;
  ts)
    if [ -n "$CHECK" ]; then ts_check "$CHECK" "${3:-}"; else collect subc-client store log private-files; fi ;;
esac
finished=1
