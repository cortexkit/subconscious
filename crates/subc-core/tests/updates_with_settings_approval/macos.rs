//! The parts of the test installation that macOS has in another form: the
//! service is an app bundle that launchd starts, and every program is signed.

use super::*;

/// Before the release that a module program carries, written as hexadecimal
/// digits. The text is part of the identifier in the program's signature,
/// because bytes after the end of the program would break that signature.
const MARK: &str = "updates-module.";

pub(super) fn service_program(data: &Path) -> PathBuf {
    data.join("apps/Subconscious.app/Contents/MacOS/ck-subc")
}

pub(super) fn definition(root: &Path) -> PathBuf {
    root.join("home/Library/LaunchAgents/cortexkit.subc.plist")
}

fn run(program: &str, args: &[&std::ffi::OsStr]) {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(output.status.success(), "{program} {args:?}: {output:?}");
}

pub(super) fn module_release(release: &Value) -> Vec<u8> {
    let folder = cortexkit_test_support::ScratchDir::new("upd-module");
    let path = folder.join("program");
    fs::copy(env!("CARGO_BIN_EXE_updates-module-fixture"), &path).unwrap();
    let hex: String = release
        .to_string()
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    run(
        "/usr/bin/codesign",
        &[
            "--force".as_ref(),
            "--sign".as_ref(),
            "-".as_ref(),
            "--identifier".as_ref(),
            format!("{MARK}{hex}").as_ref(),
            path.as_ref(),
        ],
    );
    fs::read(&path).unwrap()
}

/// The release in a module program. The signature is at the program's end.
pub(super) fn release_in(program: &[u8]) -> Option<Value> {
    let end = String::from_utf8_lossy(&program[program.len().saturating_sub(4 << 20)..]);
    let (_, release) = end.rsplit_once(MARK)?;
    let digits: Vec<_> = release.bytes().take_while(u8::is_ascii_hexdigit).collect();
    let bytes: Option<Vec<u8>> = digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect();
    serde_json::from_slice(&bytes?).ok()
}

/// The service's app, signed on this computer without a certificate. Its
/// program hands over to the service from this build under a name with which
/// the service accepts scripted answers to "Verify it's you".
pub(super) fn write_service(root: &Path, data: &Path) {
    let folder = root.join("service");
    fs::create_dir_all(&folder).unwrap();
    let service = folder.join("ckdev-subc");
    executable(&service, &fs::read(env!("CARGO_BIN_EXE_ck-subc")).unwrap());
    // The service looks for `ck` in the installation that it runs from. This
    // copy is outside of it, so it looks beside itself.
    executable(
        &folder.join("ck"),
        format!(
            "#!/bin/sh\nexec '{}' \"$@\"\n",
            data.join("bin/ck").display()
        )
        .as_bytes(),
    );
    let program = service_program(data);
    let contents = data.join("apps/Subconscious.app/Contents");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    executable(
        &program,
        format!("#!/bin/sh\nexec '{}' \"$@\"\n", service.display()).as_bytes(),
    );
    fs::write(
        contents.join("Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.cortexkit.daemon</string>
<key>CFBundleExecutable</key><string>ck-subc</string>
<key>CFBundleShortVersionString</key><string>{CORE}</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#
        ),
    )
    .unwrap();
    fs::write(contents.join("embedded.provisionprofile"), profile()).unwrap();
    run(
        "/usr/bin/codesign",
        &[
            "--force".as_ref(),
            "--sign".as_ref(),
            "-".as_ref(),
            data.join("apps/Subconscious.app").as_ref(),
        ],
    );
    let definition = definition(root);
    fs::create_dir_all(definition.parent().unwrap()).unwrap();
    // As setup writes it, or setup would write it again and restart the service.
    fs::write(
        definition,
        format!(
            "<plist version=\"1.0\"><dict><key>Label</key><string>cortexkit.subc</string><key>AssociatedBundleIdentifiers</key><array><string>io.cortexkit.menu</string></array><key>ProgramArguments</key><array><string>{}</string><string>--config-store-root</string><string>{}</string></array><key>EnvironmentVariables</key><dict><key>XDG_DATA_HOME</key><string>{}</string><key>XDG_CONFIG_HOME</key><string>{}</string></dict><key>RunAtLoad</key><true/><key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict><key>ThrottleInterval</key><integer>10</integer><key>ExitTimeOut</key><integer>35</integer><key>ProcessType</key><string>Interactive</string></dict></plist>",
            program.display(),
            data.join("config-store").display(),
            root.join("data").display(),
            root.join("config").display()
        ),
    )
    .unwrap();
}

/// A provisioning profile that names the service, signed with a key made for
/// this run.
fn profile() -> &'static [u8] {
    static PROFILE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    PROFILE.get_or_init(|| {
        let folder = cortexkit_test_support::ScratchDir::new("upd-profile");
        let path = |name: &str| folder.join(name).to_str().unwrap().to_owned();
        fs::write(
            path("profile.plist"),
            "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>Entitlements</key><dict>\
             <key>com.apple.application-identifier</key>\
             <string>5R5846NBPW.io.cortexkit.daemon</string></dict></dict></plist>\n",
        )
        .unwrap();
        for command in [
            format!(
                "req -x509 -newkey rsa:2048 -nodes -subj /CN=test -days 2 -keyout {} -out {}",
                path("key"),
                path("cert")
            ),
            format!(
                "smime -sign -binary -nodetach -outform DER -signer {} -inkey {} -in {} -out {}",
                path("cert"),
                path("key"),
                path("profile.plist"),
                path("profile")
            ),
        ] {
            let args: Vec<_> = command.split(' ').map(std::ffi::OsStr::new).collect();
            run("/usr/bin/openssl", &args);
        }
        fs::read(path("profile")).unwrap()
    })
}

/// Plays the `launchctl` commands that `ck` uses, for the one CortexKit
/// service. The real launchd knows one for each account, which would be that
/// of whoever runs the tests.
pub(super) const SERVICE_MANAGER: &str = r#"#!/bin/sh
root='@ROOT@'; state="$root/systemd"; registered="$state/registered"
definition="$root/home/Library/LaunchAgents/cortexkit.subc.plist"
echo "$*" >> "$state/calls"
alive() {
  pid=$(cat "$state/pid" 2>/dev/null) || return 1
  case "$(ps -ww -o stat= -o args= -p "$pid")" in
    ''|Z*) return 1 ;;
    # The number belongs to this test's service and to nobody else.
    *"$root"*) return 0 ;;
  esac
  return 1
}
start() {
  alive && return 0
  # launchd keeps the definition as it was when the service was registered.
  set -- $(cat "$registered")
  [ -x "$1" ] || { echo "the service's program $1 is missing" >&2; return 1; }
  cd /
  # As nohup, which needs a console and so fails in a job of a build server.
  (trap '' HUP; exec "$@") </dev/null >>"$state/service.log" 2>&1 &
  echo $! > "$state/pid"
}
stop() {
  alive || return 0
  kill -TERM "$pid"
  while alive; do sleep 0.05; done
}
case "$1" in
  print)
    case "$2" in */cortexkit.subc) ;; *) exit 0 ;; esac
    [ -f "$registered" ] || {
      echo "Could not find service \"cortexkit.subc\" in domain for user gui" >&2
      exit 113
    }
    if alive; then printf '\tstate = running\n\tpid = %s\n' "$pid"
    else printf '\tstate = not running\n\tlast exit code = 0\n'
    fi
    printf '\tprogram = %s\n\targuments = {\n' "$(head -1 "$registered")"
    cat "$registered"
    echo '}' ;;
  print-disabled) echo '"cortexkit.subc" => enabled' ;;
  bootout)
    [ -f "$registered" ] || { echo 'Boot-out failed: 3: No such process' >&2; exit 3; }
    stop
    rm "$registered" ;;
  bootstrap)
    [ -f "$registered" ] && { echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5; }
    /usr/libexec/PlistBuddy -c 'Print :ProgramArguments' "$definition" |
      sed '1d;$d;s/^ *//' > "$registered"
    start ;;
  kickstart) start ;;
  enable|disable) ;;
  *) echo "unexpected call: $*" >&2; exit 64 ;;
esac
"#;
