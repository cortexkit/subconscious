#!/usr/bin/env bash
# Link the menu against GTK3 on the oldest supported glibc, not the runner's GTK.
set -euo pipefail

target="${1:?usage: $0 <linux-rust-target>}"
case "$target/$(uname -m)" in
  x86_64-unknown-linux-gnu/x86_64|aarch64-unknown-linux-gnu/aarch64) ;;
  *) echo "need a native Linux builder for $target" >&2; exit 2 ;;
esac
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
release="$root/target/$target/release"
rust_version=$(rustc --version | cut -d' ' -f2)
core_version=$("$release/ck" --version)
[[ "$core_version" == 'ck '* ]] || { echo "unrecognized ck --version output: $core_version" >&2; exit 1; }

docker run --rm -v "$root:/src:ro" -v "$release:/release" -w /src \
  -e RUST_VERSION="$rust_version" -e RUST_TARGET="$target" \
  -e EXPECTED_VERSION="ck-menu ${core_version#ck }" -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
  debian:10 bash -euo pipefail -c '
    # Buster is archived; apt still verifies the signed repository metadata.
    # The image carries the last security point releases (libc6 among them), so
    # the security and updates suites must be listed too, or the -dev packages
    # pinned to those versions cannot install.
    printf "%s\n" \
      "deb [check-valid-until=no] http://archive.debian.org/debian buster main" \
      "deb [check-valid-until=no] http://archive.debian.org/debian buster-updates main" \
      "deb [check-valid-until=no] http://archive.debian.org/debian-security buster/updates main" \
      > /etc/apt/sources.list
    apt-get update
    apt-get install -y --no-install-recommends \
      build-essential ca-certificates curl pkg-config libgtk-3-dev libayatana-appindicator3-dev
    curl --proto "=https" --tlsv1.2 -fsS https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain "$RUST_VERSION"
    export PATH="$HOME/.cargo/bin:$PATH"
    export CARGO_TARGET_DIR=/build
    cargo build --release --locked --target "$RUST_TARGET" -p ck-menu --bin ck-menu
    menu="$CARGO_TARGET_DIR/$RUST_TARGET/release/ck-menu"
    version=$(timeout 15s env -u DISPLAY -u WAYLAND_DISPLAY "$menu" --version)
    if [[ "$version" != "$EXPECTED_VERSION" ]]; then
      printf "Menu reported %s, expected %s\n" "$version" "$EXPECTED_VERSION" >&2
      exit 1
    fi
    printf "Debian 10 menu probe: %s\n" "$version"
    install -o "$HOST_UID" -g "$HOST_GID" -m 755 "$menu" /release/ck-menu
  '
