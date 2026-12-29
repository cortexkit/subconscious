use std::{fs, path::Path, time::Duration};

use serde_json::json;
use subc_daemon::config_gate::standard;
use subc_jsonc::{remove_member, set_member};

use crate::setup::{
    install_journal::{bootstrap::FileRecovery, Journal},
    upgrade_executor::{DRAIN_TIMEOUT, RESTART_COMPLETION_TIMEOUT},
};

use super::{
    config,
    ports::{self, Conflict, Holder},
    BusControl, BusPaths, BusPrepared, BusStatus, Inventory, Ports, CKBUS_MODULE, MAX_PORT_CHOICES,
    NATS_SERVER_MODULE,
};

const MODULES: [&str; 2] = [NATS_SERVER_MODULE, CKBUS_MODULE];
const POLL_INTERVAL: Duration = Duration::from_millis(250);

pub(super) enum Start {
    Direct,
    Approved([bool; 2]),
}

enum Unavailable {
    Module(&'static str),
    Port(Conflict),
}

pub(super) fn activate(
    paths: &BusPaths<'_>,
    ck_nats_server: &Path,
    connection: &Path,
    inventory: &mut Inventory,
    control: &mut dyn BusControl,
    mut prepared: BusPrepared,
    start: Start,
) -> Result<bool, String> {
    let mut written = match start {
        Start::Direct => [false; 2],
        Start::Approved(written) => written,
    };
    let mut tried = vec![prepared.ports];
    if let Some(next) = prepared.record.staged_ports {
        if matches!(start, Start::Direct) && !control.can_retry_ports() {
            return Err(
                "The message bus still needs its port change to be approved. Run `ck setup` again."
                    .into(),
            );
        }
        // The service can retry on its own while the settings approval waits.
        // Do not publish a new listener if the old server has since started.
        match ports::server_process(control, NATS_SERVER_MODULE) {
            Some(None) => (),
            Some(Some(_)) => return Err("The message bus server is already running. Setup left its ports alone. Run `ck setup` again when the message bus is stopped.".into()),
            None => return Err("The message bus ports were not changed. Setup could not tell whether the server was stopped. Run `ck setup` again.".into()),
        }
        let old = prepared.ports;
        let server = plan_move(paths, &mut prepared, next)?;
        write_entries(inventory, [&server], |inventory| {
            record_move(paths, inventory, &prepared)
        })?;
        announce_move(old, next);
        tried.push(next);
    }
    loop {
        match activate_once(
            paths,
            ck_nats_server,
            connection,
            inventory,
            control,
            &mut prepared,
            written,
        )? {
            Ok(changed) => return Ok(changed),
            Err(Unavailable::Port(conflict)) => {
                let retry = "Run `ck setup` again.";
                if conflict.holder != Holder::Other {
                    return Err(conflict.sentence(retry));
                }
                if !prepared.movable_ports {
                    return Err(conflict.sentence(ports::KEEP_SETTINGS));
                }
                if !matches!(start, Start::Direct) || !control.can_retry_ports() {
                    return Err(conflict.sentence(retry));
                }
                if tried.len() == MAX_PORT_CHOICES {
                    return Err(conflict.sentence(
                        "Setup tried three pairs of ports. Free a pair, then run `ck setup` again.",
                    ));
                }
                let old = prepared.ports;
                let next = Ports::choose_other(control, &tried).map_err(|_| {
                    conflict.sentence(
                        "No other pair of ports is free. Free a pair, then run `ck setup` again.",
                    )
                })?;
                let server = plan_move(paths, &mut prepared, next)
                    .map_err(|error| conflict.sentence(&error))?;
                let (entries, changed) =
                    plan_entries(paths, ck_nats_server, connection, &prepared)?;
                write_entries(inventory, entries.iter().chain([&server]), |inventory| {
                    record_move(paths, inventory, &prepared)
                })?;
                announce_move(old, next);
                tried.push(next);
                written = changed;
            }
            Err(Unavailable::Module(NATS_SERVER_MODULE)) => {
                let Ports { client, monitor } = prepared.ports;
                return Err(format!("The message bus server did not start on ports {client} and {monitor}. See the Setup log, then run `ck setup` again."));
            }
            Err(Unavailable::Module(_)) => {
                return Err(
                    "The message bus did not start. See the Setup log, then run `ck setup` again."
                        .into(),
                );
            }
        }
    }
}

fn activate_once(
    paths: &BusPaths<'_>,
    ck_nats_server: &Path,
    connection: &Path,
    inventory: &mut Inventory,
    control: &mut dyn BusControl,
    prepared: &mut BusPrepared,
    written: [bool; 2],
) -> Result<Result<bool, Unavailable>, String> {
    let status = [
        status(control, NATS_SERVER_MODULE)?,
        status(control, CKBUS_MODULE)?,
    ];
    let (change, mut entry_changed) = plan_entries(paths, ck_nats_server, connection, prepared)?;
    for (changed, written) in entry_changed.iter_mut().zip(written) {
        *changed |= written;
    }
    let rescan = prepared.prior
        || prepared.trust_changed
        || change.is_some()
        // A manually stopped module is disabled in memory. Rescan starts it
        // from the committed entry; restarting it while disabled is refused.
        || status.iter().any(|status| status.is_none_or(|status| !status.enabled));
    let mut restart: [bool; 2] = std::array::from_fn(|i| {
        status[i].is_some_and(|status| {
            !status.live || prepared.prior || prepared.trust_changed || entry_changed[i]
        })
    });

    if rescan || restart.into_iter().any(|due| due) {
        set_pending(paths, inventory, prepared, true)?;
    }
    if let Some(change) = change {
        write_entries(inventory, [&change], |_| Ok(()))?;
    }
    if rescan {
        let report = control
            .rescan()
            .map_err(|reason| format!("ck module rescan failed: {reason}"))?;
        for (id, due) in MODULES.into_iter().zip(&mut restart) {
            if report
                .added
                .iter()
                .chain(&report.enabled_changes)
                .any(|m| m == id)
            {
                *due = false;
            }
        }
    }

    let unavailable = restart_and_wait(control, paths, restart, prepared.ports)?;
    set_pending(paths, inventory, prepared, unavailable.is_some())?;
    if let Some(failure) = unavailable {
        let failure = match failure {
            Unavailable::Module(NATS_SERVER_MODULE) => {
                ports::conflict(control, paths, prepared.ports)
                    .map_or(Unavailable::Module(NATS_SERVER_MODULE), Unavailable::Port)
            }
            other => other,
        };
        return Ok(Err(failure));
    }
    Ok(Ok(prepared.changed
        || rescan
        || restart.into_iter().any(|due| due)))
}

/// Write both entries in the transaction that the caller has open, so that they
/// are approved together with everything else in it. Returns which one changed.
pub(super) fn stage_entries(
    paths: &BusPaths<'_>,
    ck_nats_server: &Path,
    connection: &Path,
    inventory: &mut Inventory,
    control: &mut dyn BusControl,
    prepared: &mut BusPrepared,
) -> Result<[bool; 2], String> {
    if prepared.movable_ports && prepared.record.staged_ports.is_none() {
        let old = prepared.ports;
        if let Some(conflict) =
            ports::conflict(control, paths, old).filter(|conflict| conflict.holder == Holder::Other)
        {
            let next = Ports::choose_other(control, &[old]).map_err(|_| {
                conflict.sentence(
                    "No other pair of ports is free. Free a pair, then run `ck setup` again.",
                )
            })?;
            // Staging publishes the client setting for approval, but not the
            // server file: an already supervised server could retry on its own.
            prepared.record.staged_ports = Some(next);
            record_move(paths, inventory, prepared)?;
        }
    }
    if let Some(next) = prepared.record.staged_ports {
        prepared.env.insert("CKBUS_NATS_URL".into(), next.url());
    }
    let (change, changed) = plan_entries(paths, ck_nats_server, connection, prepared)?;
    if let Some(change) = change {
        config::apply_recorded(&change, inventory)?;
    }
    Ok(changed)
}

fn announce_move(old: Ports, new: Ports) {
    crate::setup::presentation::summary_note(format!(
        "The message bus switched from ports {} and {} to {} and {}.",
        old.client, old.monitor, new.client, new.monitor,
    ));
}

fn plan_move(
    paths: &BusPaths<'_>,
    prepared: &mut BusPrepared,
    next: Ports,
) -> Result<config::ConfigChange, String> {
    let path = paths.nats_dir.join("server.conf");
    let before = fs::read_to_string(&path)
        .map_err(|error| format!("Setup could not read {}: {error}.", path.display()))?;
    let old = prepared.ports;
    let configured = prepared.record.staged_ports.unwrap_or(old);
    let (url, http_probe) = Ports::connection_settings(paths)?;
    if !old.generated_conf(&before) || http_probe || url.is_some_and(|url| url != configured.url())
    {
        return Err(ports::KEEP_SETTINGS.into());
    }
    // Keep the installed trust and all other server settings byte for byte.
    let [[old_client, old_monitor], [new_client, new_monitor]] =
        [old, next].map(Ports::listener_lines);
    let after = before
        .split_inclusive('\n')
        .map(|line| {
            let value = line.trim_end_matches(['\r', '\n']);
            let line_end = &line[value.len()..];
            match value {
                value if value == old_client => format!("{new_client}{line_end}"),
                value if value == old_monitor => format!("{new_monitor}{line_end}"),
                _ => line.to_owned(),
            }
        })
        .collect();
    prepared.env.insert("CKBUS_NATS_URL".into(), next.url());
    prepared.ports = next;
    prepared.changed = true;
    prepared.prior = true;
    prepared.record.chosen_ports = Some(next);
    prepared.record.staged_ports = None;
    prepared.record.activation_pending = true;
    Ok(config::ConfigChange {
        path,
        before,
        after,
    })
}

fn record_move(
    paths: &BusPaths<'_>,
    inventory: &mut Inventory,
    prepared: &BusPrepared,
) -> Result<(), String> {
    let fields = prepared.record.fields()?;
    // Replace the row inside the open transaction so a refused approval leaves
    // the original port record and URL together.
    inventory.remove_owned_path(super::BUS_TRUST, paths.nats_dir);
    inventory.record(super::BUS_TRUST, paths.nats_dir, fields);
    Ok(())
}

fn set_pending(
    paths: &BusPaths<'_>,
    inventory: &mut Inventory,
    prepared: &mut BusPrepared,
    pending: bool,
) -> Result<(), String> {
    if prepared.record.activation_pending != pending {
        prepared.record.activation_pending = pending;
        prepared.record.persist(inventory, paths.nats_dir)?;
    }
    Ok(())
}

pub(super) fn plan_entries(
    paths: &BusPaths<'_>,
    ck_nats_server: &Path,
    connection: &Path,
    prepared: &BusPrepared,
) -> Result<(Option<config::ConfigChange>, [bool; 2]), String> {
    let (before, document) = config::read_registration_config(paths.config_path)?
        .unwrap_or_else(|| (String::new(), json!({})));
    let mut after = if before.is_empty() {
        "{}\n".into()
    } else {
        before.clone()
    };
    let nats_dir = std::path::absolute(paths.nats_dir)
        .map_err(|error| format!("could not resolve {}: {error}", paths.nats_dir.display()))?;
    let nats =
        standard::bus_server_entry(ck_nats_server, &nats_dir.join("server.conf"), connection);
    let ckbus = standard::bus_entry(paths.ck_bus, &json!(prepared.env));
    let edit_error = |reason| format!("could not update {}: {reason}", paths.config_path.display());
    let mut entry_changed = [false; 2];
    for (i, (id, mut desired)) in MODULES.into_iter().zip([nats, ckbus]).enumerate() {
        let existing = &document["modules"][id];
        let Some(existing) = existing.as_object() else {
            if id == NATS_SERVER_MODULE {
                desired["health"] = standard::bus_server_health();
            }
            set_member(&mut after, &["modules", id], &desired).map_err(edit_error)?;
            entry_changed[i] = true;
            continue;
        };
        for (key, value) in desired.as_object().expect("module entries are objects") {
            if existing.get(key) != Some(value) {
                set_member(&mut after, &["modules", id, key], value).map_err(edit_error)?;
                entry_changed[i] = true;
            }
        }
        if id == CKBUS_MODULE && existing.contains_key("protocol") {
            remove_member(&mut after, &["modules", id, "protocol"]).map_err(edit_error)?;
            entry_changed[i] = true;
        }
    }
    let change = (entry_changed[0] || entry_changed[1]).then(|| config::ConfigChange {
        path: paths.config_path.to_owned(),
        before,
        after,
    });
    Ok((change, entry_changed))
}

fn write_entries<'a>(
    inventory: &mut Inventory,
    changes: impl IntoIterator<Item = &'a config::ConfigChange>,
    record: impl FnOnce(&mut Inventory) -> Result<(), String>,
) -> Result<(), String> {
    // The launcher, client and ownership record must agree after recovery.
    inventory.start_transaction()?;
    let mut recovery = FileRecovery;
    let recovery_error = |error, undo| format!("{error}; install recovery stopped: {undo}");
    let written = changes
        .into_iter()
        .try_for_each(|change| config::apply_recorded(change, inventory))
        .and_then(|()| record(inventory));
    if let Err(error) = written {
        inventory
            .undo_transaction(&mut recovery)
            .map_err(|undo| recovery_error(&error, undo))?;
        return Err(error);
    }
    if let Err(error) = inventory.commit_transaction(&mut recovery) {
        // Commit takes the active transaction. Recover from its durable journal.
        let remaining =
            Journal::open(inventory.manifest()).map_err(|undo| recovery_error(&error, undo))?;
        if let Some(journal) = remaining {
            journal
                .recover(&mut recovery)
                .map_err(|undo| recovery_error(&error, undo))?;
        }
        return Err(error);
    }
    Ok(())
}

fn status(control: &mut dyn BusControl, id: &str) -> Result<Option<BusStatus>, String> {
    control
        .status(id)
        .map_err(|reason| format!("ck module status {id} failed: {reason}"))
}

fn pid(control: &mut dyn BusControl, id: &str) -> Result<Option<u32>, String> {
    control
        .provenance(id)
        .map_err(|reason| format!("ck provenance {id} failed: {reason}"))
}

fn restart_and_wait(
    control: &mut dyn BusControl,
    paths: &BusPaths<'_>,
    restart: [bool; 2],
    ports: Ports,
) -> Result<Option<Unavailable>, String> {
    let unavailable = |id| Ok(Some(Unavailable::Module(id)));
    let deadline = control.now() + RESTART_COMPLETION_TIMEOUT;
    // Outer None means no restart was requested. Inner None means the process
    // was not live before its restart, so any observed PID is new.
    let mut old_pids = [None; 2];
    for (i, id) in MODULES.into_iter().enumerate().filter(|(i, _)| restart[*i]) {
        if control.now() >= deadline {
            return unavailable(id);
        }
        old_pids[i] = Some(pid(control, id)?);
        if control.now() >= deadline {
            return unavailable(id);
        }
        control
            .restart(id, DRAIN_TIMEOUT)
            .map_err(|reason| format!("ck module restart {id} failed: {reason}"))?;
        if control.now() >= deadline {
            return unavailable(id);
        }
    }
    loop {
        let mut waiting = None;
        for (id, old_pid) in MODULES.into_iter().zip(old_pids) {
            if control.now() >= deadline {
                return unavailable(waiting.unwrap_or(id));
            }
            let status = status(control, id)?;
            if control.now() >= deadline {
                return unavailable(waiting.unwrap_or(id));
            }
            if id == NATS_SERVER_MODULE
                && status.is_none_or(|status| !status.live)
                && !control.stays_down(id)
            {
                if let Some(conflict) = ports::conflict(control, paths, ports)
                    .filter(|conflict| conflict.holder == Holder::Other)
                {
                    return Ok(Some(Unavailable::Port(conflict)));
                }
            }
            let healthy = status.is_some_and(|status| status.live && status.healthy);
            let ready = healthy
                && match old_pid {
                    Some(old_pid) => {
                        pid(control, id)?.is_some_and(|new_pid| Some(new_pid) != old_pid)
                    }
                    None => true,
                };
            if (!ready && !control.stays_down(id)) || control.now() >= deadline {
                waiting.get_or_insert(id);
            }
        }
        let Some(id) = waiting else {
            return Ok(None);
        };
        let remaining = deadline.saturating_duration_since(control.now());
        if remaining.is_zero() {
            return unavailable(id);
        }
        control.sleep(POLL_INTERVAL.min(remaining));
        if control.now() >= deadline {
            return unavailable(id);
        }
    }
}
