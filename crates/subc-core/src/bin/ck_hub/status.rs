use std::io::Write;

use cortexkit_causes::{Cause, Causes, StaticCauseDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use subc_control::HubUnreachableReason;
use subc_core::causes::hub;
use tokio::time::{self, Instant};

use super::{
    callosum, format_json_output, join::Name, message, output_line, terminal_safe_string,
    CallFailure, CkError, JsonOutput, ModuleCalls, HUB_LEAVE_CAPABILITY, REGISTRY,
};

const BUS: &str = "ckbus";
const HUB_STATUS: &str = "ckbus.hub_status";
const MOVE_STATUS: &str = "hub.move_status";
// After sign-in is acknowledged, the bus can still look switched off before
// its queued start runs. Wait briefly here, not for the full join limit.
const BUS_SWITCHED_OFF_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
enum Hub {
    None,
    Hosted,
    ThisComputer,
    Peer(String),
}

fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn fingerprint(row: &Value) -> Option<&str> {
    row["fingerprint"].as_str().filter(|fp| is_hex(fp, 32))
}

// Match the hub-row forms understood by ck-bus, including its validation of a
// peer pin. The CLI needs only the chosen computer, not its dial candidates.
fn parse_hub(row: &Value) -> Option<Hub> {
    let row = match row {
        Value::Null => return Some(Hub::None),
        Value::Array(rows) => match rows.as_slice() {
            [] => return Some(Hub::None),
            [row] => row,
            _ => return None,
        },
        row => row,
    };
    if row["kind"] == "none" {
        return Some(Hub::None);
    }
    let source = row["source"].as_str()?;
    if source == "hosted" {
        return Some(Hub::Hosted);
    }
    let fp = fingerprint(row)?;
    match source {
        "self" => Some(Hub::ThisComputer),
        "peer"
            if row["spki_sha256"]
                .as_str()
                .is_some_and(|pin| is_hex(pin, 64)) =>
        {
            Some(Hub::Peer(fp.to_owned()))
        }
        _ => None,
    }
}

/// What the app reads instead of a name that isn't there.
pub(super) const UNNAMED: &str = "your other computer";

#[derive(Clone, Copy)]
enum Tunnel {
    Established,
    Connecting,
    Offline,
}

pub(super) struct Computer {
    name: Option<String>,
    pub(super) fingerprint: String,
    pub(super) this_computer: bool,
    hub_conflict: Option<Value>,
    tunnel: Tunnel,
    /// When it joined the account, by the account's clock.
    account_joined_ms: Option<u64>,
    /// It was removed from the account and came back. The old pairing doesn't count
    /// any more, so nothing reaches it until the two are paired again.
    needs_pairing: bool,
}

impl Computer {
    /// What to type for this computer in a command: its name if every shell takes it as
    /// one word in double quotes and no other of `all` has it, or else its fingerprint.
    pub(super) fn in_command(&self, all: &[Self]) -> String {
        let shared = |name: &str| {
            let same = |other: &&Self| {
                let other = other.name.as_deref().unwrap_or_default();
                other.to_lowercase() == name.to_lowercase()
            };
            all.iter().filter(same).count() > 1
        };
        match &self.name {
            Some(name) if shared(name) => self.fingerprint.clone(),
            Some(name)
                if name
                    .chars()
                    .all(|c| c.is_alphanumeric() || "-_.".contains(c)) =>
            {
                name.clone()
            }
            Some(name)
                if name
                    .chars()
                    .all(|c| c.is_alphanumeric() || "-_. '’()".contains(c)) =>
            {
                format!("\"{name}\"")
            }
            _ => self.fingerprint.clone(),
        }
    }

    fn name(&self) -> &str {
        self.name.as_deref().unwrap_or_else(|| {
            if self.this_computer {
                &self.fingerprint[..8]
            } else {
                "unnamed"
            }
        })
    }

    pub(super) fn display_name(&self) -> String {
        terminal_safe_string(self.name())
    }

    pub(super) fn is_connected(&self) -> bool {
        matches!(self.tunnel, Tunnel::Established)
    }

    /// Which of two computers that both have nothing joins the other: the one
    /// that joined the account later. Both computers must come to the same
    /// answer, so the fingerprints decide when one of the times isn't known.
    pub(super) fn joins(&self, other: &Self) -> bool {
        match (self.account_joined_ms, other.account_joined_ms) {
            (Some(own), Some(other)) if own != other => own > other,
            _ => self.fingerprint > other.fingerprint,
        }
    }

    pub(super) fn name_for_output(&self) -> Name {
        let name = self.name.as_deref().map(str::trim);
        Name {
            terminal: self.display_name(),
            app: match name.filter(|name| !name.is_empty()) {
                Some(name) => name.to_owned(),
                None if self.this_computer => "this computer".to_owned(),
                None => UNNAMED.to_owned(),
            },
            this_computer: self.this_computer,
            id: Some(self.fingerprint.clone()),
            given: name.filter(|name| !name.is_empty()).map(str::to_owned),
        }
    }

    pub(super) fn cause(&self, definition: StaticCauseDefinition) -> Cause {
        hub::computer(definition, &self.fingerprint, self.name.as_deref())
    }

    pub(super) fn display_name_or_fingerprint(&self) -> String {
        terminal_safe_string(self.name.as_deref().unwrap_or(&self.fingerprint))
    }

    pub(super) fn conflicting_hub(&self) -> Result<Option<&str>, CkError> {
        self.hub_conflict
            .as_ref()
            .map(|conflict| {
                conflict["their_hub_fingerprint"]
                    .as_str()
                    .filter(|fp| is_hex(fp, 32))
                    .ok_or_else(|| message("Not joined: the other computer didn't say clearly which main computer it uses."))
            })
            .transpose()
    }
}

fn local_computer_name() -> Option<String> {
    #[cfg(unix)]
    let name = nix::unistd::gethostname()
        .ok()
        .map(|name| name.to_string_lossy().into_owned());
    #[cfg(windows)]
    let name = std::env::var("COMPUTERNAME").ok();
    #[cfg(not(any(unix, windows)))]
    let name: Option<String> = None;
    name.filter(|name| !name.trim().is_empty())
}

pub(super) struct Roster {
    hub: Option<Hub>,
    pub(super) computers: Vec<Computer>,
    /// Computers that used this hub until they left the account. Empty where this
    /// computer isn't the hub.
    removed: Vec<RemovedComputer>,
    pub(super) unpaired_hub: Option<Value>,
}

#[derive(Clone, Serialize)]
struct RemovedComputer {
    name: String,
    fingerprint: String,
}

impl Roster {
    /// The computer that is the hub, if it's one of the person's own.
    pub(super) fn main_computer(&self) -> Option<&Computer> {
        let fingerprint = self.hub_fingerprint().ok()??;
        self.computer_by_fingerprint(fingerprint)
    }

    pub(super) fn hub_fingerprint(&self) -> Result<Option<&str>, CkError> {
        let hub = self.hub.as_ref().ok_or_else(|| {
            message("Connected Devices did not say clearly which computer is the main computer.")
        })?;
        Ok(match hub {
            Hub::ThisComputer => Some(&self.computers[0].fingerprint),
            Hub::Peer(fingerprint) => Some(fingerprint),
            _ => None,
        })
    }

    pub(super) fn this_computer(&self) -> &Computer {
        &self.computers[0]
    }

    /// Whether the computer `peer` uses this one as its hub while this one
    /// doesn't. Connected Devices reports a peer's hub only when it's another one.
    pub(super) fn is_hub_of(&self, peer: &str) -> bool {
        self.computer_by_fingerprint(peer).is_some_and(|peer| {
            peer.conflicting_hub().ok().flatten() == Some(&self.this_computer().fingerprint)
        })
    }

    pub(super) fn computer_by_fingerprint(&self, fp: &str) -> Option<&Computer> {
        self.computers
            .iter()
            .find(|computer| computer.fingerprint == fp)
    }

    /// Whether `target` is the name of more than one paired computer.
    pub(super) fn shares_name(&self, target: &str) -> bool {
        let named = |computer: &&Computer| {
            !computer.this_computer && computer.name.as_deref() == Some(target)
        };
        self.computers.iter().filter(named).count() > 1
    }

    pub(super) fn find(&self, target: &str, allow_self: bool) -> Result<&Computer, CkError> {
        let eligible = self
            .computers
            .iter()
            .filter(|computer| allow_self || !computer.this_computer);
        if let Some(computer) = eligible
            .clone()
            .find(|computer| computer.fingerprint == target)
        {
            return Ok(computer);
        }
        let mut matches = eligible.filter(|computer| computer.name.as_deref() == Some(target));
        let name = terminal_safe_string(target);
        let action = if allow_self {
            "Not moved"
        } else {
            "Not joined"
        };
        let computer = matches.next().ok_or_else(|| {
            let allowed = if allow_self {
                "this computer or a paired computer"
            } else {
                "a paired computer"
            };
            message(format!("{action}: {name} is not {allowed}."))
        })?;
        if matches.next().is_some() {
            return Err(message(format!(
                "{action}: more than one computer is named {name}. Use its fingerprint."
            )));
        }
        Ok(computer)
    }
}

pub(super) async fn read_roster(calls: &mut impl ModuleCalls) -> Result<Roster, CkError> {
    read_roster_with_causes(calls)
        .await
        .map_err(|(error, _)| error)
}

pub(super) async fn read_roster_with_causes(
    calls: &mut impl ModuleCalls,
) -> Result<Roster, (CkError, Vec<Value>)> {
    let reply = calls
        .call(callosum::MODULE, callosum::DEVICES_READ, json!({}))
        .await
        .map_err(|error| {
            (message("Connected Devices did not say which computers are paired and which one is the main computer."), error.causes(callosum::MODULE))
        })?;
    parse_roster(&reply).map_err(|error| (error, Vec::new()))
}

fn roster_body(reply: &Value) -> &Value {
    match reply.get("result") {
        Some(result) if reply.as_object().is_some_and(|object| object.len() == 1) => result,
        _ => reply,
    }
}

fn parse_roster(reply: &Value) -> Result<Roster, CkError> {
    let body = roster_body(reply);
    let hub = body.get("hub").and_then(parse_hub);
    let devices = body["devices"]
        .as_array()
        .ok_or_else(|| message("Connected Devices did not report the paired devices."))?;
    let own = &body["self"];
    let own_fp = fingerprint(own)
        .ok_or_else(|| message("Connected Devices did not report this computer's fingerprint."))?;
    let mut computers = vec![Computer {
        name: own["account_name"].as_str().map(str::to_owned),
        fingerprint: own_fp.to_owned(),
        this_computer: true,
        hub_conflict: None,
        tunnel: Tunnel::Established,
        account_joined_ms: own["account_joined_ms"].as_u64(),
        needs_pairing: false,
    }];
    let mut removed = Vec::new();
    for device in devices {
        if device["device_class"] != "computer" {
            continue;
        }
        if device["trust"] == "tombstoned" {
            if let Some(fp) = fingerprint(device).filter(|_| hub == Some(Hub::ThisComputer)) {
                removed.push(RemovedComputer {
                    name: device["name"].as_str().unwrap_or(fp).to_owned(),
                    fingerprint: fp.to_owned(),
                });
            }
            continue;
        }
        let fp = fingerprint(device).ok_or_else(|| {
            message("Connected Devices reported a paired computer without a readable fingerprint.")
        })?;
        if fp == own_fp {
            continue;
        }
        let tunnel = match device["tunnel"].as_str() {
            Some("established") => Tunnel::Established,
            Some(state) if state == "away" || state.starts_with("closed:") => Tunnel::Offline,
            // A tunnel that is still coming up isn't an offline computer we
            // can leave behind. Wait for it instead of counting the move done.
            _ => Tunnel::Connecting,
        };
        computers.push(Computer {
            name: device["name"].as_str().map(str::to_owned),
            fingerprint: fp.to_owned(),
            this_computer: false,
            hub_conflict: device.get("hub_conflict").cloned(),
            tunnel,
            account_joined_ms: device["account_joined_ms"].as_u64(),
            needs_pairing: device["trust"] == "suspended",
        });
    }
    computers[1..].sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
    removed.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
    Ok(Roster {
        hub,
        computers,
        removed,
        unpaired_hub: body.get("unpaired_hub").cloned(),
    })
}

#[derive(Default)]
pub(in super::super) struct SetupHub {
    pub paired: Vec<(String, String)>,
    pub target: Option<SetupHubTarget>,
    pub joined: bool,
    pub first_needed: Option<String>,
}

pub(in super::super) struct SetupHubTarget {
    pub fingerprint: String,
    pub via: String,
}

/// Reads the same local hub and registry status as `ck hub status`, with the
/// hub claims from the inventory that `ck hub join` uses to select a fleet.
pub(in super::super) async fn setup_hub(calls: &mut super::CkClient, reply: &Value) -> SetupHub {
    discover_setup_hub(calls, reply).await
}

pub(super) async fn discover_setup_hub(calls: &mut impl ModuleCalls, reply: &Value) -> SetupHub {
    let Ok(roster) = parse_roster(reply) else {
        return SetupHub::default();
    };
    let verified = roster_body(reply)["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|device| device["trust"] == "verified")
        .filter_map(fingerprint)
        .collect::<std::collections::BTreeSet<_>>();
    let peers = roster
        .computers
        .iter()
        .filter(|c| !c.this_computer && verified.contains(c.fingerprint.as_str()));
    let claims = peers
        .clone()
        .filter_map(|c| c.conflicting_hub().ok().flatten())
        .collect::<std::collections::BTreeSet<_>>();
    let current_peer = match &roster.hub {
        Some(Hub::Peer(fp)) => Some(fp.as_str()),
        _ => None,
    };
    let configured = current_peer.or_else(|| roster.unpaired_hub.as_ref().and_then(fingerprint));
    let target = match claims.len() {
        0 => configured,
        1 => claims.first().copied(),
        _ => None,
    };
    let joined = if let Some(current) = current_peer.filter(|fp| Some(*fp) == target) {
        verified.contains(current)
            && match read_bus(calls, None).await {
                Ok(bus) => match bus.linked_id() {
                    Some(id) => has_records_of(calls, id).await,
                    None => false,
                },
                Err(_) => false,
            }
    } else {
        false
    };
    let first_needed = if target.is_none() && peers.clone().count() + 1 == roster.computers.len() {
        first_computer_needed(calls, &roster)
            .await
            .map(|c| c.fingerprint.clone())
    } else {
        None
    };
    SetupHub {
        paired: peers
            .clone()
            .map(|c| (c.fingerprint.clone(), c.display_name()))
            .collect(),
        target: target.map(|fp| {
            // Hub join follows the selected peer's claim. If only another
            // peer reported this hub, pass that peer as the command's target.
            let reported_by_target = roster.computer_by_fingerprint(fp).is_some_and(|c| {
                c.conflicting_hub()
                    .is_ok_and(|claim| claim.or(configured) == Some(fp))
            });
            let via = if reported_by_target {
                fp
            } else {
                peers
                    .clone()
                    .find_map(|c| {
                        (c.conflicting_hub().ok().flatten() == Some(fp))
                            .then_some(c.fingerprint.as_str())
                    })
                    .unwrap_or(fp)
            };
            SetupHubTarget {
                fingerprint: fp.to_owned(),
                via: via.to_owned(),
            }
        }),
        joined,
        first_needed,
    }
}

/// A missing claim is not an answer. Ask each computer's message bus whether it
/// actually has no hub before telling the person to finish the first computer.
pub(super) async fn first_computer_needed<'a>(
    calls: &mut impl ModuleCalls,
    roster: &'a Roster,
) -> Option<&'a Computer> {
    if roster.hub != Some(Hub::None) || !roster.unpaired_hub.as_ref().is_none_or(Value::is_null) {
        return None;
    }
    let peers = &roster.computers[1..];
    if peers.iter().any(|peer| {
        !peer.is_connected() || peer.needs_pairing || !matches!(peer.conflicting_hub(), Ok(None))
    }) {
        return None;
    }
    for peer in peers {
        if !read_bus(calls, Some(&peer.fingerprint))
            .await
            .is_ok_and(|bus| bus.has_no_hub())
        {
            return None;
        }
    }
    peers
        .iter()
        .min_by_key(|peer| peer.account_joined_ms.unwrap_or(u64::MAX))
}

pub(in super::super) fn first_computer_sentence(name: &str) -> String {
    format!("{name} isn't set up as your first computer yet.")
}

#[derive(Deserialize)]
struct BusHub {
    id: String,
}

#[derive(Deserialize)]
pub(super) struct BusStatus {
    hub: Option<BusHub>,
    linked: bool,
    state: BusState,
    /// Why its main computer can't be reached. An older bus doesn't send it. Kept
    /// as sent, so that a form this version doesn't know can't make the rest of
    /// the answer unreadable.
    not_connected: Option<Value>,
    /// Why the hub that should run on this computer can't start, for the person.
    hub_setup_error: Option<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum BusState {
    Ok,
    NotSetUp,
    Unreachable,
    Moving,
}

impl BusStatus {
    fn id(&self) -> Option<&str> {
        self.hub.as_ref().map(|hub| hub.id.as_str())
    }

    fn is_linked(&self) -> bool {
        self.state == BusState::Ok && self.linked
    }

    fn has_no_hub(&self) -> bool {
        self.state == BusState::NotSetUp && !self.linked && self.hub.is_none()
    }

    fn not_connected(&self) -> Option<HubUnreachableReason> {
        self.not_connected
            .as_ref()
            .map(|sent| HubUnreachableReason::read(Some(sent)))
    }

    pub(super) fn linked_id(&self) -> Option<&str> {
        if self.is_linked() {
            self.id()
        } else {
            None
        }
    }

    pub(super) fn linked_id_if_changed(&self, old_id: Option<&str>) -> Option<&str> {
        // A stale `ok` can still describe the old hub. Compare hub IDs,
        // not generations, which are per computer.
        self.linked_id().filter(|id| Some(*id) != old_id)
    }
}

#[derive(Deserialize)]
struct RegistryStatus {
    installed_hub_id: Option<String>,
    state: RegistryState,
    #[serde(default)]
    moves_held: bool,
}

impl RegistryStatus {
    fn shows_move(&self) -> bool {
        self.moves_held || matches!(self.state, RegistryState::Seeding | RegistryState::Fenced)
    }

    /// Whether the shared lists on this computer and on hub `hub_id` have the same beginning
    /// and then went apart. Agents and Projects stops for other causes as well and doesn't
    /// say which. In this one it is on its way to the hub, so it still has the records of
    /// another hub, and holds the moves of Fonsos.
    fn is_parted_from(&self, hub_id: &str) -> bool {
        self.state == RegistryState::Fenced
            && self.moves_held
            && self
                .installed_hub_id
                .as_deref()
                .is_some_and(|installed| installed != hub_id)
    }
}

/// What the projects and Fonsos on this computer are to those on a hub.
#[derive(PartialEq, Eq)]
pub(super) enum Records {
    /// They are the same.
    Shared,
    /// Both were changed separately after a common beginning.
    Parted,
    /// Anything else, also when nobody answered.
    Other,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RegistryState {
    Installed,
    Seeding,
    Fenced,
    BackfillIncomplete,
    JoinPending,
}

pub(super) async fn read_bus(
    calls: &mut impl ModuleCalls,
    peer: Option<&str>,
) -> Result<BusStatus, CallFailure> {
    let value = result(read_status(calls, peer, BUS, HUB_STATUS).await?)?;
    if value.get("hub").is_none() {
        return Err(CallFailure::NoReply);
    }
    let status: BusStatus = serde_json::from_value(value).map_err(|_| CallFailure::NoReply)?;
    if status.id().is_some_and(|id| !is_hex(id, 64)) {
        return Err(CallFailure::NoReply);
    }
    Ok(status)
}

pub(super) async fn old_hub_id(
    calls: &mut impl ModuleCalls,
    action: &str,
) -> Result<Option<String>, CkError> {
    old_hub_id_with_causes(calls, action)
        .await
        .map_err(|(error, _)| error)
}

pub(super) async fn old_hub_id_with_causes(
    calls: &mut impl ModuleCalls,
    action: &str,
) -> Result<Option<String>, (CkError, Vec<Value>)> {
    old_hub_id_from(read_bus(calls, None).await, action)
}

/// A join after pairing may arrive before the account acknowledgement starts
/// the bus, or while the bus is still registering. Neither is a failed join.
pub(super) async fn old_hub_id_for_join(
    calls: &mut impl ModuleCalls,
    limit: std::time::Duration,
) -> Result<Option<String>, (CkError, Vec<Value>)> {
    let deadline = Instant::now() + limit;
    let mut switched_off_until = None;
    let mut read_by = deadline;
    let mut last = CallFailure::NoReply;
    let result = loop {
        match time::timeout_at(read_by, read_bus(calls, None)).await {
            Ok(Err(CallFailure::RouteRefused(Some(refusal)))) if bus_is_switched_off(&refusal) => {
                last = CallFailure::RouteRefused(Some(refusal));
                read_by = deadline.min(
                    *switched_off_until
                        .get_or_insert_with(|| Instant::now() + BUS_SWITCHED_OFF_WAIT),
                );
            }
            Ok(Err(CallFailure::RouteRefused(Some(refusal)))) if bus_may_start(&refusal) => {
                last = CallFailure::RouteRefused(Some(refusal));
                read_by = deadline;
            }
            Ok(result) => break result,
            Err(_) => break Err(last),
        }
        time::sleep_until(read_by.min(Instant::now() + super::POLL_INTERVAL)).await;
        if Instant::now() >= read_by {
            break Err(last);
        }
    };
    old_hub_id_from(result, "Not joined")
}

fn bus_may_start(refusal: &subc_protocol::ErrorBody) -> bool {
    let detail = refusal.detail.as_ref();
    detail.is_some_and(|body| {
        body["reason"] == subc_control::machine::COMPUTER_NEEDS_SIGN_IN
            || body["expected_back"] == true
    }) || (refusal.code == subc_protocol::error_codes::MODULE_WARMING
        && subc_protocol::error_codes::is_retryable_route_open_refusal(refusal))
}

fn bus_is_switched_off(refusal: &subc_protocol::ErrorBody) -> bool {
    refusal.code == subc_protocol::error_codes::TARGET_UNAVAILABLE
        && refusal
            .detail
            .as_ref()
            .and_then(|detail| detail["causes"].as_array())
            .is_some_and(|causes| {
                causes
                    .iter()
                    .any(|cause| cause["code"] == "part_switched_off")
            })
}

fn old_hub_id_from(
    status: Result<BusStatus, CallFailure>,
    action: &str,
) -> Result<Option<String>, (CkError, Vec<Value>)> {
    let status = status.map_err(|error| {
        (
            message(format!(
                "{action}: the Message Bus did not say which main computer this one uses now. Try again shortly."
            )),
            error.causes(BUS),
        )
    })?;
    Ok(status.hub.map(|hub| hub.id))
}

/// Whether the projects and Fonsos on this computer are the ones of hub `hub_id`.
pub(super) async fn has_records_of(calls: &mut impl ModuleCalls, hub_id: &str) -> bool {
    records_on(calls, hub_id).await == Records::Shared
}

/// How this computer's projects and Fonsos stand to those on hub `hub_id`.
pub(super) async fn records_on(calls: &mut impl ModuleCalls, hub_id: &str) -> Records {
    match read_registry(calls, None).await {
        Ok(registry)
            if registry.state == RegistryState::Installed
                && registry.installed_hub_id.as_deref() == Some(hub_id) =>
        {
            Records::Shared
        }
        Ok(registry) if registry.is_parted_from(hub_id) => Records::Parted,
        _ => Records::Other,
    }
}

async fn read_registry(
    calls: &mut impl ModuleCalls,
    peer: Option<&str>,
) -> Result<RegistryStatus, CallFailure> {
    let value = read_status(calls, peer, REGISTRY, MOVE_STATUS).await?;
    serde_json::from_value(result(value)?).map_err(|_| CallFailure::NoReply)
}

/// The bus and Agents and Projects both answer inside `{"result": …}`.
pub(super) fn result(mut value: Value) -> Result<Value, CallFailure> {
    value
        .get_mut("result")
        .map(Value::take)
        .ok_or(CallFailure::NoReply)
}

async fn read_status(
    calls: &mut impl ModuleCalls,
    peer: Option<&str>,
    module: &str,
    method: &str,
) -> Result<Value, CallFailure> {
    match peer {
        Some(fingerprint) => {
            calls
                .call(&format!("fed:{fingerprint}:{module}"), method, json!({}))
                .await
        }
        None => calls.call(module, method, json!({})).await,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Connecting,
    WaitingForNewHub,
    NoHub,
    OnHub,
    IsTheHub,
    Unknown,
    SendingData,
    JoinPending,
    Done,
    Offline,
    NeedsAttention,
}

impl State {
    fn text(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::WaitingForNewHub => "waiting for the new main computer",
            Self::NoHub => "has no main computer yet",
            Self::OnHub => "connected to the main computer",
            Self::IsTheHub => "is the main computer",
            Self::Unknown => "can't tell which main computer it uses",
            Self::SendingData => "linked, sending its data",
            Self::JoinPending => "waiting for join confirmation",
            Self::Done => "done",
            Self::Offline => "offline: finishes when it reconnects",
            Self::NeedsAttention => "needs attention: fenced",
        }
    }
}

#[derive(Serialize)]
pub(super) struct ComputerProgress {
    name: String,
    fingerprint: String,
    this_computer: bool,
    state: State,
    /// Shown instead of the state's own words.
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    causes: Option<Vec<Value>>,
    #[serde(skip)]
    given_name: Option<String>,
    hub_id: Option<String>,
    entorhinal_state: Option<RegistryState>,
}

impl ComputerProgress {
    #[cfg(test)]
    pub(super) fn for_test(name: &str, fingerprint: &str, this_computer: bool) -> Self {
        Self {
            name: name.to_owned(),
            fingerprint: fingerprint.to_owned(),
            this_computer,
            state: State::OnHub,
            message: None,
            causes: None,
            given_name: None,
            hub_id: None,
            entorhinal_state: None,
        }
    }

    fn unknown(computer: &Computer, all: &[Computer]) -> Self {
        Self {
            name: computer.name().to_owned(),
            fingerprint: computer.fingerprint.clone(),
            this_computer: computer.this_computer,
            state: match computer.tunnel {
                Tunnel::Established => State::WaitingForNewHub,
                Tunnel::Connecting => State::Connecting,
                Tunnel::Offline => State::Offline,
            },
            message: computer.needs_pairing.then(|| {
                format!(
                    "needs to be paired again: ck callosum pair --computer {}",
                    computer.in_command(all)
                )
            }),
            causes: computer
                .needs_pairing
                .then(|| vec![computer.cause(hub::NEEDS_PAIRING_AGAIN).to_json_value()]),
            given_name: computer.name.clone(),
            hub_id: None,
            entorhinal_state: None,
        }
    }

    /// The name, with a short mark of its own where `others` has it, too.
    pub(super) fn label(&self, others: &[Self]) -> String {
        let mut name = terminal_safe_string(&self.name);
        if others.iter().filter(|row| row.name == self.name).count() > 1 {
            let mark = self.fingerprint.get(..8).unwrap_or(&self.fingerprint);
            name = format!("{name} · {mark}");
        }
        if self.this_computer {
            format!("{name} (this computer)")
        } else {
            name
        }
    }
}

#[derive(Serialize)]
pub(super) struct Progress {
    computers: Vec<ComputerProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) causes: Option<Causes>,
    pub(super) new_hub_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hub_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    removed_computers: Vec<RemovedComputer>,
}

impl Progress {
    pub(super) fn unknown(roster: &Roster) -> Self {
        Self {
            computers: roster
                .computers
                .iter()
                .map(|computer| ComputerProgress::unknown(computer, &roster.computers))
                .collect(),
            causes: None,
            new_hub_id: None,
            hub_fingerprint: None,
            removed_computers: Vec::new(),
        }
    }

    pub(super) fn complete(&self) -> bool {
        self.new_hub_id.is_some()
            && self
                .computers
                .iter()
                .all(|row| matches!(row.state, State::Done | State::Offline))
    }

    pub(super) fn waits_for_join(&self) -> bool {
        self.computers
            .iter()
            .any(|row| row.state == State::JoinPending)
    }

    pub(super) fn offline(&self) -> Vec<String> {
        self.computers
            .iter()
            .filter(|row| row.state == State::Offline)
            .map(|row| row.label(&self.computers))
            .collect()
    }

    pub(super) fn render_changes(
        &self,
        previous: Option<&Self>,
        out: &mut impl Write,
    ) -> Result<(), CkError> {
        for row in &self.computers {
            let unchanged = previous.is_some_and(|previous| {
                previous
                    .computers
                    .iter()
                    .any(|old| old.fingerprint == row.fingerprint && old.state == row.state)
            });
            if !unchanged {
                let message = row.message.as_deref();
                let state = message
                    .filter(|_| row.state == State::NeedsAttention)
                    .map_or_else(|| row.state.text().to_owned(), terminal_safe_string);
                output_line(out, format_args!("{}: {state}", row.label(&self.computers)))?;
            }
        }
        Ok(())
    }

    pub(super) fn render(
        &self,
        json_output: JsonOutput,
        out: &mut impl Write,
    ) -> Result<(), CkError> {
        if json_output.enabled {
            let value = json_output.value(&serde_json::to_value(self)?);
            output_line(out, format_args!("{}", format_json_output(&value)?))
        } else {
            output_line(out, format_args!("Computer | State"))?;
            for row in &self.computers {
                let state = match &row.message {
                    Some(message) => terminal_safe_string(message),
                    None if self.hub_fingerprint.is_some() && row.state == State::Offline => {
                        "offline".to_owned()
                    }
                    None => row.state.text().to_owned(),
                };
                let role = if self.hub_fingerprint.as_deref() == Some(&row.fingerprint)
                    && row.state != State::IsTheHub
                {
                    "is the main computer, "
                } else {
                    ""
                };
                output_line(
                    out,
                    format_args!("{} | {role}{state}", row.label(&self.computers)),
                )?;
            }
            for computer in &self.removed_computers {
                let name = terminal_safe_string(&computer.name);
                output_line(
                    out,
                    format_args!("{name} | removed from your account, no access here"),
                )?;
            }
            if self
                .computers
                .iter()
                .any(|row| row.this_computer && row.state == State::NoHub)
            {
                output_line(out, format_args!("Run `ck setup join` to finish."))?;
            }
            Ok(())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProgressContext {
    Status,
    Move,
    AlreadySelectedMove,
}

#[derive(Clone, Copy)]
enum SampleView<'a> {
    Settled {
        hub_fingerprint: &'a str,
        /// The name the person gave the hub computer.
        hub_name: Option<&'a str>,
        hub_id: Option<&'a str>,
    },
    Progress {
        new_hub_id: Option<&'a str>,
        context: ProgressContext,
        hub_name: Option<&'a str>,
    },
}

pub(super) async fn read_progress(
    calls: &mut impl ModuleCalls,
    roster: &Roster,
    target: Option<&str>,
    old_hub_id: Option<&str>,
    known_new_hub_id: Option<&str>,
    context: ProgressContext,
) -> Progress {
    let mut progress = Progress::unknown(roster);
    if context == ProgressContext::Status {
        progress.removed_computers = roster.removed.clone();
    }
    let mut target_hub_id = known_new_hub_id.map(str::to_owned);
    let mut samples = Vec::with_capacity(roster.computers.len());
    for computer in &roster.computers {
        let sample = if matches!(computer.tunnel, Tunnel::Established) {
            let peer = (!computer.this_computer).then_some(computer.fingerprint.as_str());
            let bus = read_bus(calls, peer).await;
            let registry = read_registry(calls, peer).await;
            if target == Some(&computer.fingerprint) && target_hub_id.is_none() {
                target_hub_id = bus
                    .as_ref()
                    .ok()
                    .and_then(|bus| bus.linked_id_if_changed(old_hub_id))
                    .map(str::to_owned);
            }
            Some((bus, registry))
        } else {
            None
        };
        samples.push(sample);
    }

    // The roster selects the hub computer even when the bus cannot report a
    // listener ID. Only a move signal makes that selection a move target.
    let moving = context != ProgressContext::Status
        || samples.iter().flatten().any(|(bus, registry)| {
            bus.as_ref().is_ok_and(|bus| bus.state == BusState::Moving)
                || (target.is_some() && registry.as_ref().is_ok_and(RegistryStatus::shows_move))
        });
    let settled_hub = target.filter(|_| !moving);
    let hub_name = target
        .and_then(|id| roster.computer_by_fingerprint(id))
        .and_then(|computer| computer.name.as_deref());
    let view = if let Some(hub_fingerprint) = settled_hub {
        progress.hub_fingerprint = Some(hub_fingerprint.to_owned());
        if roster.computers[0]
            .name
            .as_deref()
            .is_none_or(|name| name.trim().is_empty())
        {
            if let Some(name) = local_computer_name() {
                progress.computers[0].name = name;
            }
        }
        SampleView::Settled {
            hub_fingerprint,
            hub_name,
            hub_id: target_hub_id.as_deref(),
        }
    } else {
        progress.new_hub_id = target_hub_id;
        SampleView::Progress {
            new_hub_id: progress.new_hub_id.as_deref(),
            context,
            hub_name,
        }
    };
    for (row, sample) in progress.computers.iter_mut().zip(samples) {
        let no_hub = if row.this_computer {
            roster.hub == Some(Hub::None)
        } else {
            sample
                .as_ref()
                .is_some_and(|(bus, _)| bus.as_ref().is_ok_and(BusStatus::has_no_hub))
        };
        if let Some((bus, registry)) = sample {
            apply_sample(row, view, bus, registry);
        }
        if !moving && matches!(row.state, State::WaitingForNewHub | State::Unknown) {
            row.state = if no_hub { State::NoHub } else { State::Unknown };
        }
        if context == ProgressContext::Status
            && row.this_computer
            && row.state == State::NeedsAttention
        {
            if roster.hub == Some(Hub::ThisComputer) {
                // Fonsos and Projects can stop accepting changes for other reasons too.
                if super::split::needs_review(calls).await {
                    show_split(
                        row,
                        callosum::out_of_sync_with_earlier_state(&row.fingerprint),
                    );
                } else if row.causes.is_some() {
                    row.message = None;
                    row.causes = None;
                }
            } else if row.causes.is_none() && super::split::needs_review(calls).await {
                show_split(row, callosum::out_of_sync(hub_name));
            }
        }
        if context == ProgressContext::Status
            && row.this_computer
            && row.state == State::JoinPending
            && calls.provides(callosum::MODULE, HUB_LEAVE_CAPABILITY).await
        {
            let reason = row.message.as_deref().unwrap_or(row.state.text());
            row.message = Some(format!(
                "{}. To make this computer its own main computer again, run `ck hub join --cancel`.",
                reason.trim_end_matches('.')
            ));
        }
    }
    progress
}

fn show_split(row: &mut ComputerProgress, sentence: String) {
    row.message = Some(sentence);
    row.causes = Some(vec![hub::computer(
        hub::LISTS_PARTED,
        &row.fingerprint,
        row.given_name.as_deref(),
    )
    .to_json_value()]);
}

fn apply_sample(
    row: &mut ComputerProgress,
    view: SampleView<'_>,
    bus: Result<BusStatus, CallFailure>,
    registry: Result<RegistryStatus, CallFailure>,
) {
    if !row.this_computer
        && bus.as_ref().is_err_and(CallFailure::route_unavailable)
        && registry.as_ref().is_err_and(CallFailure::route_unavailable)
    {
        row.state = State::Offline;
        return;
    }
    let bus = bus.ok();
    let registry = registry.ok();
    row.hub_id = bus.as_ref().and_then(BusStatus::id).map(str::to_owned);
    row.entorhinal_state = registry.as_ref().map(|status| status.state);
    if row.entorhinal_state == Some(RegistryState::Fenced) {
        row.state = State::NeedsAttention;
        let hub_id = bus.as_ref().and_then(BusStatus::linked_id);
        if hub_id
            .zip(registry.as_ref())
            .is_some_and(|(hub_id, registry)| registry.is_parted_from(hub_id))
        {
            let hub_name = match view {
                SampleView::Settled { hub_name, .. } | SampleView::Progress { hub_name, .. } => {
                    hub_name
                }
            };
            show_split(row, callosum::out_of_sync(hub_name));
        }
        return;
    }
    if row.entorhinal_state == Some(RegistryState::JoinPending) {
        row.state = State::JoinPending;
        return;
    }
    if row.this_computer {
        row.message = bus.as_ref().and_then(|bus| bus.hub_setup_error.clone());
    }
    let (new_hub_id, context) = match view {
        SampleView::Settled {
            hub_fingerprint,
            hub_name,
            hub_id,
        } => {
            row.state = if row.fingerprint == hub_fingerprint {
                State::IsTheHub
            } else if bus.as_ref().is_some_and(|bus| {
                bus.is_linked() && bus.id().zip(hub_id).is_none_or(|(id, hub_id)| id == hub_id)
            }) {
                State::OnHub
            } else {
                State::Unknown
            };
            // The sentences speak of this computer, so another computer's row
            // keeps the short words.
            if row.this_computer && row.state == State::Unknown {
                let reason = bus.as_ref().and_then(BusStatus::not_connected);
                row.message = reason.map(|reason| reason.sentence(hub_name));
                row.causes = reason.map(|reason| {
                    let definition = if reason == HubUnreachableReason::SignedOut {
                        hub::HUB_SIGNED_OUT
                    } else {
                        hub::HUB_PEER_AWAY
                    };
                    let origin =
                        hub::relayed(bus.as_ref().and_then(|bus| bus.not_connected.as_ref()), BUS);
                    hub::preceded_by(hub::computer(definition, hub_fingerprint, hub_name), origin)
                });
            }
            return;
        }
        SampleView::Progress {
            new_hub_id,
            context,
            ..
        } => (new_hub_id, context),
    };
    if new_hub_id.is_some() && bus.as_ref().and_then(BusStatus::linked_id) == new_hub_id {
        row.state = if registry.is_some_and(|status| {
            status.state == RegistryState::Installed
                && status.installed_hub_id.as_deref() == new_hub_id
        }) {
            State::Done
        } else {
            State::SendingData
        };
    } else if context != ProgressContext::Move
        && new_hub_id.is_none()
        && bus.as_ref().is_some_and(BusStatus::is_linked)
        && row.entorhinal_state == Some(RegistryState::Installed)
    {
        // The bus can confirm a live link without returning a hub ID.
        row.state = State::OnHub;
    }
}
