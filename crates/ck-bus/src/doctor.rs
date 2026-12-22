mod files;
#[cfg(test)]
mod tests;

use std::{io::Read, path::Path, process::ExitCode};

use cortexkit_bus_naming::federation::BoxId;
use cortexkit_doctor::{
    module::{self, CheckError, FixOutcome, PreflightError},
    Evidence, EvidenceValue, Finding, Fix, PathCategory, Severity,
};

use crate::{
    bootstrap::store::{AccountFile, OwnUsersFile, Store},
    federation::{handoff::production::journal_path, hub::record},
    install::{OPERATOR_JWT_FILE, SERVER_CONF_FILE},
    issuance::high_water::HighWater,
    runtime,
};
use files::Directory;

pub(super) fn run() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    module::run(
        &args,
        |_| check(&runtime::resolve_store_root().map_err(|_| CheckError)?),
        |_| Err(PreflightError::Failed),
        |_| FixOutcome::failed("not_supported", vec![]).expect("valid failure code"),
        include_str!("../doctor-manifest.json"),
    )
}

fn check(root: &Path) -> Result<Vec<Finding>, CheckError> {
    let Some(data) = Directory::data_for_store(root)? else {
        return Ok(vec![not_initialized()]);
    };
    let bus = data.directory(crate::MODULE_ID)?;
    let nats = data.directory("nats")?;
    if bus.is_none() && nats.is_none() {
        return Ok(vec![not_initialized()]);
    }
    let mut findings = Vec::new();
    if let Some(bus) = bus {
        check_records(root, &bus, &mut findings)?;
    }
    let mut missing = Vec::new();
    for (name, leaf) in [
        ("config", SERVER_CONF_FILE),
        ("operator", OPERATOR_JWT_FILE),
    ] {
        let present = match &nats {
            Some(dir) => dir.regular_file(leaf)?,
            None => false,
        };
        if !present {
            missing.push(evidence(name, EvidenceValue::Code(leaf.into())));
        }
    }
    if !missing.is_empty() {
        findings.push(finding(
            "server.files_missing",
            Severity::Error,
            "Files the Message Bus Server needs are missing, so it can't start. Run `ck setup` to put them back.",
            missing,
        ));
    }
    Ok(findings)
}

fn not_initialized() -> Finding {
    finding(
        "state.not_initialized",
        Severity::Info,
        "The Message Bus hasn't started on this computer yet, so there's nothing to check.",
        vec![],
    )
}

fn check_records(
    root: &Path,
    bus: &Directory,
    findings: &mut Vec<Finding>,
) -> Result<(), CheckError> {
    let store = Store::new(root.to_path_buf());
    let bytes = bus.read_record(&store.account_path())?;
    match store.read_account_with(|_| bytes) {
        AccountFile::Damaged { .. } => findings.push(finding(
            "account.record_damaged",
            Severity::Error,
            "The Message Bus can't read its saved account, so it won't start. Send a doctor report before changing the file.",
            vec![],
        )),
        AccountFile::Present(account) => {
            let machine = BoxId::parse(&account.machine_id).map_err(|_| CheckError)?;
            if let Some(queue) = check_queue(bus, &journal_path(&store, &machine))? {
                findings.push(queue);
            }
        }
        AccountFile::Absent => {}
    }

    let high_water = HighWater::new(root);
    let bytes = bus.read_record(high_water.path())?;
    match high_water.count_damaged_entries(|_| bytes) {
        Err(_) => findings.push(finding(
            "access.record_damaged",
            Severity::Error,
            "The Message Bus can't read its record of issued access, so modules can't connect to it. Send a doctor report before changing the file.",
            vec![],
        )),
        Ok(count) if count > 0 => findings.push(finding(
            "access.entries_damaged",
            Severity::Warning,
            "The Message Bus can't read some modules' access records, so those modules can't connect. Send a doctor report before changing the file.",
            vec![evidence("count", EvidenceValue::Count(count as u64))],
        )),
        Ok(_) => {}
    }

    let bytes = bus.read_record(&store.own_users_path())?;
    if let OwnUsersFile::Damaged { path, .. } = store.read_own_users_with(|_| bytes) {
        findings.push(finding(
            "access.past_users_unreadable",
            Severity::Warning,
            "The Message Bus can't read its list of past sign-ins, so an old one may still work. Send a doctor report.",
            vec![file_evidence(&path)?],
        ));
    }

    let bytes = bus.read_record(&store.federation_account_path())?;
    if let AccountFile::Damaged { path, .. } = store.read_federation_account_with(|_| bytes) {
        findings.push(finding(
            "sharing.account_damaged",
            Severity::Error,
            "The Message Bus can't read its account for sharing with your other computers, so messages between them stop. Send a doctor report before changing the file.",
            vec![file_evidence(&path)?],
        ));
    }

    let bytes = bus.read_record(&record::record_path(root))?;
    if let record::RecordFile::Damaged { path, .. } = record::read_with(root, |_| bytes) {
        findings.push(finding(
            "sharing.hub_record_damaged",
            Severity::Warning,
            "The Message Bus can't read its record of the shared hub. If this computer keeps the hub, your computers can't exchange messages. Send a doctor report before changing the file.",
            vec![file_evidence(&path)?],
        ));
    }
    Ok(())
}

fn check_queue(bus: &Directory, path: &Path) -> Result<Option<Finding>, CheckError> {
    let leaf = path.file_name().ok_or(CheckError)?;
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = leaf.to_os_string();
        sidecar.push(suffix);
        if bus.may_exist(&sidecar) {
            return Ok(Some(finding(
                "store.in_use",
                Severity::Info,
                "The Message Bus is using its message queue, so this check skipped it.",
                vec![],
            )));
        }
    }
    let bad_header = match bus.open_file(leaf) {
        Ok(Some(file)) => {
            // Read only the header: SQLite can acquire locks even when opened read-only.
            // An empty file is acceptable to SQLite; a nonempty one needs a full header.
            let mut header = Vec::new();
            file.take(100).read_to_end(&mut header).is_err()
                || (!header.is_empty()
                    && (header.len() != 100 || !header.starts_with(b"SQLite format 3\0")))
        }
        Ok(None) => false,
        Err(_) => true,
    };
    Ok(bad_header.then(|| {
        finding(
            "sharing.queue_damaged",
            Severity::Error,
            "The Message Bus can't read the messages waiting for your other computers, so it sends none. Send a doctor report before changing the file.",
            vec![],
        )
    }))
}

fn file_evidence(path: &Path) -> Result<Evidence, CheckError> {
    Evidence::new(
        "file",
        EvidenceValue::Path {
            category: PathCategory::Data,
            path: path.to_string_lossy().into_owned(),
        },
    )
    .map_err(|_| CheckError)
}

fn evidence(name: &str, value: EvidenceValue) -> Evidence {
    Evidence::new(name, value).expect("valid diagnostic evidence")
}

fn finding(id: &str, severity: Severity, summary: &str, evidence: Vec<Evidence>) -> Finding {
    Finding::new(
        id.parse().expect("valid finding id"),
        severity,
        summary,
        evidence,
        Fix::none(false),
    )
    .expect("valid Message Bus finding")
}
