#!/usr/bin/env bash
# Build each feature set once; run its archive on any number of same-OS runners.
set -euo pipefail

usage='usage: scripts/ci-nextest.sh archive|run workspace|workspace-without-daemon|daemon ARCHIVE_DIR [PARTITION]'
mode=${1:?$usage}
suite=${2:?$usage}
archives=${3:?$usage}
target_dir=${CARGO_TARGET_DIR:-$PWD/target}
if [ "$(basename "$target_dir")" != target ]; then
  echo 'The archive launcher requires a Cargo output directory named target.' >&2
  exit 64
fi
partition=()
case "$mode:$#" in
  archive:3|run:3) ;;
  run:4) partition=(--partition "$4") ;;
  *) echo "$usage" >&2; exit 64 ;;
esac
case "$suite" in workspace|workspace-without-daemon|daemon) ;; *) echo "$usage" >&2; exit 64 ;; esac

archive() {
  local name=$1
  shift
  cargo nextest archive --profile ci --archive-file "$archives/$name.tar.zst" \
    --zstd-level 1 --locked "$@"
}

build_workspace_fixtures() {
  local suffix='' example
  case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) suffix=.exe ;; esac
  local fixtures="$target_dir/ci-test-fixtures"
  rm -rf "$fixtures"
  mkdir -p "$fixtures/default" "$fixtures/test-support" "$fixtures/desktop-approval"

  # Keep the features of the original fixture builds, not the unified workspace
  # features. The three ck-subc variants share the same filename in target/debug.
  cargo build --locked -p subc-core --bin ck-subc --bin fake-aft-stub
  cp "$target_dir/debug/ck-subc$suffix" "$target_dir/debug/fake-aft-stub$suffix" "$fixtures/default/"
  cargo build --locked -p subc-core --bin ck-subc --features test-support
  cp "$target_dir/debug/ck-subc$suffix" "$fixtures/test-support/"
  cargo build --locked -p subc-core --bin ck-subc-under-test --features test-support
  cp "$target_dir/debug/ck-subc-under-test$suffix" "$fixtures/test-support/"
  cargo build --locked -p subc-core --bin ck-subc \
    --features subc-core/test-support,subc-daemon/test-support,subc-daemon/dev-desktop-approval
  cp "$target_dir/debug/ck-subc$suffix" "$fixtures/desktop-approval/"

  cargo build --locked -p subc-client-rs --example activity-module --example echo-module \
    --example operator-confirm-module --example prefix-owner --example scope-owner
  for example in activity-module echo-module operator-confirm-module prefix-owner scope-owner; do
    cp "$target_dir/debug/examples/$example$suffix" "$fixtures/default/"
  done
  cargo build --locked -p ck-bus --example activity-reader
  cp "$target_dir/debug/examples/activity-reader$suffix" "$fixtures/default/"
  cargo build --locked -p ck-bus --bin ck-bus
  cp "$target_dir/debug/ck-bus$suffix" "$fixtures/default/"
  cargo build --locked -p cortexkit-bus-testkit --example bus-test-module
  cp "$target_dir/debug/examples/bus-test-module$suffix" "$fixtures/default/"
}

run_archive() {
  # Some integration tests use compile-time CARGO_BIN_EXE paths. The checkout
  # and extracted target tree must be at the same paths as on the archive runner.
  # Nextest appends "target" to --extract-to, even when Cargo's target is not
  # under the checkout (for example on a remote build host).
  cargo nextest run --profile ci --archive-file "$archives/$1.tar.zst" \
    --workspace-remap "$PWD" --extract-to "$(dirname "$target_dir")" --extract-overwrite \
    --no-fail-fast --status-level fail --final-status-level fail ${partition[@]+"${partition[@]}"}
}

case "$mode" in
  archive)
    mkdir -p "$archives"
    git rev-parse --show-toplevel > "$archives/workspace-path.txt"
    if [ "$suite" != daemon ]; then build_workspace_fixtures; fi
    # These are the same helper builds used by scripts/gate.sh. Explicitly name
    # ck-subc-under-test because --bins can deduplicate its shared main.rs.
    cargo build --locked -p subc-core -p subc-daemon --bins --features subc-core/test-support,subc-daemon/test-support
    cargo build --locked -p subc-core --bin ck-subc-under-test --features test-support
    if [ "$suite" != daemon ]; then
      archive workspace --workspace --exclude subc-daemon --all-targets --features ck-bus/test-support
      rm -rf "$target_dir/ci-test-fixtures"
    fi
    if [ "$suite" != workspace-without-daemon ]; then
      archive daemon -p subc-daemon --all-targets --features test-support,dev-desktop-approval
      # Without desktop approval, the daemon must refuse an unverified app.
      archive daemon-release -p subc-daemon --lib --features test-support
    fi
    ;;
  run)
    workspace=$(git rev-parse --show-toplevel)
    IFS= read -r built_workspace < "$archives/workspace-path.txt"
    if [ "$workspace" != "$built_workspace" ]; then
      printf 'Test binaries were built in %s, but the checkout is %s\n' "$built_workspace" "$workspace" >&2
      exit 1
    fi
    failed=0
    if [ "$suite" != daemon ]; then
      fixture_root="$target_dir/ci-test-fixtures"
      case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) fixture_root="$(cygpath -aw "$fixture_root")" ;; esac
      if [ "$(uname -s)" = Linux ]; then
        # The bus tests skip themselves where a program they start is missing. The
        # Linux job has all of them, nats-server too, so there it is a failure.
        export CK_SUBC_BIN="$fixture_root/test-support/ck-subc-under-test"
        export CK_BUS_BIN="$fixture_root/default/ck-bus"
        export CK_BUS_TESTKIT_REQUIRE=1
      fi
      SUBC_TEST_FIXTURE_ROOT="$fixture_root" run_archive workspace || failed=1
    fi
    if [ "$suite" != workspace-without-daemon ]; then
      run_archive daemon || failed=1
      run_archive daemon-release || failed=1
    fi
    exit "$failed"
    ;;
esac
