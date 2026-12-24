//! What a standard installation holds for each CortexKit module: its entry in
//! `subc.jsonc`, its programs, and the settings that `ck setup` writes for it.
//!
//! `ck setup` writes from this table, and the service compares with it. A
//! computer that matches it holds nothing a person would have to look at, so
//! Settings protection can go on there without a question.
//!
//! A value that differs per computer is recognised by a rule: a program lies in
//! CortexKit's own folder, the message bus listens on one of Setup's ports. The
//! table never accepts a value only because it has the right form if another
//! program could have chosen it, for example the path of a key file.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

/// The kinds of computer that differ in what Setup installs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum System {
    Macos,
    Linux,
    Windows,
}

impl System {
    pub const ALL: [Self; 3] = [Self::Macos, Self::Linux, Self::Windows];

    pub const fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Linux
        }
    }

    /// The name that a settings schema uses for this system in
    /// `x-ck-platforms`, the word that limits a setting to some systems.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
        }
    }

    pub fn program(self, name: &str) -> String {
        match self {
            Self::Windows => format!("{name}.exe"),
            Self::Macos | Self::Linux => name.to_owned(),
        }
    }
}

/// Where CortexKit is installed on a computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installation {
    pub system: System,
    /// CortexKit's own folder. The programs are in its `bin`.
    pub data_dir: PathBuf,
    /// The files that tell a local program how to reach the service. The first
    /// one is what this program would use itself. The others are where a
    /// program finds the same service when its environment differs, such as a
    /// terminal without a login session.
    pub connections: Vec<PathBuf>,
}

impl Installation {
    /// The installation of the user who runs this program.
    pub fn of_this_user() -> Option<Self> {
        // The kept release lists lie in the same folder as the programs, so
        // both are found the same way.
        let lists = crate::program_origin::unstamped::release_index_root()?;
        let mut connections = vec![crate::bootstrap::connection_file_path()];
        if let Ok(run) = crate::daemon_config::daemon_run_dir() {
            let other = run.join(subc_transport::CONNECTION_FILE_NAME);
            if !connections.contains(&other) {
                connections.push(other);
            }
        }
        Some(Self {
            system: System::current(),
            data_dir: lists.parent()?.to_owned(),
            connections,
        })
    }

    fn place(&self) -> Place<'_> {
        Place {
            system: self.system,
            programs: self.data_dir.join("bin"),
            data_dir: &self.data_dir,
        }
    }
}

struct Place<'a> {
    system: System,
    programs: PathBuf,
    data_dir: &'a Path,
}

impl Place<'_> {
    fn program(&self, name: &str) -> PathBuf {
        self.programs.join(self.system.program(name))
    }
}

/// One module that `ck setup` installs.
#[derive(Debug, PartialEq, Eq)]
pub struct StandardModule {
    /// The module's id in `subc.jsonc`.
    pub id: &'static str,
    /// The program the service starts.
    pub program: &'static str,
    /// The part of the signed release list that names the module's programs.
    pub component: &'static str,
    /// Programs that the module starts itself. Not every computer has all of
    /// them.
    companions: Companions,
    /// Modules with which this one comes: `ck upgrade` adds it on a computer
    /// that has all of them already.
    pub comes_with: &'static [&'static str],
    entry: Entry,
}

#[derive(Debug, PartialEq, Eq)]
enum Companions {
    Everywhere(&'static [&'static str]),
    BySystem {
        macos: &'static [&'static str],
        linux: &'static [&'static str],
        windows: &'static [&'static str],
    },
}

/// The shape of an entry, apart from the program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    /// Only the declarations that every module has.
    Plain,
    Gateway,
    DeviceNetwork,
    Harnesses,
    Coordination,
    Backup,
    Bus,
    BusServer,
    BusHub,
}

const fn plain(id: &'static str, program: &'static str) -> StandardModule {
    StandardModule {
        id,
        program,
        component: id,
        companions: Companions::Everywhere(&[]),
        comes_with: &[],
        entry: Entry::Plain,
    }
}

const fn with(
    id: &'static str,
    program: &'static str,
    companions: &'static [&'static str],
) -> StandardModule {
    StandardModule {
        companions: Companions::Everywhere(companions),
        ..plain(id, program)
    }
}

const fn of_core(id: &'static str, program: &'static str, entry: Entry) -> StandardModule {
    StandardModule {
        component: "core",
        entry,
        ..plain(id, program)
    }
}

pub const VAULT: &str = "claustrum";
pub const BUS: &str = "ckbus";
pub const BUS_SERVER: &str = "nats-server";
pub const BUS_HUB: &str = "nats-hub";
const LOCAL_SERVERS: &str = "mcp-stdio-adapter";

/// A module's name in a sentence for a person.
pub(crate) fn plain_name(id: &str) -> &str {
    match crate::cortexkit_modules::display_name(id) {
        Some(name) => name,
        // `ck module list` shows this part by its id, so the common list of
        // names doesn't have it.
        None if id == LOCAL_SERVERS => "Local MCP Servers",
        None => id,
    }
}

pub const MODULES: &[StandardModule] = &[
    of_core("subc-mcp", "ck-subc-mcp", Entry::Gateway),
    of_core(BUS, "ck-bus", Entry::Bus),
    StandardModule {
        companions: Companions::Everywhere(&["ck-nats-engine"]),
        ..of_core(BUS_SERVER, "ck-nats-server", Entry::BusServer)
    },
    StandardModule {
        companions: Companions::Everywhere(&["ck-nats-engine"]),
        comes_with: &[BUS, BUS_SERVER],
        ..of_core(BUS_HUB, "ck-nats-server", Entry::BusHub)
    },
    StandardModule {
        companions: Companions::BySystem {
            macos: &["ck-sandbox-launch"],
            linux: &["ck-sandbox-launch"],
            // Windows can't limit what a server reaches, so it has no launcher.
            windows: &[],
        },
        comes_with: &["plexus"],
        ..of_core(LOCAL_SERVERS, "ck-mcp-stdio-adapter", Entry::Plain)
    },
    plain("aft", "ck-aft"),
    StandardModule {
        component: "mc",
        ..plain("magic-context", "ck-mc")
    },
    plain("insula", "ck-insula"),
    with(VAULT, "ck-claustrum", &["ck-auth"]),
    StandardModule {
        companions: Companions::BySystem {
            macos: &["ck-synapse-worker-ane-direct", "ck-synapse-worker-llama"],
            linux: &[
                "ck-synapse-worker-llama",
                "ck-synapse-worker-cuda",
                "ck-synapse-worker-vulkan",
            ],
            windows: &[
                "ck-synapse-worker-llama",
                "ck-synapse-worker-cuda",
                "ck-synapse-worker-vulkan",
            ],
        },
        ..plain("synapse", "ck-synapse")
    },
    with("fusiform", "ck-fusiform", &["ck-models"]),
    plain("cingulate", "ck-cingulate"),
    plain("entorhinal", "ck-entorhinal"),
    plain("astrocyte", "ck-astrocyte"),
    plain("striatum", "ck-striatum"),
    with("broca", "ck-broca", &["broca-session"]),
    StandardModule {
        companions: Companions::BySystem {
            macos: &[
                "ck-cerebellum-native-host",
                "ck-cerebellum-pim",
                "ck-cerebellum-fda",
            ],
            linux: &["ck-cerebellum-native-host"],
            windows: &["ck-cerebellum-native-host"],
        },
        ..plain(CEREBELLUM, "ck-cerebellum")
    },
    with("plexus", "ck-plexus", &["ck-plexus-admin"]),
    with("basal", "ck-basal", &["ck-basal-worker"]),
    StandardModule {
        entry: Entry::DeviceNetwork,
        ..plain("callosum", "ck-callosum")
    },
    StandardModule {
        component: "thalamus",
        entry: Entry::Harnesses,
        ..plain("thalamus-harness", "ck-thalamus-harness")
    },
    StandardModule {
        entry: Entry::Coordination,
        ..plain("prefrontal", "ck-prefrontal")
    },
    plain(CHAT_VIEWS, "ck-occipital"),
    plain("colliculus", "ck-colliculus"),
    StandardModule {
        entry: Entry::Backup,
        ..plain("engram", "ck-engram")
    },
];

const CEREBELLUM: &str = "cerebellum";
const CHAT_VIEWS: &str = "occipital";

pub fn module(id: &str) -> Option<&'static StandardModule> {
    MODULES.iter().find(|module| module.id == id)
}

/// Declarations that only narrow what other programs may do: the service
/// accepts nobody else under this id, and hands the module a private channel.
/// `ck upgrade` adds them to an entry from before they existed.
pub const NARROWING_DECLARATIONS: [&str; 2] = ["registration_channel", "reserved"];

/// Capabilities that belong to a module as soon as it is installed, as members
/// of `reserved_capabilities`.
pub fn reserved_capabilities(module: &str) -> &'static [&'static str] {
    if module == CHAT_VIEWS {
        // The app and the display of tool calls talk to exactly this module.
        &["app-server/v1", "tool-display/v1"]
    } else {
        &[]
    }
}

/// What Setup writes at the top of `subc.jsonc`, with its place there.
pub fn service_settings() -> [(&'static str, Value); 2] {
    [
        ("version", json!(1)),
        // Without a storage section the service tells modules nothing about
        // their storage, and the vault refuses to start. The folder is left to
        // the service's own default, so that the file holds nobody's home.
        ("storage.backend", json!("sqlite")),
    ]
}

/// The settings file that Setup writes for a module on a new computer, byte
/// for byte.
pub fn settings_file(module: &str) -> Option<&'static str> {
    // The module finds and verifies Chrome itself and says so in its own
    // status when there is none, so Setup checks nothing first.
    (module == CEREBELLUM).then_some("{\"browser\":{\"mode\":\"automatic\"}}\n")
}

/// macOS's allocator keeps most of the memory that a large backup used, about
/// 900 MB. This variable makes it give the memory back, and only counts when it
/// is set before the program starts.
const GIVE_MEMORY_BACK: &str = "MallocSpaceEfficient";

pub const VAULT_KEY_PATH: &str = "CK_MASTER_KEY_PATH";
pub const BUS_URL: &str = "CKBUS_NATS_URL";
const BUS_OPERATOR: &str = "CKBUS_OPERATOR_JWT";
const BUS_SYSTEM_ACCOUNT: &str = "CKBUS_SYSTEM_ACCOUNT";

/// The port that the message bus listens on for the first account of a
/// computer. Every further account takes the next one by [`BUS_PORT_STEP`].
pub const BUS_PORT: u16 = 14222;
pub const BUS_PORT_STEP: u16 = 10;
pub const BUS_PORTS: u16 = 100;

impl StandardModule {
    /// The programs that the module starts itself on this system.
    pub fn companions(&self, system: System) -> &'static [&'static str] {
        match &self.companions {
            Companions::Everywhere(companions) => companions,
            Companions::BySystem {
                macos,
                linux,
                windows,
            } => match system {
                System::Macos => macos,
                System::Linux => linux,
                System::Windows => windows,
            },
        }
    }

    /// Whether every installation has this module. Setup doesn't offer to
    /// leave it out.
    pub fn always_installed(&self) -> bool {
        self.id == VAULT || self.component == "core" && self.id != LOCAL_SERVERS
    }

    pub fn program_path(&self, installation: &Installation) -> PathBuf {
        installation.place().program(self.program)
    }

    pub fn companion_paths(&self, installation: &Installation) -> Vec<PathBuf> {
        let place = installation.place();
        self.companions(installation.system)
            .iter()
            .map(|name| place.program(name))
            .collect()
    }

    /// The part of the entry that is the same on every computer, given the
    /// folder with CortexKit's programs. The message bus's parts need more: see
    /// [`bus_entry`] and [`bus_server_entry`].
    pub fn entry(&self, system: System, programs: &Path) -> Map<String, Value> {
        let program = programs.join(system.program(self.program));
        let mut entry = Map::new();
        entry.insert("program".into(), text(&program));
        if self.entry == Entry::Gateway {
            entry.insert("args".into(), json!(["module"]));
        }
        entry.insert("reserved".into(), json!(true));
        entry.insert("registration_channel".into(), json!(true));
        match self.entry {
            Entry::DeviceNetwork => {
                entry.insert("reserved_prefixes".into(), json!(["fed:"]));
                entry.insert(
                    "env".into(),
                    json!({"FED_PROFILE": text(&device_profile(programs))}),
                );
            }
            Entry::Harnesses => {
                entry.insert("carry_containment".into(), json!(true));
            }
            Entry::Coordination => {
                entry.insert(
                    "health".into(),
                    json!({"on_degraded": "report", "critical": true}),
                );
            }
            Entry::Backup if system == System::Macos => {
                entry.insert("env".into(), backup_environment());
            }
            _ => {}
        }
        entry
    }
}

pub fn backup_environment() -> Value {
    json!({GIVE_MEMORY_BACK: "1"})
}

/// Where Connected Devices keeps this computer's profile, given the folder with
/// CortexKit's programs.
pub fn device_profile(programs: &Path) -> PathBuf {
    programs.with_file_name("callosum").join("fed-profile.json")
}

fn text(path: &Path) -> Value {
    Value::String(path.to_string_lossy().into_owned())
}

/// The entry of the message bus itself. `environment` comes from the bus's own
/// installer.
pub fn bus_entry(program: &Path, environment: &Value) -> Value {
    json!({
        "program": text(program),
        "args": [],
        "env": environment,
        "registration_channel": true,
        "reserved": true,
        "enabled": true,
    })
}

/// The entry of the message bus server, or of the hub that other computers
/// connect to, without the server's [`bus_server_health`].
pub fn bus_server_entry(program: &Path, settings: &Path, connection: &Path) -> Value {
    json!({
        "program": text(program),
        "args": ["-c", text(settings), "--subc", text(connection)],
        "protocol": "subc",
        "registration_channel": true,
        "reserved": true,
        "enabled": true,
    })
}

pub fn bus_server_health() -> Value {
    json!({"cadence_ms": 30000, "deadline_ms": 5000})
}

/// Something in an entry that differs from the standard one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub code: &'static str,
    /// The member of the entry.
    pub member: String,
}

/// Why something isn't standard. [`Self::code`]s that a page can switch on;
/// more may follow.
pub mod codes {
    /// A person turned Settings protection off on this computer before.
    pub const TURNED_OFF_BEFORE: &str = "turned_off_before";
    /// Settings protection is on already.
    pub const ALREADY_ON: &str = "already_on";
    /// The service can't read what was approved before.
    pub const APPROVAL_UNKNOWN: &str = "approval_unknown";
    /// `ck setup` doesn't install this module.
    pub const UNKNOWN_MODULE: &str = "unknown_module";
    /// The module starts another program than CortexKit's own.
    pub const OTHER_PROGRAM: &str = "other_program";
    /// The program file isn't a release this computer can check.
    pub const NOT_A_RELEASE: &str = "not_a_release";
    pub const ARGUMENTS: &str = "arguments";
    pub const ENVIRONMENT: &str = "environment";
    /// The vault's key lies in a file that somebody chose.
    pub const VAULT_KEY_PATH: &str = "vault_key_path";
    /// Another member of the module's entry.
    pub const LAUNCH_SETTING: &str = "launch_setting";
    /// A declaration that keeps other programs out is missing.
    pub const DECLARATION_MISSING: &str = "declaration_missing";
    /// A member of `subc.jsonc` outside the modules.
    pub const SERVICE_SETTING: &str = "service_setting";
    pub const SETTING_CHANGED: &str = "setting_changed";
    /// The setting has a value that only the safety level Open has.
    pub const LOOSER_THAN_BALANCED: &str = "looser_than_balanced";
    pub const SETTINGS_FILE_REFUSED: &str = "settings_file_refused";
    /// A settings file of a module that never said which settings it has.
    pub const SETTINGS_NOT_DECLARED: &str = "settings_not_declared";
    /// The process that said which settings the module has isn't proven to run
    /// the module's program. That takes a moment after a start.
    pub const PROCESS_NOT_CHECKED: &str = "process_not_checked";
    pub const PROJECT_SETTINGS: &str = "project_settings";
    /// The service couldn't look whether a project has settings of its own.
    pub const PROJECTS_UNKNOWN: &str = "projects_unknown";
}

/// Compare the entry of a module with the standard one. Empty when it is the
/// standard one, or when an earlier public version of Setup wrote it and it
/// only lacks what was added since and protects nothing.
///
/// Since `subc-core-v0.24.99`, the first public version, Setup added:
/// - `reserved: true` to `aft`, `magic-context`, `insula`, `synapse`,
///   `fusiform`, `cingulate`, `entorhinal`, `astrocyte`, `striatum`, `broca` and
///   `cerebellum`. It keeps other programs out, so an entry without it is
///   reported as `declaration_missing`; `ck upgrade` adds it.
/// - the environment of `engram` on macOS, which only saves memory. An entry
///   without it is standard.
pub fn compare(id: &str, entry: &Value, installation: &Installation) -> Vec<Difference> {
    let Some(module) = module(id) else {
        return vec![difference(codes::UNKNOWN_MODULE, "")];
    };
    let Some(actual) = entry.as_object() else {
        return vec![difference(codes::LAUNCH_SETTING, "")];
    };
    let place = installation.place();
    let program = module.program_path(installation);
    let expected = match module.entry {
        Entry::Bus => bus_entry(&program, actual.get("env").unwrap_or(&Value::Null)),
        Entry::BusServer | Entry::BusHub => {
            let folder = match module.entry {
                Entry::BusServer => "nats",
                _ => BUS_HUB,
            };
            let settings = place.data_dir.join(folder).join("server.conf");
            let connection = actual
                .get("args")
                .and_then(|args| args.get(3)?.as_str())
                .map(Path::new)
                .filter(|named| installation.connections.iter().any(|path| path == named))
                .or(installation.connections.first().map(PathBuf::as_path))
                .unwrap_or(Path::new(""));
            let mut expected = bus_server_entry(&program, &settings, connection);
            if module.entry == Entry::BusServer {
                expected["health"] = bus_server_health();
            }
            expected
        }
        _ => Value::Object(module.entry(installation.system, &place.programs)),
    };
    let expected = expected.as_object().expect("entries are objects");
    let mut differences = Vec::new();
    for (member, value) in expected {
        let found = actual.get(member);
        if found == Some(value) || member == "program" && same_path(found, value) {
            continue;
        }
        let declares = NARROWING_DECLARATIONS.contains(&member.as_str());
        if found.is_none() && module.entry == Entry::Backup && member == "env" {
            continue;
        }
        differences.push(difference(
            match member.as_str() {
                "program" => codes::OTHER_PROGRAM,
                "args" => codes::ARGUMENTS,
                "env" => codes::ENVIRONMENT,
                _ if declares && found.is_none() => codes::DECLARATION_MISSING,
                _ => codes::LAUNCH_SETTING,
            },
            member,
        ));
    }
    if module.entry == Entry::Bus && !standard_bus_environment(actual.get("env"), &place) {
        differences.push(difference(codes::ENVIRONMENT, "env"));
    }
    for (member, value) in actual {
        if expected.contains_key(member) {
            continue;
        }
        let key_path_alone = value
            .as_object()
            .is_some_and(|env| env.len() == 1 && env.contains_key(VAULT_KEY_PATH));
        differences.push(difference(
            match member.as_str() {
                "env" if id == VAULT && key_path_alone => codes::VAULT_KEY_PATH,
                "env" => codes::ENVIRONMENT,
                "args" => codes::ARGUMENTS,
                "script" => codes::OTHER_PROGRAM,
                _ => codes::LAUNCH_SETTING,
            },
            member,
        ));
    }
    differences
}

fn difference(code: &'static str, member: &str) -> Difference {
    Difference {
        code,
        member: member.to_owned(),
    }
}

/// On Windows the same path can be written with either separator.
fn same_path(found: Option<&Value>, expected: &Value) -> bool {
    found
        .and_then(Value::as_str)
        .zip(expected.as_str())
        .is_some_and(|(found, expected)| Path::new(found) == Path::new(expected))
}

/// The message bus reaches only its own server on this computer, on one of the
/// ports that Setup gives out, and knows it by the files that Setup made.
fn standard_bus_environment(environment: Option<&Value>, place: &Place<'_>) -> bool {
    let Some(environment) = environment.and_then(Value::as_object) else {
        return false;
    };
    let member = |name: &str| environment.get(name).and_then(Value::as_str);
    let port = member(BUS_URL)
        .and_then(|url| url.strip_prefix("nats://127.0.0.1:"))
        .and_then(|port| {
            let number = port.parse::<u16>().ok()?;
            (number.to_string() == port).then_some(number)
        });
    environment.len() == 3
        && port
            .is_some_and(|port| (0..BUS_PORTS).any(|step| BUS_PORT + step * BUS_PORT_STEP == port))
        && member(BUS_OPERATOR)
            .is_some_and(|path| Path::new(path) == place.data_dir.join("nats").join("operator.jwt"))
        && member(BUS_SYSTEM_ACCOUNT).is_some_and(|account| {
            // The public half of an account key: `A` and 55 characters of base32.
            account.len() == 56
                && account.starts_with('A')
                && account
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || (b'2'..=b'7').contains(&byte))
        })
}

/// Compare everything in `subc.jsonc` outside the modules. The pointers of what
/// differs, with the reason.
pub fn compare_service_settings(document: &Value) -> Vec<Difference> {
    let mut expected = json!({});
    for (place, value) in service_settings() {
        match place.split_once('.') {
            Some((group, member)) => expected[group] = json!({member: value}),
            None => expected[place] = value,
        }
    }
    let modules = document["modules"].as_object();
    let mut reserved = Map::new();
    for module in modules.into_iter().flat_map(Map::keys) {
        for capability in reserved_capabilities(module) {
            reserved.insert((*capability).to_owned(), json!(module));
        }
    }
    if !reserved.is_empty() {
        expected["reserved_capabilities"] = Value::Object(reserved);
    }
    let empty = Map::new();
    let actual = document.as_object().unwrap_or(&empty);
    let expected = expected.as_object().expect("an object");
    let members: std::collections::BTreeSet<_> = actual.keys().chain(expected.keys()).collect();
    members
        .into_iter()
        .filter(|member| *member != "modules" && actual.get(*member) != expected.get(*member))
        .map(|member| {
            let missing = member == "reserved_capabilities"
                && expected.get(member).is_some_and(|expected| {
                    // Nothing but missing lines.
                    let actual = actual.get(member).and_then(Value::as_object);
                    actual.is_none_or(|actual| {
                        actual
                            .iter()
                            .all(|(name, owner)| expected.get(name) == Some(owner))
                    })
                });
            difference(
                if missing {
                    codes::DECLARATION_MISSING
                } else {
                    codes::SERVICE_SETTING
                },
                member,
            )
        })
        .collect()
}

#[cfg(test)]
#[path = "standard_tests.rs"]
pub(crate) mod tests;
