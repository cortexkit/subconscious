#!/usr/bin/env bash
# Sign, notarize, and package the macOS subconscious release archives.
# Use --sign-only to package signed rehearsal archives without notarization.
# <source-dir>/notices/ must already hold what third_party_notices.py generated.
set -euo pipefail

SOURCE_DIR="${1:?usage: $0 <source-dir> <dist-dir>}"
DIST_DIR="${2:?usage: $0 <source-dir> <dist-dir>}"
ARCH="${MACOS_ARCH:-arm64}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BINARIES=(ck ck-subc ck-subc-mcp ck-script-runner-bun ck-script-runner-python ck-nats-server ck-nats-engine ck-bus ck-menu ck-mcp-stdio-adapter ck-sandbox-launch)

fail() {
  echo "$*" >&2
  exit 1
}

case "$ARCH/${CK_RELEASE_CROSS_MACOS:-0}" in
  arm64/0|x64/0|x64/1) ;;
  *) fail "unsupported macOS packaging architecture: $ARCH" ;;
esac

bundle_name() {
  case "$1" in
    ck-subc) printf '%s\n' Subconscious.app ;;
    ck-menu) printf '%s\n' CortexKit.app ;;
  esac
}

all_identities="$(security find-identity -v -p codesigning)"
developer_id_identities="$(printf '%s\n' "$all_identities" | awk -F'"' '$2 ~ /^Developer ID Application:/ { print $2 }')"
if [[ -z "$developer_id_identities" ]]; then
  if grep -Fq '"Apple Development:' <<<"$all_identities"; then
    fail "refusing release: only an Apple Development identity is available; a Developer ID Application identity is required"
  fi
  fail "refusing release: no Developer ID Application signing identity is available"
fi

if [[ -n "${DEVELOPER_ID_APPLICATION_IDENTITY:-}" ]]; then
  if [[ "$DEVELOPER_ID_APPLICATION_IDENTITY" != "Developer ID Application:"* ]]; then
    fail "refusing release: configured signing identity is not a Developer ID Application identity"
  fi
  if ! grep -Fqx -- "$DEVELOPER_ID_APPLICATION_IDENTITY" <<<"$developer_id_identities"; then
    fail "refusing release: configured Developer ID Application identity is not available in the keychain"
  fi
  identity="$DEVELOPER_ID_APPLICATION_IDENTITY"
else
  identity_count="$(printf '%s\n' "$developer_id_identities" | awk 'NF { count += 1 } END { print count + 0 }')"
  if [[ "$identity_count" != "1" ]]; then
    fail "refusing release: set DEVELOPER_ID_APPLICATION_IDENTITY to choose one Developer ID Application identity"
  fi
  identity="$(printf '%s\n' "$developer_id_identities" | head -n 1)"
fi

# The embedded helper must be signed by this identity before Bun compiles it.
if [[ "${3:-}" == --print-identity ]]; then
  printf '%s\n' "$identity"
  exit 0
fi

: "${MACOS_DAEMON_PROFILE_PATH:?Daemon provisioning profile path is required}"

core_version=
for binary in "${BINARIES[@]}"; do # nonempty-array: literal release binaries
  binary_path="${SOURCE_DIR}/${binary}"
  bundle=$(bundle_name "$binary")
  [[ -f "$binary_path" ]] || fail "missing release binary: ${binary_path}"

  if [[ "$binary" == ck-subc ]]; then
    "$SCRIPT_DIR/macos-daemon-bundle.sh" "$binary_path" "$MACOS_DAEMON_PROFILE_PATH" "$identity" "$SOURCE_DIR" "$SOURCE_DIR/notices/$binary/THIRD-PARTY-NOTICES.md"
    binary_path="$SOURCE_DIR/$bundle"
  elif [[ "$binary" == ck-menu ]]; then
    "$SCRIPT_DIR/macos-menu-bundle.sh" "$binary_path" "$SOURCE_DIR" "$SOURCE_DIR/notices/$binary/THIRD-PARTY-NOTICES.md"
    binary_path="$SOURCE_DIR/$bundle"
    codesign --force --options runtime --timestamp --sign "$identity" "$binary_path"
  elif [[ "$binary" == ck-script-runner-bun ]]; then
    codesign --force --options runtime --timestamp --entitlements "$SCRIPT_DIR/../../clients/script-runner/entitlements.plist" --sign "$identity" "$binary_path"
    codesign -d --entitlements :- "$binary_path" 2>/dev/null | python3 "$SCRIPT_DIR/check-runner-entitlements.py"
  else
    codesign --force --options runtime --timestamp --sign "$identity" "$binary_path"
    if [[ "$binary" == ck-script-runner-python ]]; then
      entitlements="$(codesign -d --entitlements :- "$binary_path" 2>/dev/null)"
      [[ -z "$entitlements" ]] || fail "refusing Python runner: it carries entitlements: $entitlements"
    fi
  fi
  codesign --verify --strict --verbose=2 "$binary_path"

  # For a cross-build the native job runs this check on the finished archives.
  if [[ "${CK_RELEASE_CROSS_MACOS:-0}" == 0 ]]; then
    # Execute the signed binary: the hardened runtime can break a binary whose
    # signature still verifies perfectly. Use a separate ckdev-<name> path (a
    # renamed bundle for apps) to distinguish the run from an installed app.
    # A copy, not a hard link: macOS caches one executable path for each inode.
    smoke_name="ckdev-${binary#ck-}"
    # Under /tmp, not $TMPDIR: a fresh executable under the per-user TMPDIR can
    # stall its first system-policy evaluation for many minutes on macOS.
    smoke_dir="$(mktemp -d /tmp/subc-smoke.XXXXXX)"
    smoke_path="${smoke_dir}/${smoke_name}"
    if [[ -n "$bundle" ]]; then
      # The daemon's entitlements require its embedded profile.
      ditto "$binary_path" "$smoke_path.app"
      smoke_path="$smoke_path.app/Contents/MacOS/$binary"
    else
      cp -p "$binary_path" "$smoke_path"
    fi
    version_output="$("$smoke_path" --version)" || { rm -rf "$smoke_dir"; fail "signed binary refuses to run: ${binary}"; }
    rm -rf "$smoke_dir"
    [[ -n "$version_output" ]] || fail "signed binary produced no --version output: ${binary}"
    if [[ "$binary" == ck ]]; then
      [[ "$version_output" == 'ck '* ]] || fail "unrecognized signed ck --version output: $version_output"
      core_version=${version_output#ck }
    elif [[ "$binary" == ck-menu && "$version_output" != "ck-menu $core_version" ]]; then
      fail "signed ck-menu reports '$version_output', expected 'ck-menu $core_version'"
    fi
    echo "signed ${binary} runs: ${version_output}"
  fi

  # awk must consume codesign's whole output: an early `exit` on the first
  # match leaves codesign writing into a closed pipe, and under pipefail that
  # SIGPIPE (141) aborts the release before notarization, timing-dependently.
  signed_identity="$(
    codesign -dv --verbose=4 "$binary_path" 2>&1 |
      awk -F= '$1 == "Authority" && $2 ~ /^Developer ID Application:/ && !found { print $2; found = 1 }'
  )"
  if [[ "$signed_identity" != "$identity" ]]; then
    fail "refusing mixed signing identities before notarization: ${binary} has '${signed_identity:-no Developer ID Application authority}', expected '${identity}'"
  fi
done

if [[ "${3:-}" == --sign-only ]]; then
  exec "${SCRIPT_DIR}/package-unix-archives.sh" darwin "$ARCH" "$SOURCE_DIR" "$DIST_DIR"
fi

: "${APP_STORE_CONNECT_API_KEY_PATH:?App Store Connect API key path is required}"
: "${APP_STORE_CONNECT_API_KEY_ID:?App Store Connect API key ID is required}"
: "${APP_STORE_CONNECT_API_ISSUER_ID:?App Store Connect API issuer ID is required}"
[[ -r "$APP_STORE_CONNECT_API_KEY_PATH" ]] || fail "App Store Connect API key is not readable: ${APP_STORE_CONNECT_API_KEY_PATH}"

"${SCRIPT_DIR}/package-unix-archives.sh" darwin "$ARCH" "$SOURCE_DIR" "$DIST_DIR"

record_staple_pending() {
  local archive="$1"
  local message="Notarization completed for ${archive}, but stapling did not complete. The notarized archive is published unstapled for alpha distribution."

  echo "::warning title=staple-pending::${message}"
  if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    {
      echo "## staple-pending"
      echo
      echo "$message"
    } >> "$GITHUB_STEP_SUMMARY"
  else
    echo "staple-pending: ${message}" >&2
  fi
}

# Ask again after a pause when Apple couldn't be reached or its service had a
# fault. A release counts only when it was built in one go, so one second
# without a network would cost all of it. A refusal fails at once.
ask_apple() {
  local pause said status
  for pause in ${CK_NOTARY_PAUSES:-30 60 120} last; do
    status=0
    said=$(xcrun "$@" 2>&1) || status=$?
    printf '%s\n' "$said"
    [[ $status -ne 0 && "$pause" != last ]] || return "$status"
    grep -Eq 'statusCode: (nil|Optional\(5[0-9][0-9]\))|NSURLErrorDomain' <<< "$said" || return "$status"
    echo "Apple couldn't be reached, next try in ${pause} seconds" >&2
    sleep "$pause"
  done
}

for binary in "${BINARIES[@]}"; do # nonempty-array: literal release binaries
  archive="${DIST_DIR}/${binary}-darwin-${ARCH}.zip"
  bundle=$(bundle_name "$binary")
  ask_apple notarytool submit "$archive" \
    --key "$APP_STORE_CONNECT_API_KEY_PATH" \
    --key-id "$APP_STORE_CONNECT_API_KEY_ID" \
    --issuer "$APP_STORE_CONNECT_API_ISSUER_ID" \
    --wait

  if [[ -n "$bundle" ]]; then
    # Staple the app, not its transport zip, then publish the stapled bytes.
    ask_apple stapler staple "$SOURCE_DIR/$bundle"
    ask_apple stapler validate "$SOURCE_DIR/$bundle"
    rm -f "$archive"
    ditto -c -k --keepParent "$SOURCE_DIR/$bundle" "$archive"
  # Other binaries keep their existing notarized-but-unstapled fallback:
  # transport zips cannot always receive a ticket immediately.
  elif ! ask_apple stapler staple "$archive"; then
    record_staple_pending "$archive"
  fi

  # Recompute the digest sidecar from the bytes that will actually publish:
  # stapling mutates the archive when it succeeds, and a sidecar computed at
  # package time would then describe bytes nobody receives.
  (cd "$DIST_DIR" && shasum -a 256 "$(basename "$archive")" > "$(basename "$archive").sha256")
done
