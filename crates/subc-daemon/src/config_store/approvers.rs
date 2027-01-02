use std::collections::BTreeMap;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_approval_statement::{ApprovalKey, KeyKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subc_control::approver::{
    self as client, ApproverDevice, ApproverList, ApproverOp, ApproverRow,
};
use subc_protocol::approver::{
    self, ApproverAlg, ApproverKey, ApproverKind, ApproverPairing, EndWhat, ListedKey, ListedState,
    PlaceRequest, ReadReply, TakeOverReply, TakeOverRequest, TakeOverResult, TakenOverNotice,
};

use super::{wall_time_ms, ConfigStore};

/// How long a list counts as that of a new computer, and how long a place stays open.
const FIRST_KEY_WINDOW_MS: u64 = 24 * 60 * 60 * 1_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approvers {
    pub(crate) computer: String,
    taken_over_ms: u64,
    /// Since the first take-over, which brought no key, no key of this list could ever
    /// approve, a person took none away, and no place was opened. The first of these ends it
    /// for good, also if the key itself goes later. It says so positively because a service
    /// that doesn't know this member drops it when it writes the record: the computer then
    /// no longer counts as new.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    untouched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notice: Option<TakenOverNotice>,
    pairings: BTreeMap<String, Pairing>,
    pub(crate) keys: BTreeMap<String, Key>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Pairing {
    confirmed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_key_open_until_ms: Option<u64>,
    may_add: Vec<String>,
    /// Until when this device can bring the key of one app that it vouches for. The app's key
    /// closes the place. A service that doesn't know this member drops it, and the place is
    /// closed then, too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    app_open_until_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Key {
    pub(crate) kind: ApproverKind,
    alg: ApproverAlg,
    public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) device_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pairing_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    // Two offers in the same millisecond can still be different enrollments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enrollment: Option<String>,
    since_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allowed_ms: Option<u64>,
    /// When a person took the key off the list. Its state is `Waits` then: a service that
    /// doesn't know this member must not let it approve either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) removed_ms: Option<u64>,
    origin: Origin,
    pub(crate) state: ListedState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    TakenOver,
    Pairing,
    Question,
    Enrollment,
}

pub(crate) type Refusal = &'static str;

pub(crate) fn valid_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn valid_pairing(device_key: &str, may_add: &[String]) -> bool {
    valid_fingerprint(device_key) && may_add.iter().all(|kind| valid_label(kind))
}

pub(crate) fn valid_label(value: &str) -> bool {
    short_plain_text(value, approver::NAME_MAX_BYTES)
}

fn short_plain_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

fn short_name(name: &str) -> Option<String> {
    let mut plain: String = name.chars().filter(|ch| !ch.is_control()).collect();
    plain.truncate(plain.floor_char_boundary(approver::NAME_MAX_BYTES.min(plain.len())));
    let plain = plain.trim();
    (!plain.is_empty()).then(|| plain.to_owned())
}

fn new_id() -> Result<String, Refusal> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| approver::STORE_UNAVAILABLE)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

impl Key {
    /// Changes when a removed key is allowed again, even if its public key is unchanged.
    pub(crate) fn approval_epoch(&self) -> (u64, Option<&str>) {
        (
            self.allowed_ms.unwrap_or(self.since_ms),
            self.enrollment.as_deref(),
        )
    }

    pub(crate) fn parse(&self) -> Option<ApprovalKey> {
        let bytes = URL_SAFE_NO_PAD.decode(&self.public_key).ok()?;
        let parsed = ApprovalKey::parse(&bytes)?;
        match (self.alg, parsed.kind()) {
            (ApproverAlg::P256, KeyKind::P256) => Some(parsed),
            (ApproverAlg::Rsa2048, KeyKind::Rsa2048) if self.kind != ApproverKind::Phone => {
                Some(parsed)
            }
            _ => None,
        }
    }

    fn new(device: ApproverKey, since_ms: u64, origin: Origin) -> Result<(String, Self), Refusal> {
        match device.kind {
            ApproverKind::Phone | ApproverKind::PairedDesktop
                if device.device_key.as_deref().is_some_and(valid_fingerprint)
                    && device
                        .pairing_id
                        .as_deref()
                        .is_some_and(|id| short_plain_text(id, approver::PAIRING_ID_MAX_BYTES)) => {
            }
            ApproverKind::Local | ApproverKind::Vault
                if device.device_key.is_none() && device.pairing_id.is_none() => {}
            _ => return Err(approver::KEY_INVALID),
        }
        let key = Self {
            kind: device.kind,
            alg: device.alg,
            public_key: device.public_key,
            device_key: device.device_key,
            pairing_id: device.pairing_id,
            name: device.name.as_deref().and_then(short_name),
            enrollment: if origin == Origin::Enrollment {
                Some(new_id()?)
            } else {
                None
            },
            since_ms,
            allowed_ms: None,
            removed_ms: None,
            origin,
            state: if origin == Origin::TakenOver && device.kind != ApproverKind::Vault {
                ListedState::Taken
            } else {
                ListedState::Waits
            },
        };
        let parsed = key.parse().ok_or(approver::KEY_INVALID)?;
        Ok((parsed.fingerprint(), key))
    }

    fn listed(&self, fingerprint: String) -> ListedKey {
        let mut key = ListedKey::new(fingerprint, self.kind, self.listed_state());
        key.device_key.clone_from(&self.device_key);
        key.pairing_id.clone_from(&self.pairing_id);
        key.removed = self.removed_ms.is_some();
        key
    }

    fn remove(&mut self, now_ms: u64) {
        let since_ms = self.approval_epoch().0;
        self.state = ListedState::Waits;
        self.allowed_ms = None;
        self.removed_ms.get_or_insert(now_ms.max(since_ms));
    }

    /// The key of this entry could approve after a yes to it.
    fn only_waits(&self) -> bool {
        self.state == ListedState::Waits
            && self.removed_ms.is_none()
            && self.kind != ApproverKind::Vault
    }

    /// A key that has been waiting gets a place that a person's yes or a new computer opened.
    fn take_place(&mut self, now_ms: u64) {
        self.state = ListedState::Taken;
        self.origin = Origin::Pairing;
        self.allowed_ms = Some(now_ms.max(self.since_ms));
    }

    fn listed_state(&self) -> ListedState {
        // Earlier stores may have marked a vault key taken during take-over.
        if self.kind == ApproverKind::Vault {
            ListedState::Waits
        } else {
            self.state
        }
    }

    pub(crate) fn matches_taken(&self, taken: &Self) -> bool {
        self.matches_taken_by(Origin::Question, taken)
    }

    fn matches_taken_by(&self, origin: Origin, taken: &Self) -> bool {
        let mut expected = self.clone();
        expected.state = ListedState::Taken;
        expected.origin = origin;
        expected.allowed_ms = taken.allowed_ms;
        expected.removed_ms = None;
        expected == *taken
    }

    fn client_row(&self, fingerprint: &str, computer: &str) -> ApproverRow {
        let taken = self.listed_state() == ListedState::Taken;
        let kind = match self.kind {
            ApproverKind::Phone => "phone",
            ApproverKind::PairedDesktop | ApproverKind::Local => "computer",
            ApproverKind::Vault => "vault",
            _ => "unknown",
        };
        let device = self.device_key.as_deref().unwrap_or(computer);
        ApproverRow {
            id: fingerprint.to_owned(),
            device: ApproverDevice {
                id: device_fingerprint(Some(device)).unwrap_or_else(|| fingerprint.to_owned()),
                name: self.name.clone(),
                kind: Some(kind.into()),
            },
            state: match (taken, self.removed_ms) {
                (true, _) => "taken",
                (false, None) => "waiting",
                (false, Some(_)) => "removed",
            }
            .into(),
            this_computer: self.kind == ApproverKind::Local,
            since_ms: if taken && (self.origin == Origin::Question || self.allowed_ms.is_some()) {
                self.allowed_ms
            } else {
                self.removed_ms.or(Some(self.since_ms))
            },
            last_used_ms: None,
        }
    }
}

pub(crate) fn device_fingerprint(static_key: Option<&str>) -> Option<String> {
    let static_key = static_key.filter(|key| valid_fingerprint(key))?;
    let bytes = hex::decode(static_key).ok()?;
    // Paired routes use the first sixteen hash bytes of the static key, not
    // the fingerprint of the separate key that signs an approval.
    Some(subc_config::raw_digest(&bytes).as_str()[7..39].to_owned())
}

#[derive(Clone)]
pub(crate) struct WaitingKey {
    pub(crate) computer: String,
    pub(crate) fingerprint: String,
    pub(crate) key: Key,
}

pub(crate) struct ClientDecision {
    pub(crate) list: ApproverList,
    pub(crate) waiting: Option<WaitingKey>,
    pub(crate) changed: Option<String>,
}

impl WaitingKey {
    pub(crate) fn identity(&self) -> (String, String, Option<String>) {
        (
            self.computer.clone(),
            self.fingerprint.clone(),
            self.key.enrollment.clone(),
        )
    }
    /// The key that a proof came from. A removed key asks nobody by itself.
    pub(crate) fn new(list: &Approvers, fingerprint: &str) -> Option<Self> {
        Self::to_allow(list, fingerprint).filter(|waiting| waiting.key.removed_ms.is_none())
    }

    fn to_allow(list: &Approvers, fingerprint: &str) -> Option<Self> {
        let key = list.keys.get(fingerprint)?;
        (key.state == ListedState::Waits && key.kind != ApproverKind::Vault).then(|| Self {
            computer: list.computer.clone(),
            fingerprint: fingerprint.to_owned(),
            key: key.clone(),
        })
    }

    pub(crate) fn current<'a>(&self, list: &'a Approvers) -> Option<&'a Key> {
        (list.computer == self.computer)
            .then(|| list.keys.get(&self.fingerprint))
            .flatten()
    }
}

impl Approvers {
    pub(crate) fn counts(&self) -> subc_control::config::ConfigApprovers {
        let taken = self
            .keys
            .values()
            .filter(|key| key.listed_state() == ListedState::Taken)
            .count();
        let removed = self
            .keys
            .values()
            .filter(|key| key.removed_ms.is_some())
            .count();
        subc_control::config::ConfigApprovers::new(taken, self.keys.len() - taken - removed)
    }

    fn new(request: TakeOverRequest, now_ms: u64) -> Result<Self, Refusal> {
        if request.devices.len() > approver::KEYS_MAX {
            return Err(approver::LIST_FULL);
        }
        let mut keys = BTreeMap::new();
        let mut names = Vec::new();
        for device in request.devices {
            let (fingerprint, key) = Key::new(device, now_ms, Origin::TakenOver)?;
            if key.state == ListedState::Taken {
                names.extend(key.name.clone());
            }
            if keys.insert(fingerprint, key).is_some() {
                return Err(approver::KEY_INVALID);
            }
        }
        let notice = if names.is_empty() {
            None
        } else {
            Some(TakenOverNotice::new(new_id()?, names))
        };
        Ok(Self {
            computer: request.computer,
            taken_over_ms: now_ms,
            untouched: keys.is_empty(),
            notice,
            pairings: BTreeMap::new(),
            keys,
        })
    }

    fn reply(&self, result: TakeOverResult, now_ms: u64) -> TakeOverReply {
        let (keys, open_devices) = self.view(now_ms);
        TakeOverReply::new(result, keys, open_devices, self.notice.clone())
    }

    fn view(&self, now_ms: u64) -> (Vec<ListedKey>, Vec<String>) {
        (
            self.keys
                .iter()
                .map(|(id, key)| key.listed(id.clone()))
                .collect(),
            self.pairings
                .iter()
                .filter(|(_, pairing)| pairing.is_open(pairing.first_key_open_until_ms, now_ms))
                .map(|(id, _)| id.clone())
                .collect(),
        )
    }

    /// Look at the list after each change, because a key can be gone again after the next one.
    fn note_first_use(&mut self) {
        self.untouched &= self.pairings.is_empty()
            && self
                .keys
                .values()
                .all(|key| key.state == ListedState::Waits && key.removed_ms.is_none());
    }

    fn is_new_computer(&self, now_ms: u64) -> bool {
        self.untouched
            && now_ms
                .checked_sub(self.taken_over_ms)
                .is_some_and(|age| age <= FIRST_KEY_WINDOW_MS)
    }

    /// Open the place for a device's first key, or give it to the key that waits already.
    /// `confirmed` is a person's yes at this computer. Returns whether the place was used or
    /// opened; the yes is over then.
    fn place(
        &mut self,
        place: PlaceRequest,
        confirmed: bool,
        now_ms: u64,
    ) -> Result<bool, Refusal> {
        if !confirmed && !self.is_new_computer(now_ms) {
            return Err(approver::NOT_CONFIRMED);
        }
        let device = place.device_key;
        let mut own = self
            .keys
            .values_mut()
            .filter(|key| key.device_key.as_ref() == Some(&device));
        let is_first = match (own.next(), own.next()) {
            (None, _) => true,
            (Some(key), None) if key.kind.is_paired_device() && key.only_waits() => {
                key.take_place(now_ms);
                false
            }
            // A key that can approve already needs no place, and one that a person took away
            // comes back only by a question that names it.
            _ => return Ok(false),
        };
        self.pairings
            .insert(device, Pairing::new(is_first, place.may_add, now_ms));
        Ok(true)
    }

    fn confirm_pairing(&mut self, pairing: ApproverPairing, now_ms: u64) {
        let device = pairing.device_key;
        // The person wants this device again, so what was taken away before is over.
        self.keys
            .retain(|_, key| key.removed_ms.is_none() || key.device_key.as_ref() != Some(&device));
        let is_first = !self
            .keys
            .values()
            .any(|key| key.device_key.as_ref() == Some(&device));
        self.pairings
            .insert(device, Pairing::new(is_first, pairing.may_add, now_ms));
    }

    /// Whether the computer `added_by` can bring this key of an app. Closes the place if so.
    fn use_app_place(
        pairings: &mut BTreeMap<String, Pairing>,
        key: &Key,
        added_by: Option<&String>,
        now_ms: u64,
    ) -> bool {
        let Some(adder) = added_by else {
            return false;
        };
        if key.kind != ApproverKind::PairedDesktop || key.device_key.as_ref() == Some(adder) {
            return false;
        }
        let Some(pairing) = pairings.get_mut(adder) else {
            return false;
        };
        let open = pairing.is_open(pairing.app_open_until_ms, now_ms);
        if open {
            pairing.app_open_until_ms = None;
        }
        open
    }

    fn offer(
        &mut self,
        device: ApproverKey,
        added_by: Option<&String>,
        own_key_confirmed: impl FnOnce(&str) -> bool,
        now_ms: u64,
    ) -> Result<ListedState, Refusal> {
        if added_by.is_some_and(|adder| !valid_fingerprint(adder)) {
            return Err(approver::KEY_INVALID);
        }
        let (fingerprint, mut key) = Key::new(device, now_ms, Origin::Enrollment)?;
        // Another device can't bring back what a person took away here.
        let added_by = added_by.filter(|_| {
            !self
                .keys
                .values()
                .any(|known| known.removed_ms.is_some() && known.device_key == key.device_key)
        });
        if self
            .keys
            .get(&fingerprint)
            .is_some_and(|known| known.removed_ms.is_some())
        {
            self.keys.remove(&fingerprint);
        } else if let Some(known) = self.keys.get_mut(&fingerprint) {
            // A take-over can have named a key local that the vault holds. The
            // registration knows better, but only towards less authority.
            if known.kind == ApproverKind::Local && key.kind == ApproverKind::Vault {
                known.kind = ApproverKind::Vault;
                known.state = ListedState::Waits;
            }
            // The place counts for the entry in the list, not for what the offer says of it.
            if known.only_waits()
                && (known.kind, &known.device_key, &known.pairing_id)
                    == (key.kind, &key.device_key, &key.pairing_id)
                && Self::use_app_place(&mut self.pairings, known, added_by, now_ms)
            {
                known.take_place(now_ms);
            }
            return Ok(known.listed_state());
        }
        if self.keys.len() >= approver::KEYS_MAX {
            let oldest = self
                .keys
                .iter()
                .filter_map(|(id, key)| Some((key.removed_ms?, id.clone())))
                .min();
            let (_, oldest) = oldest.ok_or(approver::LIST_FULL)?;
            self.keys.remove(&oldest);
        }
        if key.kind == ApproverKind::Local && own_key_confirmed(&fingerprint) {
            key.state = ListedState::Taken;
            key.origin = Origin::Question;
            key.allowed_ms = Some(now_ms);
        } else if let Some(device) = &key.device_key {
            if !self
                .keys
                .values()
                .any(|key| key.device_key.as_ref() == Some(device))
            {
                if let Some(pairing) = self.pairings.get_mut(device) {
                    if pairing.is_open(pairing.first_key_open_until_ms, now_ms) {
                        pairing.first_key_open_until_ms = None;
                        key.state = ListedState::Taken;
                        key.origin = Origin::Pairing;
                    }
                }
            }
            if key.state == ListedState::Waits
                && Self::use_app_place(&mut self.pairings, &key, added_by, now_ms)
            {
                key.state = ListedState::Taken;
                key.origin = Origin::Pairing;
            }
        }
        let state = key.state;
        self.keys.insert(fingerprint, key);
        Ok(state)
    }

    /// What a person takes away stays in the list, so that they can give it back. A key in
    /// the vault can never approve, so nothing is kept of it.
    fn take_off(&mut self, fingerprint: &str, now_ms: u64) {
        // A device that the person doesn't want here can't bring an app either.
        if let Some(pairing) = self
            .keys
            .get(fingerprint)
            .and_then(|key| self.pairings.get_mut(key.device_key.as_ref()?))
        {
            pairing.app_open_until_ms = None;
        }
        match self.keys.get_mut(fingerprint) {
            Some(key) if key.kind != ApproverKind::Vault => key.remove(now_ms),
            _ => {
                self.keys.remove(fingerprint);
            }
        }
    }

    fn end(&mut self, what: EndWhat) -> Result<u32, Refusal> {
        let before = self.keys.len();
        match what {
            EndWhat::DeviceKey(device) if valid_fingerprint(&device) => {
                self.pairings.remove(&device);
                self.keys
                    .retain(|_, key| key.device_key.as_ref() != Some(&device));
            }
            EndWhat::Key(key) if valid_fingerprint(&key) => {
                self.keys.remove(&key);
            }
            _ => return Err(approver::KEY_INVALID),
        }
        Ok(u32::try_from(before - self.keys.len()).expect("approver list is bounded"))
    }
}

fn view_revision(keys: &[ListedKey], open_devices: &[String]) -> String {
    // Hash only the ordered lists the module can read, not names or store metadata.
    let bytes = serde_json::to_vec(&(keys, open_devices)).expect("the approval view is JSON");
    format!("{:x}", Sha256::digest(bytes))
}

impl Pairing {
    fn new(is_first: bool, may_add: Vec<String>, now_ms: u64) -> Self {
        let until = now_ms.saturating_add(FIRST_KEY_WINDOW_MS);
        let may_add_app = may_add.iter().any(|kind| kind == approver::MAY_ADD_APP);
        Self {
            confirmed_ms: now_ms,
            first_key_open_until_ms: is_first.then_some(until),
            may_add,
            app_open_until_ms: may_add_app.then_some(until),
        }
    }

    /// Whether one of the two places of this pairing is open, which ends at `until`.
    fn is_open(&self, until: Option<u64>, now_ms: u64) -> bool {
        now_ms >= self.confirmed_ms && until.is_some_and(|until| now_ms < until)
    }
}

impl ConfigStore {
    pub(crate) fn list_approvers(&mut self, op: ApproverOp) -> Result<ApproverList, Refusal> {
        self.delivery_ready()
            .map_err(|_| approver::STORE_UNAVAILABLE)?;
        Ok(client_list(self.envelope.body.approvers.as_ref(), op))
    }

    pub(crate) fn decide_approver(
        &mut self,
        id: &str,
        allow: bool,
        revision: &str,
    ) -> Result<ClientDecision, Refusal> {
        let now = wall_time_ms();
        let (waiting, changed) = self.track_approver_change(now, |store| {
            store.edit_approvers(|list| {
                if client_list(list.as_ref(), ApproverOp::Decide).revision != revision {
                    return Err(client::REVISION_OLD);
                }
                let list = list.as_mut().ok_or(client::ID_UNKNOWN)?;
                let key = list.keys.get(id).ok_or(client::ID_UNKNOWN)?;
                if allow {
                    return match key.listed_state() {
                        ListedState::Taken => Ok(None),
                        _ => WaitingKey::to_allow(list, id)
                            .map(Some)
                            .ok_or(client::CANNOT_ALLOW),
                    };
                }
                if key.kind == ApproverKind::Local {
                    return Err(client::LOCAL_REQUIRED);
                }
                list.take_off(id, now);
                Ok(None)
            })
        })?;
        Ok(ClientDecision {
            list: client_list(self.envelope.body.approvers.as_ref(), ApproverOp::Decide),
            waiting,
            changed,
        })
    }

    pub(crate) fn read_approver_view(&mut self, now_ms: u64) -> Result<ReadReply, Refusal> {
        self.delivery_ready()
            .map_err(|_| approver::STORE_UNAVAILABLE)?;
        let list = self
            .envelope
            .body
            .approvers
            .as_ref()
            .ok_or(approver::STORE_UNAVAILABLE)?;
        let (keys, open_devices) = list.view(now_ms);
        Ok(ReadReply::new(
            view_revision(&keys, &open_devices),
            keys,
            open_devices,
        ))
    }

    /// Track a service-initiated edit. Use the same time for both views so
    /// expiry alone doesn't get attributed to the edit.
    pub(crate) fn track_approver_change<T>(
        &mut self,
        now_ms: u64,
        edit: impl FnOnce(&mut Self) -> Result<T, Refusal>,
    ) -> Result<(T, Option<String>), Refusal> {
        let view = |store: &Self| {
            store
                .envelope
                .body
                .approvers
                .as_ref()
                .map(|list| list.view(now_ms))
        };
        let before = view(self);
        let result = edit(self)?;
        let after = view(self);
        let revision = if before == after {
            None
        } else {
            after.map(|(keys, open_devices)| view_revision(&keys, &open_devices))
        };
        Ok((result, revision))
    }

    /// Edit the list independently of settings generations, and report the
    /// result only after publication and any required anchor update.
    fn edit_approvers<T>(
        &mut self,
        edit: impl FnOnce(&mut Option<Approvers>) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        self.edit_approvers_with_removal("ended", edit)
    }

    fn edit_approvers_with_removal<T>(
        &mut self,
        removal: &'static str,
        edit: impl FnOnce(&mut Option<Approvers>) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        self.delivery_ready()
            .map_err(|_| approver::STORE_UNAVAILABLE)?;
        let previous = self.envelope.body.approvers.clone();
        let mut next = previous.clone();
        let result = edit(&mut next)?;
        if let Some(next) = &mut next {
            next.note_first_use();
        }
        if next != self.envelope.body.approvers {
            self.keep_mode_unless_published(|store| {
                let previous_mode = store.envelope.integrity;
                store.select_stamp_mode()?;
                let mut body = store.envelope.body.clone();
                body.approvers = next;
                store.publish(
                    body,
                    previous_mode != store.envelope.integrity,
                    wall_time_ms(),
                )
            })
            .map_err(|_| approver::STORE_UNAVAILABLE)?;
            if let Some(previous) = &previous {
                let next = self.envelope.body.approvers.as_ref();
                let computer_changed = next.is_none_or(|next| next.computer != previous.computer);
                let removed: Vec<_> = previous
                    .keys
                    .iter()
                    .filter_map(|(id, key)| {
                        let active = |key: &Key| {
                            key.kind.is_paired_device()
                                && key.state == ListedState::Taken
                                && key.removed_ms.is_none()
                        };
                        (active(key)
                            && !next.and_then(|next| next.keys.get(id)).is_some_and(active))
                        .then_some(id.as_str())
                    })
                    .collect();
                if !removed.is_empty() {
                    crate::control::update_consent::remove_approvals(
                        &self.update_consent_file(),
                        computer_changed,
                        &removed,
                    );
                }
            }
            audit_changes(
                previous.as_ref(),
                self.envelope.body.approvers.as_ref(),
                removal,
            );
        }
        Ok(result)
    }

    pub(crate) fn answer_waiting_key(
        &mut self,
        waiting: &WaitingKey,
        allow: bool,
    ) -> Result<bool, Refusal> {
        self.edit_approvers_with_removal("refused", |list| {
            let Some(list) = list.as_mut() else {
                return Ok(false);
            };
            let asked = waiting.current(list);
            // A place can have taken the key while the question was open. A yes changes
            // nothing then, but the person's no still counts.
            let refuses_a_taken_key = !allow
                && asked.is_some_and(|key| waiting.key.matches_taken_by(Origin::Pairing, key));
            if asked != Some(&waiting.key) && !refuses_a_taken_key {
                return Ok(false);
            }
            if allow {
                let key = list
                    .keys
                    .get_mut(&waiting.fingerprint)
                    .expect("entry matched");
                key.state = ListedState::Taken;
                key.origin = Origin::Question;
                key.allowed_ms = Some(
                    wall_time_ms().max(
                        key.removed_ms
                            .map_or(0, |removed| removed.saturating_add(1)),
                    ),
                );
                key.removed_ms = None;
            } else {
                list.take_off(&waiting.fingerprint, wall_time_ms());
            }
            Ok(true)
        })
    }

    /// Which computer identity the list belongs to, if there is a list.
    pub(crate) fn approver_computer(&mut self) -> Result<Option<String>, Refusal> {
        self.delivery_ready()
            .map_err(|_| approver::STORE_UNAVAILABLE)?;
        let list = self.envelope.body.approvers.as_ref();
        Ok(list.map(|list| list.computer.clone()))
    }

    pub(crate) fn reset_approvers(
        &mut self,
        previous: &str,
        replacement: String,
        now_ms: u64,
    ) -> Result<bool, Refusal> {
        self.edit_approvers_with_removal("started_anew", |list| {
            if !list.as_ref().is_some_and(|list| list.computer == previous) {
                return Ok(false);
            }
            let mut anew = Approvers::new(TakeOverRequest::new(replacement, vec![]), now_ms)?;
            // The person was told that nobody can approve here until they allow it again, so
            // this isn't a new computer, whose first device needs no question.
            anew.untouched = false;
            *list = Some(anew);
            Ok(true)
        })
    }

    pub(crate) fn take_over_approvers(
        &mut self,
        body: &[u8],
        now_ms: u64,
    ) -> Result<TakeOverReply, Refusal> {
        #[derive(Deserialize)]
        struct Computer {
            computer: String,
        }
        let Computer { computer } =
            serde_json::from_slice(body).map_err(|_| approver::KEY_INVALID)?;
        if !valid_fingerprint(&computer) {
            return Err(approver::KEY_INVALID);
        }
        self.edit_approvers(|list| {
            if let Some(current) = list {
                if current.computer != computer {
                    return Err(approver::COMPUTER_CHANGED);
                }
                // The old device store is no longer an authority, even for
                // deciding whether this request has valid device rows.
                return Ok(current.reply(TakeOverResult::AlreadyTaken, now_ms));
            }
            let request = serde_json::from_slice(body).map_err(|_| approver::KEY_INVALID)?;
            let current = Approvers::new(request, now_ms)?;
            let reply = current.reply(TakeOverResult::Taken, now_ms);
            *list = Some(current);
            Ok(reply)
        })
    }

    #[cfg(test)]
    pub(crate) fn offer_approver(
        &mut self,
        device: ApproverKey,
        own_key_confirmed: impl FnOnce(&str) -> bool,
        now_ms: u64,
    ) -> Result<ListedState, Refusal> {
        self.offer_approver_added_by(device, None, own_key_confirmed, now_ms)
    }

    /// `added_by` is the static key of the computer that vouches for the app with this key.
    pub(crate) fn offer_approver_added_by(
        &mut self,
        device: ApproverKey,
        added_by: Option<&String>,
        own_key_confirmed: impl FnOnce(&str) -> bool,
        now_ms: u64,
    ) -> Result<ListedState, Refusal> {
        self.edit_approvers(|list| {
            list.as_mut().ok_or(approver::TAKE_OVER_FIRST)?.offer(
                device,
                added_by,
                own_key_confirmed,
                now_ms,
            )
        })
    }

    /// Open the place for the device that adds this computer. `confirmed_for` is the identity
    /// of this computer for which a person said yes. Returns whether that yes is used up.
    pub(crate) fn place_approver(
        &mut self,
        place: PlaceRequest,
        confirmed_for: Option<&str>,
        now_ms: u64,
    ) -> Result<bool, Refusal> {
        if !valid_pairing(&place.device_key, &place.may_add) {
            return Err(approver::KEY_INVALID);
        }
        self.edit_approvers(|list| {
            let list = list.as_mut().ok_or(approver::TAKE_OVER_FIRST)?;
            let confirmed = confirmed_for == Some(list.computer.as_str());
            list.place(place, confirmed, now_ms)
        })
    }

    pub(crate) fn end_approver(&mut self, what: EndWhat) -> Result<u32, Refusal> {
        self.edit_approvers(|list| list.as_mut().ok_or(approver::TAKE_OVER_FIRST)?.end(what))
    }

    pub(crate) fn approver_notice_announced(&mut self, id: &str) -> Result<(), Refusal> {
        if !valid_label(id) {
            return Err(approver::KEY_INVALID);
        }
        self.edit_approvers(|list| {
            if let Some(list) = list {
                if list.notice.as_ref().is_some_and(|notice| notice.id == id) {
                    list.notice = None;
                }
            }
            Ok(())
        })
    }

    pub(crate) fn confirm_approver_pairing(
        &mut self,
        pairing: ApproverPairing,
        now_ms: u64,
    ) -> Result<(), Refusal> {
        self.edit_approvers(|list| {
            list.as_mut()
                .ok_or(approver::STORE_UNAVAILABLE)?
                .confirm_pairing(pairing, now_ms);
            Ok(())
        })
    }
}

fn client_list(list: Option<&Approvers>, op: ApproverOp) -> ApproverList {
    let mut keys = Vec::new();
    let mut enrollments = Vec::new();
    if let Some(list) = list {
        for (fingerprint, key) in &list.keys {
            keys.push(key.client_row(fingerprint, &list.computer));
            enrollments.push(&key.enrollment);
        }
    }
    // A device can offer the same key again. A decision for the old offer must
    // not apply to the new one, even if its visible details are identical.
    let bytes = serde_json::to_vec(&(list.map(|list| &list.computer), &keys, enrollments))
        .expect("the approval list is JSON");
    ApproverList {
        op,
        revision: format!("{:x}", Sha256::digest(bytes)),
        keys,
    }
}

fn audit_changes(previous: Option<&Approvers>, current: Option<&Approvers>, removal: &str) {
    fn record(change: &str, fingerprint: &str, kind: Option<ApproverKind>) {
        tracing::info!(target: "subc_daemon::operator_confirm", change, ?kind,
            key = fingerprint.get(..8), "operator_confirm_audit");
    }
    if let Some(current) = current {
        if removal == "started_anew" || (previous.is_none() && current.keys.is_empty()) {
            record(
                if previous.is_none() {
                    "taken_over"
                } else {
                    removal
                },
                &current.computer,
                None,
            );
        }
        for (fingerprint, key) in &current.keys {
            if previous.and_then(|list| list.keys.get(fingerprint)) != Some(key) {
                let change = match key.origin {
                    _ if key.removed_ms.is_some() => removal,
                    Origin::TakenOver => "taken_over",
                    Origin::Pairing => "taken_with_pairing",
                    Origin::Question => "taken_with_question",
                    Origin::Enrollment => "waiting",
                };
                record(change, fingerprint, Some(key.kind));
            }
        }
        let open = |pairing: &Pairing| {
            let until = pairing.first_key_open_until_ms?;
            Some((pairing.confirmed_ms, until))
        };
        for (device, pairing) in &current.pairings {
            let before = previous.and_then(|list| list.pairings.get(device));
            if open(pairing).is_some() && before.and_then(open) != open(pairing) {
                record("place_opened", device, None);
            }
        }
    }
    if let Some(previous) = previous {
        for (fingerprint, key) in &previous.keys {
            if !current.is_some_and(|list| list.keys.contains_key(fingerprint)) {
                record(
                    if removal == "started_anew" {
                        "ended"
                    } else {
                        removal
                    },
                    fingerprint,
                    Some(key.kind),
                );
            }
        }
    }
}
