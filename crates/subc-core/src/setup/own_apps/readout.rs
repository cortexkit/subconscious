use std::{collections::BTreeMap, path::Path};

use serde::Serialize;

use super::{
    connection::{Parts, Transport},
    driver::{recovery_error, validate_entry},
    entries, journal, offered,
    protocol::{self, MoveRequest, MoveState, Progress, Refusal},
    record::{self, Marker},
    work::app_name,
};

#[derive(Serialize)]
pub struct Status {
    pub step: Option<u8>,
    pub apps: Vec<AppStatus>,
    pub movement: Option<MoveProgress>,
    pub index: Option<IndexProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disconnect: Option<String>,
}

#[derive(Serialize)]
pub struct MoveProgress {
    state: MoveState,
    projects: Option<Progress>,
    chats: Option<Progress>,
    messages: Option<Progress>,
}

#[derive(Serialize)]
pub struct IndexProgress {
    aft: Option<Progress>,
    context: Option<Progress>,
}

#[derive(Serialize)]
pub struct AppStatus {
    pub app: &'static str,
    pub state: &'static str,
    pub text: &'static str,
}

pub async fn status(
    root: &Path,
    terminal: bool,
    wire: &mut impl Transport,
) -> Result<Status, Refusal> {
    offered()?;
    let mut journal = journal::Journal::read(root).map_err(|_| recovery_error())?;
    if !journal.went_back.is_empty() {
        if let Ok(mut lock) = journal::Locked::acquire(root) {
            super::back::retry_notices(&mut lock, &mut Parts { wire }).await?;
            journal = lock.current().clone();
        }
    }
    let step = journal
        .active
        .as_ref()
        .map(|active| active.position.step().number());
    let mut parts = Parts { wire };
    let inventory = protocol::personal_apps(&mut parts, terminal).await?;
    let mut apps = Vec::new();
    for row in inventory.apps {
        let Some(app) = row.app() else { continue };
        let (state, text) = if row.supported {
            validate_entry(root, app, &row)?;
            let bytes = entries::read(&row.entry.file).map_err(|_| recovery_error())?;
            let (old, installed) = entries::inspect(bytes.as_deref(), app, &row.entry.value)
                .map_err(|_| recovery_error())?;
            let copied = bytes
                .as_deref()
                .map(|bytes| entries::copied_plugin(bytes, app, &row.entry.value))
                .transpose()
                .map_err(|_| recovery_error())?
                .unwrap_or(false);
            if copied && !installed {
                apps.push(AppStatus { app: app_name(app), state: "incomplete", text: "This app already uses the CortexKit plugin, but CortexKit has no note of the switch. Run `ck doctor`." });
                continue;
            }
            match (installed, record::marker(root, app)?) {
                (true, Some(Marker::NewPlugin)) => ("connected", "Uses the CortexKit plugin"),
                (true, _) => ("incomplete", "This app already uses the CortexKit plugin, but CortexKit has no note of the switch. Run `ck doctor`."),
                (false, _) if old.aft || old.magic_context => ("old_plugins", "Uses the old plugins"),
                _ => ("not_connected", "Not connected"),
            }
        } else {
            ("not_connected", "Not connected")
        };
        apps.push(AppStatus {
            app: app_name(app),
            state,
            text,
        });
    }
    let movement = match &journal.active {
        Some(active) if active.position.step().number() >= journal::Step::Move.number() => {
            protocol::movement(&mut parts, &active.id, MoveRequest::Status)
                .await
                .ok()
                .map(|model| MoveProgress {
                    state: model.state,
                    projects: model.projects,
                    chats: model.chats,
                    messages: model.messages,
                })
        }
        _ => None,
    };
    let index = if apps.iter().any(|app| app.state == "connected") {
        let aft = protocol::search_today(&mut parts, false)
            .await
            .ok()
            .and_then(|row| row.indexed);
        let context = protocol::search_today(&mut parts, true)
            .await
            .ok()
            .and_then(|row| row.indexed);
        (aft.is_some() || context.is_some()).then_some(IndexProgress { aft, context })
    } else {
        None
    };
    Ok(Status {
        apps,
        step,
        movement,
        index,
        disconnect: journal
            .back
            .as_ref()
            .map(|back| super::back_pages::pending(&back.apps).sentence),
    })
}

#[derive(Serialize)]
pub struct ReportGroup {
    pub reason: &'static str,
    pub count: u64,
}

impl ReportGroup {
    pub fn sentence(&self) -> String {
        if self.reason == "changed_in_both" {
            let count = self.count;
            let changed = if count == 1 {
                "memory was changed"
            } else {
                "memories were changed"
            };
            format!("{count} {changed} on both sides. CortexKit keeps its own text; the old one stays in the old database.")
        } else {
            format!("{}: {}", self.reason, self.count)
        }
    }
}

pub async fn report(
    root: &Path,
    wire: &mut impl Transport,
    mut display: impl FnMut(Vec<ReportGroup>),
) -> Result<(), Refusal> {
    offered()?;
    let journal = journal::Journal::read(root).map_err(|_| recovery_error())?;
    let Some(done) = journal.completed.iter().rev().find(|row| row.moved_data) else {
        return Ok(());
    };
    let mut parts = Parts { wire };
    let mut cursor = None;
    // Keep a finite bound even if a provider keeps producing new cursors.
    for _ in 0..10_000 {
        let page = protocol::report(&mut parts, &done.id, cursor.clone()).await?;
        let mut groups = BTreeMap::<_, u64>::new();
        for row in page.left {
            let count = groups.entry(row.group()).or_default();
            *count = count.checked_add(row.count).ok_or_else(invalid_report)?;
        }
        display(
            groups
                .into_iter()
                .map(|(reason, count)| ReportGroup { reason, count })
                .collect(),
        );
        if page.next.is_none() {
            return Ok(());
        }
        if page.next == cursor {
            break;
        }
        cursor = page.next;
    }
    Err(invalid_report())
}

fn invalid_report() -> Refusal {
    Refusal::new("unreadable_reply", protocol::UNREADABLE)
}

pub(crate) enum Diagnostic {
    Between(u8),
    GoingBack(String),
    WentBackPending(&'static str),
    Unrecorded(entries::App),
    Unreadable,
    ProjectPlugin(String),
}

pub(crate) fn doctor(root: &Path) -> Vec<Diagnostic> {
    if offered().is_err() {
        return Vec::new();
    }
    let mut pending = Vec::new();
    match journal::Journal::read(root) {
        Ok(journal) => {
            if let Some(active) = journal.active {
                return vec![Diagnostic::Between(active.position.step().number())];
            }
            if let Some(back) = journal.back {
                pending.push(Diagnostic::GoingBack(
                    super::back_pages::pending(&back.apps).sentence,
                ));
            }
            if !journal.went_back.is_empty() {
                pending.push(Diagnostic::WentBackPending(
                    super::back_pages::NOTICE_PENDING,
                ));
            }
        }
        Err(()) => return vec![Diagnostic::Unreadable],
    }
    if !pending.is_empty() {
        return pending;
    }
    let Some(home) = crate::mcp_apps::user_home() else {
        return Vec::new();
    };
    let mut issues: Vec<_> = [entries::App::OpenCode, entries::App::Pi]
        .into_iter()
        .filter_map(|app| {
            let file = entries::settings_file(app, &home, |name| std::env::var_os(name)).ok()?;
            let bytes = entries::read(&file).ok()??;
            let path = root.join("thalamus-harness/personal/app").join(app.wire());
            let path = path.to_str()?;
            let (_, found) = entries::inspect(Some(&bytes), app, path).ok()?;
            let copied = entries::copied_plugin(&bytes, app, path).ok()?;
            (copied || found && record::marker(root, app).ok() != Some(Some(Marker::NewPlugin)))
                .then_some(Diagnostic::Unrecorded(app))
        })
        .collect();
    issues.extend(
        super::discovery::project_plugins(super::discovery::project_folders())
            .into_iter()
            .map(Diagnostic::ProjectPlugin),
    );
    issues
}
