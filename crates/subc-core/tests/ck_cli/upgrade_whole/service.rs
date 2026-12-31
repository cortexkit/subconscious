//! An installation whose service really runs, and the release that updates it.
//!
//! `ck`, the service and the modules are programs from this build. Two things
//! are stand-ins. A shell script plays the service manager, because launchd
//! and systemd know one CortexKit service for each account, which would be the
//! real one of whoever runs the tests. Like a real service manager, it starts
//! whatever the definition on disk names. And the installed `ck-subc` is a
//! small script that hands over to the service from this build, so that two
//! versions of it can differ.

use super::*;
use crate::{common::kit::ShortRoot, upgrade_run::until, upgrade_undo};

/// `ck` and `ck-subc-mcp` belong to the same release component as the service,
/// so the release list names this version for them too.
pub(super) const CORE: &str = env!("CARGO_PKG_VERSION");
const OLD_CORE: &str = "0.17.9";
/// The module id and program of every module that the service runs.
pub(super) const MODULES: [(&str, &str); 5] = [
    ("claustrum", "ck-claustrum"),
    ("ckbus", "ck-bus"),
    ("nats-server", "ck-nats-server"),
    ("nats-hub", "ck-nats-server"),
    ("aft", "ck-aft"),
];

/// Where the installed service was before the update.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Origin {
    /// Where setup puts it today: an app bundle on macOS, else a file in `bin`.
    Usual,
    /// macOS had a file in `bin` as well, until the service became a bundle.
    #[cfg(target_os = "macos")]
    FlatFile,
}

/// The mode of a file, link or folder, which also tells these apart, and the
/// file's bytes or the link's target.
type Entry = (u32, Option<Vec<u8>>);

pub(super) struct Service {
    pub(super) folder: ShortRoot,
    pub(super) fixture: UpgradeFixture,
    pub(super) root: PathBuf,
}

/// A program with these bytes. A child writes it: a handle of this process
/// could be inherited by another test's child, and Linux refuses to start a
/// program that anyone has open for writing.
fn place(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // macOS remembers the signature of a file that ran, also for new content.
    let _ = fs::remove_file(path);
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    assert!(child.wait().unwrap().success());
}

#[cfg(target_os = "macos")]
fn run(program: &str, args: &[&std::ffi::OsStr]) {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(output.status.success(), "{program} {args:?}: {output:?}");
}

/// A module program. Its two versions differ in their bytes and are otherwise
/// the same.
pub(super) fn module(version: &str) -> Vec<u8> {
    let fixture = env!("CARGO_BIN_EXE_part-module-fixture");
    #[cfg(target_os = "macos")]
    {
        // Bytes after the end of the program would break its signature.
        let folder = TempDir::new("part-module");
        let path = folder.join("program");
        fs::copy(fixture, &path).unwrap();
        run(
            "/usr/bin/codesign",
            &[
                "--force".as_ref(),
                "--sign".as_ref(),
                "-".as_ref(),
                "--identifier".as_ref(),
                format!("ck-test-release.{version}").as_ref(),
                path.as_ref(),
            ],
        );
        fs::read(path).unwrap()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut image = fs::read(fixture).unwrap();
        image.extend_from_slice(format!("\nck-test-release:{version}").as_bytes());
        image
    }
}

/// The installed service, which writes down its version when it is started. As
/// on a busy computer, it takes a second until it can answer.
pub(super) fn service_program(version: &str) -> Vec<u8> {
    service_program_with_build(version, true)
}

fn service_program_with_build(version: &str, build_identity: bool) -> Vec<u8> {
    let build_info = if build_identity {
        String::new()
    } else {
        let record = json!({"core_version": version, "build_git_sha": null});
        format!("[ \"$1\" = --build-info ] && {{ echo '{record}'; exit 0; }}\n")
    };
    format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 'ck-subc {version}'; exit 0; }}\n\
         {build_info}\
         [ \"$1\" = --build-info ] || {{ echo '{version}' > \"$HOME/running-service\"; sleep 1; }}\n\
         exec '{}' \"$@\"\n",
        common::ckdev_subc_under_test().display()
    )
    .into_bytes()
}

/// The service's app bundle as a release has it, signed on this computer
/// without a certificate. `codesign` and `openssl` then check it as they check
/// a released one.
#[cfg(target_os = "macos")]
fn write_bundle(bundle: &Path, version: &str, program: &[u8]) {
    let contents = bundle.join("Contents");
    place(&contents.join("MacOS/ck-subc"), program);
    fs::create_dir_all(contents.join("Resources")).unwrap();
    fs::write(contents.join("Resources/notes.txt"), version).unwrap();
    std::os::unix::fs::symlink("notes.txt", contents.join("Resources/latest.txt")).unwrap();
    fs::write(
        contents.join("Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.cortexkit.daemon</string>
<key>CFBundleExecutable</key><string>ck-subc</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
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
            bundle.as_ref(),
        ],
    );
}

/// A provisioning profile that names the service, signed with a key made for
/// this run.
#[cfg(target_os = "macos")]
fn profile() -> &'static [u8] {
    static PROFILE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    PROFILE.get_or_init(|| {
        let folder = TempDir::new("service-profile");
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

/// Every entry below `path`, by its place in it.
pub(super) fn tree(path: &Path) -> BTreeMap<PathBuf, Entry> {
    fn walk(root: &Path, path: &Path, all: &mut BTreeMap<PathBuf, Entry>) {
        use std::os::unix::{ffi::OsStringExt as _, fs::PermissionsExt as _};
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return;
        };
        let content = if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(root, &entry.unwrap().path(), all);
            }
            None
        } else if metadata.is_symlink() {
            Some(fs::read_link(path).unwrap().into_os_string().into_vec())
        } else {
            Some(fs::read(path).unwrap())
        };
        all.insert(
            path.strip_prefix(root).unwrap().to_owned(),
            (metadata.permissions().mode(), content),
        );
    }
    let mut all = BTreeMap::new();
    walk(path, path, &mut all);
    all
}

/// Fails with the entries that differ: their modes, and their contents or, for
/// a large file, its checksum.
pub(super) fn assert_same(
    before: &BTreeMap<PathBuf, Entry>,
    after: &BTreeMap<PathBuf, Entry>,
    why: &str,
) {
    let show = |entry: Option<&Entry>| match entry {
        None => "nothing".into(),
        Some((mode, None)) => format!("mode {mode:o}"),
        Some((mode, Some(bytes))) if bytes.len() > 1 << 16 => {
            format!("mode {mode:o}, SHA-256 {}", sha256_hex(bytes))
        }
        Some((mode, Some(bytes))) => format!("mode {mode:o}, {:?}", text(bytes)),
    };
    let differ: String = before
        .keys()
        .chain(after.keys().filter(|path| !before.contains_key(*path)))
        .filter(|path| before.get(*path) != after.get(*path))
        .map(|path| {
            let [before, after] = [before, after].map(|tree| show(tree.get(path)));
            format!(
                "{}\n  before: {before}\n  after:  {after}\n",
                path.display()
            )
        })
        .collect();
    assert!(differ.is_empty(), "these differ:\n{differ}{why}");
}

/// The service manager. `hold` in the test's folder makes it stay in its next
/// restart after it started the service: the file becomes `held`, and the
/// restart goes on when that is gone. So a test can end `ck` at a known place.
const MANAGER: &str = r#"#!/bin/sh
s='@SHORT@'; home='@HOME@'; definition='@DEFINITION@'
echo "$*" >> "$s/manager"
running() {
  pid=$(cat "$s/pid" 2>/dev/null) || return 1
  case "$(ps -ww -o stat= -o args= -p "$pid")" in
    ''|Z*) return 1 ;;
    # The number belongs to this test's service and to nobody else.
    *"$home"*) return 0 ;;
  esac
  return 1
}
start() {
  running && return 0
  # launchd keeps the definition as it was when the service was registered.
  if [ "$(uname)" = Darwin ]; then set -- $(cat "$s/registered")
  else set -- $(sed -n 's/^ExecStart=//p' "$definition" | tr -d '"')
  fi
  # The service's own data is elsewhere, and `ck` finds it through this link.
  [ -e '@ROOT@/run' ] || ln -s "$s/cortexkit/run" '@ROOT@/run'
  [ -x "$1" ] || { echo "the service's program $1 is missing" >&2; return 1; }
  cd /
  # A service doesn't end with the terminal in which somebody starts it.
  $(command -v setsid) env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$home" TMPDIR="$s/tmp" \
    XDG_CONFIG_HOME="$home/.config" XDG_DATA_HOME="$s" XDG_RUNTIME_DIR="$s/runtime" \
    SUBC_CONNECTION_FILE="$s/runtime/subc-connection.json" SUBC_PORT=0 \
    SUBC_CGROUP_PLACEMENT=disabled SUBC_TEST_CONFIG_GATE=1 \
    SUBC_TEST_OPERATOR_SCRIPT="$s/answers" \
    "$@" </dev/null >>"$s/service.log" 2>&1 &
  echo $! > "$s/pid"
}
stop() {
  running || return 0
  kill -TERM "$pid"
  while running; do sleep 0.05; done
}
hold() {
  mv "$s/hold" "$s/held" 2>/dev/null || return 0
  while [ -f "$s/held" ]; do sleep 0.05; done
}
hold_stopped() {
  mv "$s/hold-stopped" "$s/held-stopped" 2>/dev/null || return 0
  while [ -f "$s/held-stopped" ]; do sleep 0.05; done
  exit 0
}
if [ "$(basename "$0")" = systemctl ]; then
  [ "$1" = --user ] && shift
  case "$1" in
    show)
      echo "FragmentPath=$definition"
      echo NeedDaemonReload=no ;;
    is-enabled) echo enabled ;;
    is-active) if running; then echo active; else echo inactive; exit 3; fi ;;
    start) start ;;
    stop) stop ;;
    restart) stop; hold_stopped; start || exit 1; hold ;;
    enable|disable|daemon-reload|show-environment) ;;
    *) echo "unexpected call: $*" >&2; exit 64 ;;
  esac
  exit
fi
registered="$s/registered"
case "$1" in
  print)
    case "$2" in */cortexkit.subc) ;; *) exit 0 ;; esac
    [ -f "$registered" ] || {
      echo "Could not find service \"cortexkit.subc\" in domain for user gui" >&2
      exit 113
    }
    if running; then printf '\tstate = running\n\tpid = %s\n' "$pid"
    else printf '\tstate = not running\n\tlast exit code = 0\n'
    fi
    printf '\tprogram = %s\n\targuments = {\n' "$(head -1 "$registered")"
    cat "$registered"
    echo '}' ;;
  print-disabled) echo '"cortexkit.subc" => enabled' ;;
  bootout)
    [ -f "$registered" ] || { echo 'Boot-out failed: 3: No such process' >&2; exit 3; }
    stop
    rm "$registered"
    hold_stopped ;;
  bootstrap)
    [ -f "$registered" ] && { echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5; }
    /usr/libexec/PlistBuddy -c 'Print :ProgramArguments' "$definition" |
      sed '1d;$d;s/^ *//' > "$registered"
    start || exit 1
    hold ;;
  kickstart) start ;;
  enable|disable) ;;
  *) echo "unexpected call: $*" >&2; exit 64 ;;
esac
"#;

impl Service {
    /// The installation, with its service and all its modules running.
    pub(super) fn start(from: Origin) -> Self {
        // A build that doesn't know its commit can't prove that it runs.
        let build = Command::new(common::ckdev_subc_under_test())
            .arg("--build-info")
            .output()
            .unwrap();
        let build: Value = serde_json::from_slice(&build.stdout).unwrap();
        assert!(
            build["build_git_sha"].is_string(),
            "An update proves that the new service runs by the commit it was built from, and a \
             build with uncommitted changes names none. Commit, then run this test again: {build}"
        );
        let (mut fixture, root) = upgrade_undo::undoable_installation();
        let folder = ShortRoot::create_short_socket_root();
        fixture.connection_file = folder.join("runtime/subc-connection.json");
        for name in ["runtime", "tmp", "tools"] {
            subc_os::create_private_directory_exclusive(&folder.join(name)).unwrap();
        }
        // The service's socket needs a short path, so its data folder isn't the
        // installation. `ck` finds what it writes there through this link.
        let run = folder.join("cortexkit/run");
        for private in [run.parent().unwrap(), &run] {
            subc_os::create_private_directory_exclusive(private).unwrap();
        }
        std::os::unix::fs::symlink(&run, root.join("run")).unwrap();
        // Nothing here asks for approval, and nothing may ask on a real screen.
        fs::write(folder.join("answers"), "approve\n".repeat(50)).unwrap();
        let service = Self {
            folder,
            fixture,
            root,
        };
        service.install(from);
        service.write_settings();
        service.write_manager();
        let started = service.manager(if cfg!(target_os = "macos") {
            &["bootstrap", "gui/0", "definition"]
        } else {
            &["--user", "start", "cortexkit-subc.service"]
        });
        assert!(started.status.success(), "{started:?}");
        service.until_everything_runs();
        assert_eq!(service.running_version(), OLD_CORE);
        service
    }

    /// The service's program, where an update puts it.
    pub(super) fn program(&self) -> PathBuf {
        fixture_binary_path(&self.root.join("bin"), "ck-subc")
    }

    pub(super) fn flat_file(&self) -> PathBuf {
        self.root.join("bin/ck-subc")
    }

    pub(super) fn put_hand_built_service_on_disk(&self) {
        place(
            &self.program(),
            &service_program_with_build(OLD_CORE, false),
        );
    }

    /// Everything of the installed service: its bundle, or its program.
    pub(super) fn installed_service(&self) -> BTreeMap<PathBuf, Entry> {
        tree(&if cfg!(target_os = "macos") {
            self.root.join("apps/Subconscious.app")
        } else {
            self.flat_file()
        })
    }

    /// The version of the service that was started last.
    pub(super) fn running_version(&self) -> String {
        let version = fs::read_to_string(self.fixture.home.join("running-service"));
        version.unwrap_or_default().trim().to_owned()
    }

    fn install(&self, from: Origin) {
        fs::remove_dir_all(self.root.join("nats")).unwrap();
        #[cfg(target_os = "macos")]
        let installed = {
            fs::remove_dir_all(self.root.join("apps")).unwrap();
            if from == Origin::FlatFile {
                let installed = self.flat_file();
                place(&installed, &service_program(OLD_CORE));
                let definition = runtime_definition(&self.fixture.home);
                let text = fs::read_to_string(&definition).unwrap();
                let bundled = self.program();
                assert!(text.contains(bundled.to_str().unwrap()), "{text}");
                let text = text.replace(bundled.to_str().unwrap(), installed.to_str().unwrap());
                fs::write(&definition, text).unwrap();
                installed
            } else {
                write_bundle(
                    &self.root.join("apps/Subconscious.app"),
                    OLD_CORE,
                    &service_program(OLD_CORE),
                );
                self.program()
            }
        };
        #[cfg(not(target_os = "macos"))]
        let installed = {
            assert!(from == Origin::Usual);
            let installed = self.flat_file();
            place(&installed, &service_program(OLD_CORE));
            installed
        };
        let old = module("old");
        for (_, binary) in MODULES {
            place(&self.root.join("bin").join(binary), &old);
        }
        let nats = self.root.join("nats");
        fs::create_dir(&nats).unwrap();
        fs::write(nats.join("operator.jwt"), "fixture operator JWT").unwrap();
        fs::write(nats.join("server.conf"), "fixture NATS configuration").unwrap();
        fs::write(nats.join("system_account"), "fixture-system-account").unwrap();

        let manifest = self.root.join("installer-manifest.json");
        let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        let rows = inventory["mutations"].as_array_mut().unwrap();
        for row in rows.iter_mut() {
            let mut path = PathBuf::from(row["path"].as_str().unwrap());
            if path.ends_with("ck-subc") {
                path = installed.clone();
                row["path"] = json!(path);
                row["component"] = json!("core");
                row["version"] = json!(OLD_CORE);
            }
            if row["kind"] == "managed-binary" {
                row["sha256"] = json!(sha256_hex(&fs::read(&path).unwrap()));
            }
        }
        rows.push(json!({
            "kind": "bus-trust", "path": nats, "state": "applied",
            "root_pub": "78".repeat(32), "signer_pub": public_half(SIGNER_ID),
            "sysaccount_pub": public_half(SYSACCOUNT_ID), "activation_pending": false,
        }));
        fs::write(
            &manifest,
            format!("{}\n", subc_jsonc::to_string_pretty_sorted(&inventory)),
        )
        .unwrap();
    }

    fn write_settings(&self) {
        let bin = self.root.join("bin");
        let nats = self.root.join("nats");
        let settings = json!({
            "version": 1,
            "storage": {"backend": "sqlite"},
            "modules": {
                "claustrum": {"program": bin.join("ck-claustrum"), "registration_channel": true, "reserved": true},
                "aft": {"program": bin.join("ck-aft"), "registration_channel": true, "reserved": true},
                "ckbus": {"program": bin.join("ck-bus"), "args": [], "env": bus_env(&nats),
                    "registration_channel": true, "reserved": true, "enabled": true},
                "nats-server": {"program": bin.join("ck-nats-server"),
                    "args": ["-c", nats.join("server.conf"), "--subc", self.fixture.connection_file],
                    "protocol": "subc", "health": {"cadence_ms": 30000, "deadline_ms": 5000},
                    "registration_channel": true, "reserved": true, "enabled": true},
                "nats-hub": fixture_hub_entry(&bin, &self.root),
            },
        });
        fs::write(
            self.fixture.home.join(".config/cortexkit/subc.jsonc"),
            serde_json::to_vec_pretty(&settings).unwrap(),
        )
        .unwrap();
    }

    fn write_manager(&self) {
        let script = MANAGER
            .replace("@SHORT@", self.folder.path().to_str().unwrap())
            .replace("@HOME@", self.fixture.home.to_str().unwrap())
            .replace("@ROOT@", self.root.to_str().unwrap())
            .replace(
                "@DEFINITION@",
                runtime_definition(&self.fixture.home).to_str().unwrap(),
            );
        write_executable(
            &self.folder.join("tools").join(service_manager_program()),
            &script,
        );
        write_executable(
            &self.folder.join("tools/loginctl"),
            "#!/bin/sh\necho 'Linger=yes'\n",
        );
    }

    fn manager(&self, args: &[&str]) -> Output {
        Command::new(self.folder.join("tools").join(service_manager_program()))
            .args(args)
            .output()
            .unwrap()
    }

    /// The installed `ck`, with this installation's service manager and the
    /// system's own `codesign`, `openssl` and `ditto`.
    pub(super) fn command(&self, index: &SignedIndex, args: &[&str]) -> Command {
        let mut command = upgrade_undo::command(&self.fixture, index, args);
        let path = std::env::join_paths(
            std::iter::once(self.folder.join("tools"))
                .chain(std::env::split_paths(&system_path_only())),
        )
        .unwrap();
        command
            .env("PATH", path)
            .env("CK_TEST_CK_VERSION", CORE)
            .env("CK_TEST_SUBC_MCP_VERSION", CORE)
            .env("XDG_RUNTIME_DIR", self.folder.join("runtime"))
            .env("SUBC_CONNECTION_FILE", &self.fixture.connection_file)
            .env_remove("CK_TEST_SERVICE_WAIT_MS")
            .env("XDG_STATE_HOME", self.fixture.home.join("state"))
            .stdin(std::process::Stdio::null());
        // The service, its modules and its manager answer for themselves here.
        for name in [
            "CK_TEST_SETUP_CONTROL_OK",
            "CK_TEST_SETUP_MODULES",
            "CK_TEST_UPGRADE_INITIAL_RUNNING",
            "CK_TEST_UPGRADE_UNDO_STACK_OK",
        ] {
            command.env_remove(name);
        }
        command
    }

    pub(super) fn ck(&self, index: &SignedIndex, args: &[&str]) -> Output {
        self.command(index, args).output().unwrap()
    }

    /// What an update may change: the installation, its settings and the
    /// service's definition. Not the records of updates and release lists, nor
    /// what the service and the message bus keep for themselves. The rows of
    /// the inventory have no order, so they are sorted here.
    pub(super) fn state(&self) -> BTreeMap<PathBuf, Entry> {
        let mut all = tree(&self.root);
        all.retain(|path, _| {
            ![
                "claustrum",
                "config-store",
                "installer.lock",
                "nats",
                "release-archives",
                "release-index",
                "run",
                "setup",
                "stack.lock",
                "updates",
                "windows",
            ]
            .iter()
            .any(|own| path.starts_with(own))
        });
        // The folder itself.
        all.remove(Path::new(""));
        let home = &self.fixture.home;
        for outside in [home.join(".config/cortexkit"), runtime_definition(home)] {
            for (path, entry) in tree(&outside) {
                all.insert(outside.join(path), entry);
            }
        }
        let mut rows: Vec<_> = self.inventory().iter().map(Value::to_string).collect();
        rows.sort();
        let manifest = all.get_mut(Path::new("installer-manifest.json")).unwrap();
        manifest.1 = Some(rows.join("\n").into_bytes());
        all
    }

    pub(super) fn inventory(&self) -> Vec<Value> {
        let manifest = self.root.join("installer-manifest.json");
        let inventory: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
        inventory["mutations"].as_array().unwrap().clone()
    }

    /// The process and the running program of a module, as the service sees them.
    fn module(&self, module: &str) -> Option<u64> {
        let mut command = ck_command();
        let output = command
            .args(["--json", "--subc"])
            .arg(&self.fixture.connection_file)
            .args(["provenance", module])
            .output()
            .unwrap();
        let answer: Value = serde_json::from_slice(&output.stdout).ok()?;
        let observed = &answer["modules"][0]["daemon_observed"];
        // The image that runs is the one that is installed.
        (observed["running_image"]["status"] == "match")
            .then(|| observed["pid"].as_u64())
            .flatten()
    }

    /// The service answers, and every module runs the program that is
    /// installed. Returns their processes.
    pub(super) fn until_everything_runs(&self) -> BTreeMap<&'static str, u64> {
        MODULES
            .into_iter()
            .map(|(module, _)| {
                let mut found = None;
                until_or(
                    || format!("{module} doesn't run\n{}", self.log()),
                    || {
                        found = self.module(module);
                        found.is_some()
                    },
                );
                (module, found.unwrap())
            })
            .collect()
    }

    /// Nothing is left of an update that is over.
    pub(super) fn assert_tidy(&self, said: &str) {
        assert!(
            !self.root.join("installer.journal").exists(),
            "the install journal is open\n{said}"
        );
        let left: Vec<_> = tree(&self.root)
            .into_keys()
            .filter(|path| path.to_string_lossy().contains(".ck-install-"))
            .collect();
        assert!(left.is_empty(), "left over: {left:?}\n{said}");
        #[cfg(target_os = "macos")]
        {
            let mut apps: Vec<_> = tree(&self.root.join("apps"))
                .into_keys()
                .filter(|path| path.components().count() == 1)
                .collect();
            apps.retain(|path| path != Path::new("Subconscious.app"));
            assert!(apps.is_empty(), "left over: {apps:?}\n{said}");
        }
    }

    /// The service of `version` is installed at `program` as the inventory
    /// says, its definition names it, and it runs with all its modules.
    pub(super) fn assert_whole(&self, program: &Path, version: &str, said: &str) {
        self.assert_tidy(said);
        let rows = self.inventory();
        let rows: Vec<_> = rows
            .iter()
            .filter(|row| Path::new(row["path"].as_str().unwrap()).ends_with("ck-subc"))
            .collect();
        assert_eq!(rows.len(), 1, "{rows:#?}\n{said}");
        assert_eq!(rows[0]["path"], json!(program), "{said}");
        assert_eq!(rows[0]["version"], version, "{said}");
        let bytes = fs::read(program).unwrap_or_else(|error| panic!("{error}\n{said}"));
        assert_eq!(bytes, service_program(version), "{said}");
        assert_eq!(rows[0]["sha256"], sha256_hex(&bytes), "{said}");
        let definition = fs::read_to_string(runtime_definition(&self.fixture.home)).unwrap();
        assert!(
            definition.contains(program.to_str().unwrap()),
            "{definition}\n{said}"
        );
        self.until_everything_runs();
        assert_eq!(self.running_version(), version, "{said}");
        #[cfg(target_os = "macos")]
        if program == self.program() {
            let bundle = self.root.join("apps/Subconscious.app");
            run(
                "/usr/bin/codesign",
                &["--verify".as_ref(), "--strict".as_ref(), bundle.as_ref()],
            );
        }
    }

    pub(super) fn log(&self) -> String {
        let read = |name: &str| fs::read_to_string(self.folder.join(name)).unwrap_or_default();
        let mut log = format!(
            "--- service manager\n{}--- service\n{}",
            read("manager"),
            read("service.log")
        );
        for (path, (_, content)) in tree(&self.folder.join("cortexkit/run/logs")) {
            if let Some(content) = content {
                log += &format!("--- {}\n{}", path.display(), text(&content));
            }
        }
        log
    }

    /// Runs `ck` and ends it, as a power cut would, when the service manager
    /// has started the new service and `ck` doesn't know it yet.
    pub(super) fn cut_off_at_restart(&self, index: &SignedIndex, args: &[&str]) {
        fs::write(self.folder.join("hold"), "").unwrap();
        let held = self.folder.join("held");
        let output = fs::File::create(self.folder.join("cut-off")).unwrap();
        let mut ck = self
            .command(index, args)
            .env("CK_TEST_NO_KEEPER", "1")
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        let mut ended = false;
        until_or(
            || format!("ck didn't restart the service\n{}", self.log()),
            || {
                ended = ck.try_wait().unwrap().is_some();
                ended || held.exists()
            },
        );
        if !ended {
            ck.kill().unwrap();
            ck.wait().unwrap();
        }
        assert!(
            !ended,
            "ck ended before the restart\n{}\n{}",
            fs::read_to_string(self.folder.join("cut-off")).unwrap(),
            self.log()
        );
        fs::remove_file(held).unwrap();
    }

    /// Runs `ck` and ends it at one of the installer's own crash points.
    pub(super) fn cut_off_at(&self, index: &SignedIndex, args: &[&str], point: &str) {
        let mut command = self.command(index, args);
        command.env("CK_TEST_NO_KEEPER", "1");
        install_crashes::kill_at(command, &self.folder.join(point), point);
    }
}

/// [`until`] with an explanation that is only made when it is needed.
fn until_or(why: impl Fn() -> String, mut done: impl FnMut() -> bool) {
    let waited = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        until("it took too long", &mut done);
    }));
    if waited.is_err() {
        panic!("{}", why());
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // Also lets go of a manager that still waits.
        let _ = fs::remove_file(self.folder.join("hold"));
        let _ = fs::remove_file(self.folder.join("held"));
        self.manager(if cfg!(target_os = "macos") {
            &["bootout", "gui/0/cortexkit.subc"]
        } else {
            &["--user", "stop", "cortexkit-subc.service"]
        });
    }
}

/// A release list and what an installation has after the update to it.
pub(super) struct Release {
    pub(super) index: SignedIndex,
    /// The checksum of the archive with the new service.
    pub(super) archive: String,
    /// What the archive has of the service, as [`Service::installed_service`]
    /// reports it.
    pub(super) service: BTreeMap<PathBuf, Entry>,
}

/// A release with a new service, and with new versions of `modules`. The
/// message bus's server comes with its engine.
pub(super) fn release(modules: &[&'static str]) -> Release {
    release_with_program(modules, &service_program(CORE))
}

pub(super) fn release_without_service_identity() -> Release {
    release_with_program(
        &["ck-aft", "ck-nats-server"],
        &service_program_with_build(CORE, false),
    )
}

fn release_with_program(modules: &[&'static str], program: &[u8]) -> Release {
    let folder = TempDir::new("service-release");
    #[cfg(target_os = "macos")]
    let (service, tree) = {
        let bundle = folder.join("Subconscious.app");
        write_bundle(&bundle, CORE, program);
        let archive = folder.join("service.zip");
        run(
            "/usr/bin/ditto",
            &[
                "-c".as_ref(),
                "-k".as_ref(),
                "--keepParent".as_ref(),
                bundle.as_ref(),
                archive.as_ref(),
            ],
        );
        (fs::read(archive).unwrap(), tree(&bundle))
    };
    #[cfg(not(target_os = "macos"))]
    let (service, tree) = {
        let path = folder.join("ck-subc");
        place(&path, program);
        (stored_zip(&[("ck-subc", program)]), tree(&path))
    };
    let archive = sha256_hex(&service);
    let program = sha256_hex(program);
    let new = (!modules.is_empty()).then(|| module("new"));
    let index = serve_signed_index(|base| {
        let (mut document, mut assets) = current_upgrade_index(base);
        // Only `ck setup` looks for it.
        document["components"]["account"] =
            account_fixture_release(base, &mut assets, &host_target());
        document["components"]["core"]["release"] = json!(format!("subc-core-v{CORE}"));
        document["components"]["core"]["version"] = json!(CORE);
        let mut add = |component: &str, binary: &str, bytes: Vec<u8>, reports: Option<&str>| {
            document["components"][component]["assets"][host_target()][binary] = fixture_asset(
                format!("{base}/new-{binary}.zip"),
                sha256_hex(&bytes),
                bytes.len() as u64,
                reports,
            );
            assets.insert(format!("/new-{binary}.zip"), bytes);
        };
        add("core", "ck-subc", service, Some(CORE));
        for &binary in modules {
            let component = if binary == "ck-aft" { "aft" } else { "core" };
            let bytes = stored_zip(&[(binary, new.as_ref().unwrap())]);
            add(component, binary, bytes, None);
        }
        if modules.contains(&"ck-nats-server") {
            let engine: &[u8] = b"#!/bin/sh\n# new\necho 'ck-nats-engine 0.1.1'\n";
            let bytes = stored_zip(&[("ck-nats-engine", engine)]);
            add("core", "ck-nats-engine", bytes, None);
        }
        if modules.contains(&"ck-aft") {
            document["components"]["aft"]["version"] = json!("1.0.0");
        }
        let core = &mut document["components"]["core"]["assets"][host_target()];
        for program in ["ck", "ck-subc-mcp"] {
            core[program]["reports"] = json!(CORE);
        }
        core["ck-subc"]["executable_sha256"] = json!(program);
        (document, assets)
    });
    Release {
        index,
        archive,
        service: tree,
    }
}
