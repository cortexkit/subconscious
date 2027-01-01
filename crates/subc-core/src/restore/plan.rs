use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use cortexkit_restore::{
    answer::MAX_NAMED,
    manifest::{How, RestoreMember},
    plan::{left_out_code, LeftOut, LostHere, Plan, PlanModule, PlanSettings, SpaceRow},
    run::HereReply,
    What,
};
use serde_json::{json, Value};
use subc_control::restore::RestoreSourceReply;

use super::{
    backup::{Entry, Inventory},
    Refusal,
};

pub(super) struct Installed {
    pub program: PathBuf,
    pub data: Option<PathBuf>,
    pub live: bool,
    pub release: Option<Release>,
}

pub(super) struct Release {
    pub version: String,
    pub executable_sha256: Option<String>,
    pub declaration: Result<Option<RestoreMember>, ()>,
    pub formats: BTreeMap<String, u64>,
}

pub(super) trait Host {
    fn is_listed(&self, installed: &Installed, release: &Release) -> bool;
    async fn here(
        &self,
        module: &str,
        installed: &Installed,
        how: How,
        since_ms: Option<u64>,
    ) -> Result<HereReply, Refusal>;
    fn data_disk(&self, installed: &Installed) -> Result<Disk, Refusal>;
    fn download_disk(&self) -> Result<Disk, Refusal>;
    fn settings(
        &self,
        inventory: &Inventory,
        declarations: &BTreeMap<&str, &RestoreMember>,
    ) -> Option<PlanSettings>;
}

#[derive(Clone, Debug)]
pub(super) struct Disk {
    pub id: u64,
    pub label: String,
    pub free_bytes: u64,
}

struct Candidate<'a> {
    row: PlanModule,
    entries: Vec<&'a Entry>,
    installed: &'a Installed,
    declaration: &'a RestoreMember,
    disk: Option<Disk>,
}

/// The installed release doesn't say how this part comes back.
pub(super) const NOT_DECLARED: &str = "restore_not_declared";

const NO_RECOVERY_KEY: &str = "This backup has no recovery key, so your saved sign-ins and keys can't be brought back, nor chats that ran on Model Runner. You sign in again afterwards. Everything else comes back.";

#[derive(Debug)]
pub(super) struct Preview {
    pub plan: Plan,
    pub unknown: BTreeSet<String>,
}

impl Preview {
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, Refusal> {
        let invalid = || {
            Refusal::new(
                "plan_invalid",
                "CortexKit could not make a restore plan for this backup. Check for an update.",
            )
        };
        self.plan.canonical_bytes().map_err(|_| invalid())
    }
}

pub(super) async fn build(
    host: &impl Host,
    machine_id: &str,
    source: RestoreSourceReply,
    inventory: &Inventory,
    installed: &BTreeMap<String, Installed>,
) -> Result<Preview, Refusal> {
    let mut plan = Plan::default();
    plan.this_computer = source.this_computer;
    plan.lost = source.lost;
    plan.here.machine_id = machine_id.into();
    plan.joined = source.joined;
    plan.backup = inventory.backup.clone();
    let mut entries: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
    for row in &inventory.entries {
        entries.entry(&row.module).or_default().push(row);
    }
    for rows in entries.values_mut() {
        rows.sort_by(|a, b| a.id.cmp(&b.id));
    }

    let mut candidates = BTreeMap::new();
    let mut updates = Vec::new();
    for (module, rows) in entries {
        let vault_without_recovery = module == "claustrum"
            && rows.iter().any(|entry| entry.id == "claustrum/store")
            && !rows.iter().any(|entry| entry.id == "claustrum/recovery");
        let Some(installed) = installed.get(module) else {
            omit(&mut plan, module, left_out_code::NOT_INSTALLED);
            continue;
        };
        let Some(release) = &installed.release else {
            omit(&mut plan, module, left_out_code::OTHER_MAKER);
            continue;
        };
        let declaration = match &release.declaration {
            Ok(Some(declaration)) => declaration,
            Ok(None) => {
                omit(&mut plan, module, NOT_DECLARED);
                continue;
            }
            Err(()) => {
                omit(&mut plan, module, "restore_declaration_invalid");
                continue;
            }
        };
        let how = if plan.joined {
            declaration.how_joined.unwrap_or(declaration.how)
        } else {
            declaration.how
        };
        if how == How::Nothing {
            omit(&mut plan, module, "restore_not_needed");
            continue;
        }
        let before_filter = rows.len();
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|entry| source.this_computer || !declaration.entries.contains_key(&entry.id))
            .collect();
        if rows.len() != before_filter {
            omit(&mut plan, module, left_out_code::THIS_COMPUTER_ONLY);
        }
        if rows.is_empty() {
            continue;
        }
        if !host.is_listed(installed, release) || rows.iter().any(|entry| newer(entry, release)) {
            updates.push(module);
            continue;
        }
        let mut row = PlanModule {
            module: module.into(),
            version: release.version.clone(),
            how,
            after: declaration.after.clone(),
            replaces: declaration.replaces,
            entries: rows.iter().map(|row| row.id.clone()).collect(),
            comes_back: rows
                .iter()
                .flat_map(|row| row.comes_back.iter().cloned())
                .collect(),
            ..PlanModule::default()
        };
        if !declaration.aside.is_empty() {
            row.extra.insert("aside".into(), json!(declaration.aside));
        }
        if vault_without_recovery {
            row.extra.insert(
                "warning".into(),
                json!({"code": "no_recovery_key", "sentence": NO_RECOVERY_KEY}),
            );
        }
        candidates.insert(
            module,
            Candidate {
                row,
                entries: rows,
                installed,
                declaration,
                disk: None,
            },
        );
    }
    if !updates.is_empty() {
        let mut error = Refusal::new("update_first", "Some parts of CortexKit need an update before they can use this backup. Update CortexKit first.");
        error.values.insert("modules".into(), json!(updates));
        return Err(error);
    }
    let download_disk = if candidates.is_empty() {
        None
    } else {
        Some(host.download_disk()?)
    };
    if let Some(download_disk) = download_disk.as_ref() {
        let mut elsewhere = Vec::new();
        for (&module, candidate) in &mut candidates {
            let disk = host.data_disk(candidate.installed);
            if candidate.row.how == How::Running {
                candidate.disk = disk.ok();
                continue;
            }
            let disk = disk?;
            if disk.id != download_disk.id {
                omit(&mut plan, module, "data_on_other_disk");
                elsewhere.push(module);
            } else {
                candidate.disk = Some(disk);
            }
        }
        for module in elsewhere {
            candidates.remove(module);
        }
    }
    // A backup of this same computer takes away what began after it. The parts' clocks and
    // the backup's differ a little, so they also name what began in the hour before.
    let since_ms = plan
        .this_computer
        .then(|| plan.backup.made_at_ms.saturating_sub(60 * 60 * 1000));
    let mut unknown = BTreeSet::new();
    let mut fonsos = BTreeSet::new();
    for module in order(&mut plan, &candidates) {
        let candidate = candidates
            .get_mut(module)
            .expect("ordered candidate exists");
        let bytes = sum(candidate.entries.iter().map(|row| row.download_bytes))?;
        if bytes.unknown {
            unknown.insert(module.to_owned());
        }
        candidate.row.bytes = (!bytes.unknown).then_some(bytes.known);
        candidate.row.lost_here = loss(
            host.here(module, candidate.installed, candidate.row.how, since_ms)
                .await?,
            module,
        )?;
        for row in candidate
            .row
            .lost_here
            .iter()
            .filter(|row| row.what.as_str() == What::FONSOS)
        {
            fonsos.extend(row.ids.iter().cloned());
        }
        if fonsos.len() > MAX_NAMED {
            return Err(too_many_fonsos());
        }
        if !candidate.declaration.secrets.is_empty() {
            plan.secrets
                .insert(module.into(), candidate.declaration.secrets.clone());
        }
        plan.modules.push(candidate.row.clone());
    }
    let declarations = plan
        .modules
        .iter()
        .map(|row| {
            (
                row.module.as_str(),
                candidates[row.module.as_str()].declaration,
            )
        })
        .collect();
    plan.settings = host.settings(inventory, &declarations);
    plan.space = room(download_disk, inventory, &plan, &candidates, &mut unknown)?;
    // Validate the same bytes the service will ask the person to confirm.
    let preview = Preview { plan, unknown };
    preview.canonical_bytes()?;
    Ok(preview)
}

fn omit(plan: &mut Plan, module: &str, code: &str) {
    plan.left_out.push(LeftOut {
        module: module.into(),
        code: code.into(),
        ..LeftOut::default()
    });
}

fn newer(entry: &Entry, release: &Release) -> bool {
    let version = entry
        .version
        .as_deref()
        .and_then(|v| semver::Version::parse(v).ok());
    let installed = semver::Version::parse(&release.version).ok();
    version
        .zip(installed)
        .is_some_and(|(version, installed)| version.cmp_precedence(&installed).is_gt())
        || entry.formats.iter().flatten().any(|(name, number)| {
            release
                .formats
                .get(name)
                .is_some_and(|installed| number > installed)
        })
}

fn order<'a>(plan: &mut Plan, candidates: &BTreeMap<&'a str, Candidate<'_>>) -> Vec<&'a str> {
    fn reaches<'a>(
        start: &str,
        at: &'a str,
        rows: &BTreeMap<&'a str, Candidate<'_>>,
        seen: &mut BTreeSet<&'a str>,
    ) -> bool {
        rows.get(at).is_some_and(|row| {
            seen.insert(at)
                && row.row.after.iter().any(|after| {
                    after == start
                        || rows
                            .get_key_value(after.as_str())
                            .is_some_and(|(dependency, _)| reaches(start, dependency, rows, seen))
                })
        })
    }
    let mut pending = BTreeSet::new();
    for &module in candidates.keys() {
        if reaches(module, module, candidates, &mut BTreeSet::new()) {
            omit(plan, module, "restore_dependency_cycle");
        } else {
            pending.insert(module);
        }
    }
    let mut ordered = Vec::new();
    while let Some(module) = pending.iter().copied().find(|module| {
        candidates[module]
            .row
            .after
            .iter()
            .all(|after| !pending.contains(after.as_str()))
    }) {
        pending.remove(module);
        ordered.push(module);
    }
    ordered
}

pub(super) fn loss(reply: HereReply, module: &str) -> Result<Vec<LostHere>, Refusal> {
    if let Some(refused) = reply.refused {
        return Err(Refusal {
            values: refused.values,
            ..here_refusal(module, Some(&refused.code))
                .with_causes_from(Some(&json!({"causes":reply.extra.get("causes")})))
                .with_part_sentence(reply.extra.get("sentence").and_then(Value::as_str))
        });
    }
    let mut fonsos = BTreeSet::new();
    let mut lost = Vec::new();
    for row in reply.here_now {
        if row.what.as_str() == What::UNREADABLE {
            lost.push(LostHere::unreadable_store());
            continue;
        }
        let Some(ids) = &row.ids else { continue };
        let count = row.count.unwrap_or(ids.len() as u64);
        if row.what.as_str() == What::FONSOS {
            fonsos.extend(ids.iter().cloned());
            if count > MAX_NAMED as u64 || fonsos.len() > MAX_NAMED {
                return Err(too_many_fonsos().in_module(module));
            }
            if !ids.is_empty() && row.names.is_none() {
                return Err(Refusal::new("here_unreadable", "CortexKit could not read the names of the Fonsos that would be deleted. Nothing has changed.").in_module(module));
            }
        }
        lost.push(LostHere::try_from(row).map_err(|_| Refusal::new("here_unreadable", "CortexKit could not verify the full list of what would be deleted. Nothing has changed.").in_module(module))?);
    }
    Ok(lost)
}

pub(super) fn here_refusal(module: &str, code: Option<&str>) -> Refusal {
    const WHY: &str =
        "CortexKit could not check what would be lost on this computer. Nothing has changed.";
    match code.filter(|code| cortexkit_restore::answer::valid_code(code)) {
        Some(code) => Refusal::from_module(code, WHY, module),
        None => Refusal::new("here_unreadable", WHY).in_module(module),
    }
}

fn too_many_fonsos() -> Refusal {
    Refusal::new("too_many_fonsos", "More than 200 Fonsos on this computer would be deleted, too many to show one by one. Move or delete them first.")
}

fn unknown_space() -> Refusal {
    Refusal::new(
        "space_unknown",
        "CortexKit could not check how much room this backup needs. Nothing has changed.",
    )
}

#[derive(Default)]
struct Bytes {
    known: u64,
    unknown: bool,
}

impl Bytes {
    fn record(&mut self, bytes: Option<u64>) -> Result<(), Refusal> {
        match bytes {
            Some(bytes) => self.known = self.known.checked_add(bytes).ok_or_else(unknown_space)?,
            None => self.unknown = true,
        }
        Ok(())
    }
}

fn sum(mut rows: impl Iterator<Item = Option<u64>>) -> Result<Bytes, Refusal> {
    rows.try_fold(Bytes::default(), |mut total, bytes| {
        total.record(bytes)?;
        Ok(total)
    })
}

/// What each disk needs: the download, and every copy that is made of it. Both
/// stay until long after the restore. What was here before is only renamed on its
/// own disk, which needs no room.
fn room(
    downloads: Option<Disk>,
    inventory: &Inventory,
    plan: &Plan,
    candidates: &BTreeMap<&str, Candidate<'_>>,
    unknown: &mut BTreeSet<String>,
) -> Result<Vec<SpaceRow>, Refusal> {
    if plan.modules.is_empty() {
        return Ok(Vec::new());
    }
    let downloads = downloads.ok_or_else(unknown_space)?;
    // The total is a union of encrypted objects, not a sum of entry sizes.
    let mut bytes = Bytes::default();
    bytes.record(inventory.download_bytes)?;
    let mut disks = BTreeMap::from([(downloads.id, (downloads, bytes))]);
    for row in &plan.modules {
        let candidate = &candidates[row.module.as_str()];
        if row.how != How::Copy && !candidate.declaration.copies {
            continue;
        }
        let copy = sum(candidate.entries.iter().map(|row| row.disk_bytes))?;
        if copy.unknown {
            unknown.insert(row.module.clone());
        }
        let Some(disk) = &candidate.disk else {
            continue;
        };
        let (measured, bytes) = disks
            .entry(disk.id)
            .or_insert_with(|| (disk.clone(), Bytes::default()));
        measured.free_bytes = measured.free_bytes.min(disk.free_bytes);
        bytes.record(Some(copy.known))?;
        bytes.unknown |= copy.unknown;
    }
    let row = |(disk, bytes): (Disk, Bytes)| {
        if bytes.known > disk.free_bytes {
            let mut error = Refusal::new(
                "no_room",
                "There isn't enough room to bring back this backup. Free up space and try again.",
            );
            error.values = BTreeMap::<String, Value>::from([
                ("needed_bytes".into(), json!(bytes.known)),
                ("free_bytes".into(), json!(disk.free_bytes)),
            ]);
            return Err(error);
        }
        Ok(SpaceRow {
            disk: disk.label,
            needed_bytes: bytes.known,
            free_bytes: disk.free_bytes,
            at_least: bytes.unknown.then_some(true),
            ..SpaceRow::default()
        })
    };
    disks.into_values().map(row).collect()
}
