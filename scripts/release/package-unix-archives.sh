#!/usr/bin/env bash
# Package the installable subconscious binaries with convention-derived names.
# Every archive carries THIRD-PARTY-NOTICES.md, which third_party_notices.py wrote to
# <source-dir>/notices/<binary>/ beforehand. A macOS app already has it inside, under
# its signature.
set -euo pipefail

OS="${1:?usage: $0 <darwin|linux> <arm64|x64> <source-dir> <dist-dir>}"
ARCH="${2:?usage: $0 <darwin|linux> <arm64|x64> <source-dir> <dist-dir>}"
SOURCE_DIR="${3:?usage: $0 <darwin|linux> <arm64|x64> <source-dir> <dist-dir>}"
DIST_DIR="${4:?usage: $0 <darwin|linux> <arm64|x64> <source-dir> <dist-dir>}"
BINARIES=(ck ck-subc ck-subc-mcp ck-script-runner-bun ck-script-runner-python ck-nats-server ck-nats-engine ck-bus ck-menu ck-mcp-stdio-adapter ck-sandbox-launch)

case "$OS" in
  darwin|linux) ;;
  *)
    echo "unsupported archive OS: ${OS}" >&2
    exit 1
    ;;
esac

case "$ARCH" in
  arm64|x64) ;;
  *)
    echo "unsupported archive architecture: ${ARCH}" >&2
    exit 1
    ;;
esac

command -v zip >/dev/null || {
  echo "zip is required to package release archives" >&2
  exit 1
}
command -v shasum >/dev/null || {
  echo "shasum is required to create release digest sidecars" >&2
  exit 1
}
if [[ "$OS" == darwin ]]; then
  command -v ditto >/dev/null || {
    echo "ditto is required to preserve macOS bundle signatures" >&2
    exit 1
  }
fi

# The shipped ck must not carry the test-only release-index key path: a build
# whose feature set was unified from a test invocation would honour an
# environment-supplied verifying key, turning the signature check into
# configuration. The binary answers for its own build shape; refuse otherwise.
# For an Intel Mac cross-build, the release checks this on the finished ZIP
# on an Intel runner before it can produce the candidate sums.
if [[ "$OS-$ARCH:${CK_RELEASE_CROSS_MACOS:-0}" != darwin-x64:1 ]]; then
  shape="$("${SOURCE_DIR}/ck" --ck-build-shape 2>/dev/null || true)"
  if [[ "$shape" != "test-support: off" ]]; then
    echo "refusing to package ck: build shape is '${shape}', expected 'test-support: off'" >&2
    exit 1
  fi
fi

mkdir -p "$DIST_DIR"
for binary in "${BINARIES[@]}"; do # nonempty-array: literal release binaries
  source_path="${SOURCE_DIR}/${binary}"
  archive_name="${binary}-${OS}-${ARCH}.zip"
  archive_path="${DIST_DIR}/${archive_name}"

  bundle=
  case "$OS/$binary" in
    darwin/ck-subc) bundle=Subconscious.app ;;
    darwin/ck-menu) bundle=CortexKit.app ;;
  esac
  if [[ -n "$bundle" ]]; then
    source_path="${SOURCE_DIR}/${bundle}"
    [[ -f "$source_path/Contents/MacOS/$binary" && -f "$source_path/Contents/Info.plist" ]] || {
      echo "missing $binary bundle: ${source_path}" >&2
      exit 1
    }
    notices="$source_path/Contents/Resources/THIRD-PARTY-NOTICES.md"
  elif [[ ! -f "$source_path" ]]; then
    echo "missing release binary: ${source_path}" >&2
    exit 1
  else
    notices="${SOURCE_DIR}/notices/${binary}/THIRD-PARTY-NOTICES.md"
  fi
  [[ -s "$notices" ]] || {
    echo "refusing to package ${binary}: missing third-party notices: ${notices}" >&2
    exit 1
  }

  rm -f "$archive_path" "${archive_path}.sha256"
  if [[ -n "$bundle" ]]; then
    ditto -c -k --keepParent "$source_path" "$archive_path"
  else
    zip -q -j "$archive_path" "$source_path" "$notices"
  fi
  # Generate from within dist so `shasum -c` receives the exact published name,
  # not a runner-local directory prefix.
  (
    cd "$DIST_DIR"
    shasum -a 256 "$archive_name" > "${archive_name}.sha256"
  )
done
