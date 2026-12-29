//! Set up message-bus trust and activate the managed daemon entries.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subc_daemon::config_gate::standard;

use super::{
    apply::vault::{Auth, Credential},
    bus_monitoring::{CKBUS_MODULE, NATS_SERVER_MODULE},
    components::OWNED_BINARY_KINDS,
    config,
    inventory::Inventory,
    runtime::CommandRunner,
};

mod activation;
mod ceremony;
mod keys;
pub(super) mod ports;
mod seeds;
#[cfg(all(test, feature = "test-support"))]
mod tests_activation;
#[cfg(all(test, feature = "test-support"))]
mod tests_preflight;

#[cfg(feature = "test-support")]
pub use ceremony::testing as ceremony_testing;
pub use ceremony::{ceremony_inputs_match, CeremonyKeys};
#[cfg(feature = "test-support")]
pub use seeds::seed_detector_test_vectors;

pub(super) const BUS_TRUST: &str = "bus-trust";
pub(super) const HAND_MADE: &str = "message bus installed outside setup; left as is";
const LEGACY_OPERATOR_ROOT: &str = "signing:ck-bus-operator-root:1";
const MALFORMED_ROW: &str = "setup's message-bus record is malformed; nothing was changed";
const UNEXPECTED_PLAN: &str = "ck-bus install-plan returned an unexpected plan; nothing was signed";
const TRUST_FILES: [&str; 3] = ["server.conf", "operator.jwt", "system_account"];
const PORT_STEP: u16 = standard::BUS_PORT_STEP;
/// How many pairs setup can choose from. The last one is 15212 and 19212. The pairs stay
/// below every system's range of ephemeral ports, and clear of the hub's ports (from 7422
/// and 17422, see ck-bus).
const PORT_PAIRS: u16 = standard::BUS_PORTS;
const MAX_PORT_CHOICES: usize = 3;
const SERVER_CONF_HEADER: &str =
    "# Written by `ck-bus install-apply`; re-run it rather than editing this file.";
const BUS_FAILURE: &str = "The message bus";

/// The loopback ports of the Message Bus Server. All accounts on a computer share
/// them, so another account's CortexKit may have the usual ones.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
struct Ports {
    client: u16,
    monitor: u16,
}

impl Ports {
    const USUAL: Self = Self {
        client: standard::BUS_PORT,
        monitor: 18222,
    };

    fn step(self, step: u16) -> Self {
        Self {
            client: self.client + step * PORT_STEP,
            monitor: self.monitor + step * PORT_STEP,
        }
    }

    /// The first pair where both ports are free, from the account's own place in the list
    /// on. The first account's place is the usual pair. Another account may be signed out
    /// now, with its ports free, so looking for free ports alone would not keep two
    /// accounts apart.
    fn choose(control: &mut dyn BusControl) -> Result<Self, String> {
        Self::choose_other(control, &[])
    }

    fn choose_other(control: &mut dyn BusControl, tried: &[Self]) -> Result<Self, String> {
        let own = subc_os::account_slot(control.account(), PORT_PAIRS);
        (own..PORT_PAIRS)
            .chain(0..own)
            .map(|step| Self::USUAL.step(step))
            .filter(|pair| !tried.contains(pair))
            .find(|ports| control.port_is_free(ports.client) && control.port_is_free(ports.monitor))
            .ok_or_else(|| {
                let last = Self::USUAL.step(PORT_PAIRS - 1);
                format!(
                    "The message bus found no free pair from ports {} and {} up to {} and {}. Free a pair, then run `ck setup` again.",
                    Self::USUAL.client, Self::USUAL.monitor, last.client, last.monitor
                )
            })
    }

    fn url(self) -> String {
        format!("nats://127.0.0.1:{}", self.client)
    }

    fn is_standard(self) -> bool {
        (0..PORT_PAIRS).any(|step| Self::USUAL.step(step) == self)
    }

    fn listener_lines(self) -> [String; 2] {
        [
            format!("listen: \"127.0.0.1:{}\"", self.client),
            format!("http: \"127.0.0.1:{}\"", self.monitor),
        ]
    }

    fn generated_conf(self, text: &str) -> bool {
        if text.lines().next() != Some(SERVER_CONF_HEADER) {
            return false;
        }
        let listeners = text.lines().filter(|line| {
            matches!(
                line.trim_start()
                    .split_once(':')
                    .map(|(key, _)| key.trim_end()),
                Some("listen" | "http")
            )
        });
        listeners.eq(self.listener_lines().iter().map(String::as_str))
    }

    fn connection_settings(paths: &BusPaths<'_>) -> Result<(Option<String>, bool), String> {
        Ok(config::read_registration_config(paths.config_path)?.map_or(
            (None, false),
            |(_, settings)| {
                let modules = &settings["modules"];
                let url = modules[CKBUS_MODULE]["env"]["CKBUS_NATS_URL"]
                    .as_str()
                    .map(str::to_owned);
                // The supervised wrapper uses its own health report. An HTTP
                // probe can separately name a port that Setup must not move.
                let http_probe = !modules[NATS_SERVER_MODULE]["health"]["http"].is_null();
                (url, http_probe)
            },
        ))
    }

    /// The pair an earlier setup installed: the one in `server.conf`, or, if that file is
    /// gone, the one that the settings give the bus module.
    fn recorded(paths: &BusPaths<'_>) -> Result<Option<Self>, String> {
        let path = paths.nats_dir.join("server.conf");
        let conf = match fs::read_to_string(&path) {
            Ok(conf) => conf,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(format!("could not read {}: {error}", path.display())),
        };
        let port = |name| ports::loopback_port(&conf, name);
        if let Some(client) = port("listen:") {
            let monitor = port("http:").unwrap_or(Self::USUAL.monitor);
            return Ok(Some(Self { client, monitor }));
        }
        let settings = config::read_registration_config(paths.config_path)?;
        Ok(settings.and_then(|(_, settings)| {
            let url = settings["modules"][CKBUS_MODULE]["env"]["CKBUS_NATS_URL"].as_str()?;
            let client = url.strip_prefix("nats://127.0.0.1:")?.parse::<u16>().ok()?;
            (0..PORT_PAIRS)
                .map(|step| Self::USUAL.step(step))
                .find(|ports| ports.client == client)
        }))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct BusStatus {
    pub enabled: bool,
    pub live: bool,
    pub healthy: bool,
    pub waiting_for_previous: bool,
}

#[derive(Debug, Default)]
pub(super) struct BusRescan {
    pub added: Vec<String>,
    pub enabled_changes: Vec<String>,
}

pub(super) trait BusControl {
    /// The number of the account that the bus is for, see `subc_os::account_number`.
    fn account(&self) -> u32;
    /// Whether this loopback port can be bound.
    fn port_is_free(&mut self, port: u16) -> bool;
    /// Evidence of a listener, with its process when the OS can see it.
    fn listener(&mut self, _port: u16) -> Option<ports::Listener> {
        None
    }
    fn can_retry_ports(&self) -> bool {
        false
    }
    /// `None` is a not-supervised answer, not a failed status call.
    fn status(&mut self, module: &str) -> Result<Option<BusStatus>, String>;
    /// The whole answer of `ck module status`, if there is one.
    fn full_status(&mut self, _module: &str) -> Option<Value> {
        None
    }
    /// Whether the wait for `module` can end although it isn't healthy, because
    /// it wasn't before either.
    fn stays_down(&mut self, _module: &str) -> bool {
        false
    }
    /// PID of the live process, or `None` when there is no live process.
    fn provenance(&mut self, module: &str) -> Result<Option<u32>, String>;
    fn rescan(&mut self) -> Result<BusRescan, String>;
    fn restart(&mut self, module: &str, drain: Duration) -> Result<(), String>;
    fn now(&mut self) -> Instant;
    fn sleep(&mut self, duration: Duration);
}

#[derive(Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Pending,
    Applied,
}

#[derive(Debug, Eq, PartialEq, Deserialize, Serialize)]
pub(super) struct BusTrust {
    state: State,
    root_pub: String,
    signer_pub: String,
    sysaccount_pub: String,
    pub activation_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chosen_ports: Option<Ports>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staged_ports: Option<Ports>,
}

impl BusTrust {
    fn pending() -> Self {
        Self {
            state: State::Pending,
            root_pub: String::new(),
            signer_pub: String::new(),
            sysaccount_pub: String::new(),
            activation_pending: false,
            chosen_ports: None,
            staged_ports: None,
        }
    }

    fn read(inventory: &Inventory, nats_dir: &Path) -> Result<Option<Self>, String> {
        let row = inventory.entry_for_path(BUS_TRUST, nats_dir);
        if let Some(other) = inventory
            .paths_for_kind(BUS_TRUST)
            .into_iter()
            .find(|path| {
                row.and_then(|row| row["path"].as_str()).map(Path::new) != Some(path.as_path())
            })
        {
            return Err(format!(
                "setup's message-bus record names {}, not {}; nothing was changed",
                other.display(),
                nats_dir.display()
            ));
        }
        row.map(|row| {
            let trust: Self = serde_json::from_value(row.clone()).map_err(|_| MALFORMED_ROW)?;
            let halves = [&trust.root_pub, &trust.signer_pub, &trust.sysaccount_pub];
            let valid = match trust.state {
                State::Pending => halves.iter().all(|half| half.is_empty()),
                State::Applied => halves.iter().all(|half| valid_half(half)),
            };
            let ports_valid = trust.staged_ports.is_none_or(|staged| {
                staged.is_standard() && trust.chosen_ports.is_some_and(|chosen| chosen != staged)
            });
            (valid && ports_valid)
                .then_some(trust)
                .ok_or_else(|| MALFORMED_ROW.into())
        })
        .transpose()
    }

    fn fields(&self) -> Result<serde_json::Map<String, Value>, String> {
        let fields = serde_json::to_value(self).map_err(|error| error.to_string())?;
        let Value::Object(fields) = fields else {
            unreachable!("BusTrust serializes to an object");
        };
        Ok(fields)
    }

    pub(super) fn persist(&self, inventory: &mut Inventory, nats_dir: &Path) -> Result<(), String> {
        inventory.persist_retained(BUS_TRUST, nats_dir, self.fields()?)
    }
}

/// Let the installation that `new` records take over the bus entries that the
/// one of `old` wrote into the settings, which stay when it makes room. Keys and
/// trust files of its own come with the next setup.
pub(super) fn keep_entries(old: &Inventory, new: &mut Inventory, nats_dir: &Path) {
    if old.paths_for_kind(BUS_TRUST).is_empty() {
        return;
    }
    let fields = serde_json::to_value(BusTrust::pending()).expect("a record is plain JSON");
    let Value::Object(fields) = fields else {
        unreachable!("BusTrust serializes to an object");
    };
    new.record(BUS_TRUST, nats_dir, fields);
}

fn valid_half(half: &str) -> bool {
    half.len() == 64
        && half
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What `configure` found: either a hand-made bus it left alone (carrying
/// the message setup and upgrade report) or a bus step it ran.
#[derive(Debug)]
pub(super) enum BusOutcome {
    HandMade(String),
    Configured(bool),
}

enum PreflightOutcome {
    HandMade(String),
    Ready(Preflight),
}

#[derive(Debug)]
enum PrepareOutcome {
    HandMade(String),
    Prepared(BusPrepared),
}

pub(super) struct BusPaths<'a> {
    pub nats_dir: &'a Path,
    pub config_path: &'a Path,
    pub ck_bus: &'a Path,
    pub ck_auth: &'a Path,
}

#[derive(Debug)]
pub(super) struct BusPrepared {
    pub changed: bool,
    pub prior: bool,
    pub trust_changed: bool,
    pub env: BTreeMap<String, String>,
    pub record: BusTrust,
    ports: Ports,
    movable_ports: bool,
}

pub(super) fn failure_sentence(detail: &str) -> &str {
    if detail.starts_with(BUS_FAILURE) {
        detail
    } else {
        "The message bus could not be set up. See the Setup log, then run `ck setup` again."
    }
}

/// `HandMade` leaves a hand-made bus alone: setup and upgrade report the
/// message and count no change. Setup counts `Configured(true)` toward `Done.`
/// and lets `Configured(false)` keep an otherwise unchanged run at
/// `Nothing changed.`. Upgrade counts `Configured(true)` in its changed report;
/// `Configured(false)` adds no change.
pub(super) fn configure(
    paths: &BusPaths<'_>,
    ck_nats_server: &Path,
    connection: &Path,
    inventory: &mut Inventory,
    runner: &mut dyn CommandRunner,
    control: &mut dyn BusControl,
    wait_for_lease: fn(Duration),
) -> Result<BusOutcome, String> {
    let prepared = match prepare(paths, inventory, runner, control, wait_for_lease)? {
        PrepareOutcome::Prepared(prepared) => prepared,
        PrepareOutcome::HandMade(message) => return Ok(BusOutcome::HandMade(message)),
    };
    activation::activate(
        paths,
        ck_nats_server,
        connection,
        inventory,
        control,
        prepared,
        activation::Start::Direct,
    )
    .map(BusOutcome::Configured)
}

/// The message bus with its keys and trust files in place, before its entries
/// are written. With settings protection on, the entries are approved together
/// with those of the modules that the same run adds.
pub(super) enum Staged {
    HandMade(String),
    Prepared {
        prepared: BusPrepared,
        written: [bool; 2],
    },
}

pub(super) fn prepare_staged(
    paths: &BusPaths<'_>,
    inventory: &mut Inventory,
    runner: &mut dyn CommandRunner,
    control: &mut dyn BusControl,
    wait_for_lease: fn(Duration),
) -> Result<Staged, String> {
    Ok(
        match prepare(paths, inventory, runner, control, wait_for_lease)? {
            PrepareOutcome::HandMade(message) => Staged::HandMade(message),
            PrepareOutcome::Prepared(prepared) => Staged::Prepared {
                prepared,
                written: [false; 2],
            },
        },
    )
}

impl Staged {
    pub(super) fn write_entries(
        &mut self,
        paths: &BusPaths<'_>,
        ck_nats_server: &Path,
        connection: &Path,
        inventory: &mut Inventory,
        control: &mut dyn BusControl,
    ) -> Result<(), String> {
        if let Self::Prepared { prepared, written } = self {
            *written = activation::stage_entries(
                paths,
                ck_nats_server,
                connection,
                inventory,
                control,
                prepared,
            )?;
        }
        Ok(())
    }

    pub(super) fn activate(
        self,
        paths: &BusPaths<'_>,
        ck_nats_server: &Path,
        connection: &Path,
        inventory: &mut Inventory,
        control: &mut dyn BusControl,
    ) -> Result<BusOutcome, String> {
        match self {
            Self::HandMade(message) => Ok(BusOutcome::HandMade(message)),
            Self::Prepared { prepared, written } => activation::activate(
                paths,
                ck_nats_server,
                connection,
                inventory,
                control,
                prepared,
                activation::Start::Approved(written),
            )
            .map(BusOutcome::Configured),
        }
    }
}

fn owned_binary(inventory: &Inventory, path: &Path) -> bool {
    OWNED_BINARY_KINDS
        .iter()
        .any(|kind| inventory.owns_path(kind, path))
}

fn path_exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

fn hand_made_message(
    paths: &BusPaths<'_>,
    listed: &[Credential],
) -> Result<Option<String>, String> {
    let mut causes = Vec::new();
    if listed.iter().any(|key| key.id == LEGACY_OPERATOR_ROOT) {
        causes.push(format!(
            "the vault holds \"{LEGACY_OPERATOR_ROOT}\" from an earlier install."
        ));
    }
    let mut present = Vec::new();
    for file in TRUST_FILES {
        if path_exists(&paths.nats_dir.join(file))? {
            present.push(file);
        }
    }
    if !present.is_empty() {
        let names = present
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>();
        let list = match names.as_slice() {
            [single] => single.clone(),
            [first, second] => format!("{first} and {second}"),
            _ => {
                let (last, rest) = names.split_last().expect("a non-empty list has a last");
                format!("{} and {last}", rest.join(", "))
            }
        };
        causes.push(format!(
            "the NATS directory has {list} that setup didn't write."
        ));
    }
    if let Some((_, config)) = config::read_registration_config(paths.config_path)? {
        let modules = &config["modules"];
        let has_ckbus = modules.get(CKBUS_MODULE).is_some();
        let has_nats = modules.get(NATS_SERVER_MODULE).is_some();
        if has_ckbus && has_nats {
            causes.push(
                "subc.jsonc has \"ckbus\" and \"nats-server\" entries that setup didn't write. If they only reserve the names, remove them and run ck setup again; setup then installs the bus and writes its own reserved entries."
                    .to_string(),
            );
        } else if has_ckbus {
            causes.push(
                "subc.jsonc has a \"ckbus\" entry that setup didn't write. If it only reserves the name, remove it and run ck setup again; setup then installs the bus and writes its own reserved entry."
                    .to_string(),
            );
        } else if has_nats {
            causes.push(
                "subc.jsonc has a \"nats-server\" entry that setup didn't write. If it only reserves the name, remove it and run ck setup again; setup then installs the bus and writes its own reserved entry."
                    .to_string(),
            );
        }
    }
    if causes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(format!("{HAND_MADE}. {}", causes.join(" "))))
    }
}

/// A join needs both entries even when the bus's private files are still there.
pub fn has_config_entries(config_path: &Path) -> Result<bool, String> {
    Ok(
        config::read_registration_config(config_path)?.is_some_and(|(_, config)| {
            [CKBUS_MODULE, NATS_SERVER_MODULE]
                .into_iter()
                .all(|id| config["modules"][id].is_object())
        }),
    )
}

pub(super) fn may_write_config(
    inventory: &Inventory,
    nats_dir: &Path,
    config_path: &Path,
) -> Result<bool, String> {
    Ok(BusTrust::read(inventory, nats_dir)?.is_some() || !hand_made_files(nats_dir, config_path)?)
}

fn hand_made_files(nats_dir: &Path, config_path: &Path) -> Result<bool, String> {
    for file in TRUST_FILES {
        if path_exists(&nats_dir.join(file))? {
            return Ok(true);
        }
    }
    Ok(
        config::read_registration_config(config_path)?.is_some_and(|(_, config)| {
            let modules = &config["modules"];
            modules.get(CKBUS_MODULE).is_some() || modules.get(NATS_SERVER_MODULE).is_some()
        }),
    )
}

struct Preflight {
    ports: Ports,
    record: Option<BusTrust>,
    listed: Vec<Credential>,
    movable_ports: bool,
}

fn preflight(
    paths: &BusPaths<'_>,
    inventory: &Inventory,
    auth: &mut Auth<'_>,
    control: &mut dyn BusControl,
) -> Result<PreflightOutcome, String> {
    let record = BusTrust::read(inventory, paths.nats_dir)?;
    if !owned_binary(inventory, paths.ck_auth) {
        return Err(format!(
            "{} is a ck-auth that setup did not install; it was not run, and nothing was changed",
            paths.ck_auth.display()
        ));
    }
    let listed = auth.read_list().map_err(|error| {
        format!(
            "ck auth list failed: {}; nothing was changed",
            error.reason()
        )
    })?;
    if record.is_none() {
        if let Some(message) = hand_made_message(paths, &listed)? {
            return Ok(PreflightOutcome::HandMade(message));
        }
    }

    let ck_bus = paths.ck_bus;
    let present = path_exists(ck_bus)?;
    if present && !owned_binary(inventory, ck_bus) {
        return Err(format!(
            "{} is a ck-bus that setup did not install; it was not run, and nothing was changed",
            ck_bus.display()
        ));
    }
    if !present || !ck_bus.is_file() {
        return Err(format!("{} is missing; rerun ck setup", ck_bus.display()));
    }
    keys::check_active(&listed)?;
    // An installed bus keeps its ports: its own server may be the one that has them.
    let recorded = match &record {
        Some(_) => Ports::recorded(paths)?,
        None => None,
    };
    let (ports, movable_ports) = match recorded {
        Some(ports) => {
            let (url, http_probe) = Ports::connection_settings(paths)?;
            let text = fs::read_to_string(paths.nats_dir.join("server.conf"));
            let generated = text.as_ref().is_ok_and(|text| ports.generated_conf(text));
            let chosen = record.as_ref().and_then(|record| record.chosen_ports);
            let staged = record.as_ref().and_then(|record| record.staged_ports);
            let url_matches = url.as_deref() == Some(staged.unwrap_or(ports).url().as_str());
            if chosen.is_some_and(|chosen| chosen != ports || (text.is_ok() && !generated))
                || (url.is_some() && !url_matches)
            {
                if let Some(conflict) = ports::conflict(control, paths, ports) {
                    return Err(conflict.sentence(ports::KEEP_SETTINGS));
                }
                return Ok(PreflightOutcome::HandMade(ports::KEEP_SETTINGS.into()));
            }
            let managed = ports.is_standard()
                && generated
                && !http_probe
                && (chosen == Some(ports) || url_matches);
            if !managed {
                if let Some(conflict) = ports::conflict(control, paths, ports) {
                    if matches!(conflict.holder, ports::Holder::Other | ports::Holder::Hub) {
                        return Err(conflict.sentence(ports::KEEP_SETTINGS));
                    }
                }
            }
            (ports, managed)
        }
        None => (Ports::choose(control)?, true),
    };
    Ok(PreflightOutcome::Ready(Preflight {
        ports,
        record,
        listed,
        movable_ports,
    }))
}

/// Prepare and persist trust before changing the daemon configuration.
fn prepare(
    paths: &BusPaths<'_>,
    inventory: &mut Inventory,
    runner: &mut dyn CommandRunner,
    control: &mut dyn BusControl,
    wait_for_lease: fn(Duration),
) -> Result<PrepareOutcome, String> {
    if inventory.transaction_is_open() {
        return Err("cannot prepare the message bus during an open install transaction".into());
    }
    let mut auth = Auth {
        program: paths.ck_auth,
        runner,
        wait: wait_for_lease,
    };
    let (ports, previous, listed, movable_ports) =
        match preflight(paths, inventory, &mut auth, control)? {
            PreflightOutcome::Ready(Preflight {
                ports,
                record,
                listed,
                movable_ports,
            }) => (ports, record, listed, movable_ports),
            PreflightOutcome::HandMade(message) => {
                return Ok(PrepareOutcome::HandMade(message));
            }
        };
    let nats_dir = paths.nats_dir;
    let absolute = std::path::absolute(nats_dir)
        .map_err(|error| format!("could not resolve {}: {error}", nats_dir.display()))?;
    if previous.is_none() {
        BusTrust::pending().persist(inventory, nats_dir)?;
    }
    let known_account = system_account(&absolute)?;
    let keys = keys::ensure(&mut auth, &listed)?;
    let mut bus = BusTool {
        runner,
        program: paths.ck_bus,
        nats_dir: &absolute,
        ports,
    };
    let prior = previous
        .as_ref()
        .is_some_and(|record| record.activation_pending);
    let staged_ports = previous.as_ref().and_then(|record| record.staged_ports);

    if let Some(mut record) = previous.filter(|record| {
        record.state == State::Applied
            && record.signer_pub == keys.signer_pub
            && record.sysaccount_pub == keys.sysaccount_pub
    }) {
        let before = trust_snapshot(nats_dir)?;
        match bus.plan(&record.root_pub, &keys)? {
            Plan::NoCeremony => {
                // The tool may re-render files before activation can run.
                record.activation_pending = true;
                if movable_ports {
                    record.chosen_ports = Some(ports);
                }
                record.persist(inventory, nats_dir)?;
                let env = bus.apply(&record.root_pub, &[])?;
                let after = trust_snapshot(nats_dir)?;
                return Ok(PrepareOutcome::Prepared(BusPrepared {
                    changed: keys.changed || before[..2] != after[..2],
                    prior,
                    trust_changed: before != after,
                    env,
                    record,
                    ports,
                    movable_ports,
                }));
            }
            Plan::Ceremony(payloads) => {
                check_payloads(&payloads)?;
            }
        }
    }

    BusTrust::pending().persist(inventory, nats_dir)?;
    let root = generate_root();
    let root_pub = hex(&root.verifying_key().to_bytes());
    let Plan::Ceremony(payloads) = bus.plan(&root_pub, &keys)? else {
        return Err(UNEXPECTED_PLAN.into());
    };
    let inputs = read_payloads(&absolute, &payloads)?;
    check_authorized_keys(&absolute, known_account, &root_pub, &keys, &inputs)?;
    let signed = inputs.map(|(kind, path, bytes)| (kind, path, sign_ceremony_input(&root, &bytes)));
    drop(root);
    let env = bus.apply(&root_pub, &signed)?;
    seeds::scan_written_trust(&absolute)?;
    let record = BusTrust {
        state: State::Applied,
        root_pub,
        signer_pub: keys.signer_pub,
        sysaccount_pub: keys.sysaccount_pub,
        activation_pending: true,
        chosen_ports: movable_ports.then_some(ports),
        staged_ports,
    };
    record.persist(inventory, nats_dir)?;
    Ok(PrepareOutcome::Prepared(BusPrepared {
        changed: true,
        prior,
        trust_changed: true,
        env,
        record,
        ports,
        movable_ports,
    }))
}

fn trust_snapshot(nats_dir: &Path) -> Result<Vec<Option<Vec<u8>>>, String> {
    TRUST_FILES
        .iter()
        .map(|name| {
            let path = nats_dir.join(name);
            match fs::read(&path) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(format!("could not read {}: {error}", path.display())),
            }
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PayloadKind {
    Operator,
    SystemAccount,
}

impl PayloadKind {
    fn from_value(value: &Value) -> Option<Self> {
        match value["payload"].as_str()? {
            "operator" => Some(Self::Operator),
            "system_account" => Some(Self::SystemAccount),
            _ => None,
        }
    }

    fn file(self, nats_dir: &Path) -> PathBuf {
        nats_dir.join("ceremony").join(match self {
            Self::Operator => "operator.input",
            Self::SystemAccount => "system_account.input",
        })
    }

    fn apply_flags(self) -> (&'static str, &'static str) {
        match self {
            Self::Operator => ("--operator-input", "--operator-sig"),
            Self::SystemAccount => ("--sysaccount-input", "--sysaccount-sig"),
        }
    }
}

enum Plan {
    NoCeremony,
    Ceremony(Value),
}

struct BusTool<'a> {
    runner: &'a mut dyn CommandRunner,
    program: &'a Path,
    nats_dir: &'a Path,
    ports: Ports,
}

impl BusTool<'_> {
    fn run(&mut self, verb: &str, root: &str, extra: Vec<String>) -> Result<Value, String> {
        let mut args = vec![
            verb.to_owned(),
            "--nats-dir".into(),
            self.nats_dir.to_string_lossy().into_owned(),
            "--root-pub".into(),
            root.to_owned(),
        ];
        args.extend(extra);
        let fail = |reason: &str| format!("ck-bus {verb} failed: {reason}");
        let result = self
            .runner
            .run(&self.program.to_string_lossy(), &args)
            .map_err(|reason| fail(&reason))?;
        if result.exit_code != Some(0) {
            let reason = if result.stderr.trim().is_empty() {
                result
                    .exit_code
                    .map_or_else(|| "no exit code".into(), |code| format!("exit {code}"))
            } else {
                result.stderr.trim().to_owned()
            };
            return Err(fail(&reason));
        }
        serde_json::from_str(&result.stdout).map_err(|_| {
            fail(if result.stderr.trim().is_empty() {
                "invalid JSON"
            } else {
                result.stderr.trim()
            })
        })
    }

    fn plan(&mut self, root: &str, keys: &keys::BusKeys) -> Result<Plan, String> {
        let mut reply = self.run(
            "install-plan",
            root,
            vec![
                "--signer-pub".into(),
                keys.signer_pub.clone(),
                "--sysaccount-pub".into(),
                keys.sysaccount_pub.clone(),
            ],
        )?;
        match reply["status"].as_str() {
            Some("no ceremony needed") => Ok(Plan::NoCeremony),
            Some("ceremony needed") => Ok(Plan::Ceremony(reply["payloads"].take())),
            status => Err(format!(
                "ck-bus install-plan failed: {}",
                status.unwrap_or("missing status")
            )),
        }
    }

    fn apply(
        &mut self,
        root: &str,
        signed: &[(PayloadKind, PathBuf, String)],
    ) -> Result<BTreeMap<String, String>, String> {
        let mut extra = vec![
            "--port".into(),
            self.ports.client.to_string(),
            "--monitor-port".into(),
            self.ports.monitor.to_string(),
        ];
        for (kind, path, signature) in signed {
            let (input_flag, sig_flag) = kind.apply_flags();
            extra.extend([
                input_flag.into(),
                path.to_string_lossy().into_owned(),
                sig_flag.into(),
                signature.clone(),
            ]);
        }
        let mut reply = self.run("install-apply", root, extra)?;
        let status = reply["status"].as_str().unwrap_or("missing status");
        if status != "applied" {
            return Err(format!("ck-bus install-apply failed: {status}"));
        }
        let env: BTreeMap<String, String> = serde_json::from_value(reply["env"].take())
            .map_err(|_| "ck-bus install-apply failed: invalid env")?;
        for name in [
            "CKBUS_NATS_URL",
            "CKBUS_OPERATOR_JWT",
            "CKBUS_SYSTEM_ACCOUNT",
        ] {
            if env.get(name).is_none_or(String::is_empty) {
                return Err(format!(
                    "ck-bus install-apply failed: missing or empty {name}"
                ));
            }
        }
        if Path::new(&env["CKBUS_OPERATOR_JWT"]) != self.nats_dir.join("operator.jwt") {
            return Err(
                "ck-bus install-apply failed: CKBUS_OPERATOR_JWT names the wrong path".into(),
            );
        }
        Ok(env)
    }
}

/// Checking the recorded root doesn't sign its payloads. Only the payload
/// identities decide whether to ask for a new plan with a new root.
fn check_payloads(payloads: &Value) -> Result<Vec<(PayloadKind, &Value)>, String> {
    let mut seen = Vec::new();
    for payload in payloads.as_array().ok_or(UNEXPECTED_PLAN)? {
        let kind = PayloadKind::from_value(payload).ok_or(UNEXPECTED_PLAN)?;
        if seen.iter().any(|(previous, _)| *previous == kind) {
            return Err(UNEXPECTED_PLAN.into());
        }
        seen.push((kind, payload));
    }
    if seen.is_empty() {
        return Err(UNEXPECTED_PLAN.into());
    }
    Ok(seen)
}

type SigningInput = (PayloadKind, PathBuf, Vec<u8>);

fn read_payloads(nats_dir: &Path, payloads: &Value) -> Result<[SigningInput; 2], String> {
    let [first, second] = check_payloads(payloads)?
        .try_into()
        .map_err(|_| UNEXPECTED_PLAN)?;
    if !fs::symlink_metadata(nats_dir.join("ceremony")).is_ok_and(|meta| meta.is_dir()) {
        return Err(UNEXPECTED_PLAN.into());
    }
    let read = |(kind, payload): (PayloadKind, &Value)| -> Result<SigningInput, String> {
        let path = kind.file(nats_dir);
        if !path
            .to_str()
            .is_some_and(|path| payload["path"].as_str() == Some(path))
            || !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
        {
            return Err(UNEXPECTED_PLAN.into());
        }
        let bytes = fs::read(&path).map_err(|_| UNEXPECTED_PLAN)?;
        if payload["sha256"].as_str() != Some(&hex(&Sha256::digest(&bytes))) {
            return Err(UNEXPECTED_PLAN.into());
        }
        Ok((kind, path, bytes))
    };
    // Neither payload may be signed until both buffers and digests pass.
    Ok([read(first)?, read(second)?])
}

/// The system account ID ck-bus keeps in the NATS directory.
fn system_account(nats_dir: &Path) -> Result<Option<String>, String> {
    let path = nats_dir.join("system_account");
    match fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text.trim().to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

/// Refuse to sign unless both inputs name only the new root, the two public
/// keys from the vault and the system account. `known_account` is the ID from
/// before the plan, which no ceremony may change. A first setup has none.
fn check_authorized_keys(
    nats_dir: &Path,
    known_account: Option<String>,
    root_pub: &str,
    keys: &keys::BusKeys,
    inputs: &[SigningInput; 2],
) -> Result<(), String> {
    let account = system_account(nats_dir)?.ok_or(UNEXPECTED_PLAN)?;
    if known_account.is_some_and(|known| known != account) {
        return Err(UNEXPECTED_PLAN.into());
    }
    let input = |wanted: PayloadKind| {
        inputs
            .iter()
            .find(|(kind, ..)| *kind == wanted)
            .map(|(_, _, bytes)| bytes.as_slice())
            .ok_or(UNEXPECTED_PLAN)
    };
    let expected = CeremonyKeys {
        root_pub,
        signer_pub: &keys.signer_pub,
        sysaccount_pub: &keys.sysaccount_pub,
        system_account: &account,
    };
    ceremony_inputs_match(
        &expected,
        input(PayloadKind::Operator)?,
        input(PayloadKind::SystemAccount)?,
    )
    .then_some(())
    .ok_or_else(|| UNEXPECTED_PLAN.into())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").expect("writing to a String cannot fail");
    }
    text
}

fn generate_root() -> SigningKey {
    #[cfg(all(test, feature = "test-support"))]
    if tests_preflight::USE_FIXED_ROOT.get() {
        return SigningKey::from_bytes(&tests_preflight::FIXED_ROOT);
    }
    SigningKey::generate(&mut rand_core::OsRng)
}

#[cfg(feature = "test-support")]
thread_local! {
    static SIGNATURES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Return the unpadded base64url Ed25519 signature of the exact input bytes.
pub fn sign_ceremony_input(key: &SigningKey, input: &[u8]) -> String {
    #[cfg(feature = "test-support")]
    SIGNATURES.set(SIGNATURES.get() + 1);
    URL_SAFE_NO_PAD.encode(key.sign(input).to_bytes())
}

/// Drain this thread's signature count, so parallel tests do not share it.
#[cfg(feature = "test-support")]
pub fn take_ceremony_signature_count() -> usize {
    SIGNATURES.replace(0)
}
