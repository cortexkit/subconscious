//! The first page of Setup on a computer that already has CortexKit.

use std::{collections::BTreeSet, path::Path};

use ck_ui::setup::Question;
use subc_core::{
    setup::{
        self,
        left_over::LeftOver,
        presentation::{self, SetupEvent, SetupPart},
        Component, SetupOperation, SetupRequest,
    },
    stack::STATUS_TIMEOUT,
};
use tokio::time::Instant;

use super::{
    super::{
        stack_cli::unfinished::{self, Installation},
        vault_lock::Vault,
    },
    app_offer, update_first,
};

pub(super) fn installation(request: &SetupRequest) -> Option<Installation> {
    if request.first_install || request.uninstall || request.choose || request.convert.is_some() {
        return None;
    }
    unfinished::installation_at_setup().filter(|state| !matches!(state, Installation::NothingToSay))
}

pub(super) async fn pending(
    installation: Installation,
    connection: Option<&Path>,
    known_vault: Option<&Vault>,
) -> Vec<LeftOver> {
    unfinished::look_at(
        installation,
        connection,
        Instant::now() + STATUS_TIMEOUT,
        &mut None,
        known_vault,
    )
    .await
    .unwrap_or_default()
}

pub(super) fn asks_about_pending(left: &[LeftOver]) -> bool {
    left.iter()
        .any(|item| !matches!(item, LeftOver::NoAlfonso | LeftOver::VaultLocked))
}

/// Look without making changes whether this run gets to the page with its plan.
/// That page names the open points and has the only question about them. The lines
/// for a page of their own come back where it can't follow: an update runs first,
/// the look fails, or the plan is refused.
pub(super) async fn page_without_plan(
    program: &Path,
    connection: Option<&Path>,
    request: &SetupRequest,
    session: &setup::presentation::SetupSession,
    left: &mut Vec<LeftOver>,
) -> Option<Vec<String>> {
    let mut preview = SetupRequest {
        dry_run: true,
        ..request.clone()
    };
    let looked = (|| {
        let mut backend = setup::SetupBackend::current_for_request(program, &preview, connection)?;
        super::installation_use::prepare(&mut backend, session, &mut preview, false)
            .map_err(|error| error.to_string())?;
        let chosen = app_offer::App::chosen(&mut backend, &mut preview);
        let observed = backend.observe(&preview)?;
        match chosen {
            Some(app) => left.extend(app.missing_at_opening(&preview)),
            None => left.extend(app_offer::missing_at_opening(
                &backend.app_offer(),
                &preview,
            )),
        }
        Ok::<_, String>((backend, observed))
    })();
    let (mut backend, observed) = match looked {
        Ok(looked) => looked,
        Err(error) => {
            presentation::log(format!("could not preview setup: {error}"));
            return Some(lines(left, &[], &BTreeSet::new(), false));
        }
    };
    let request = &preview;
    let update = update_first::needed(&observed, request, None);
    let (observed, rows) = if let Some(update) = &update {
        match update_first::review(program, connection).await {
            Ok((_, rows)) if update.is_done_by(&rows) => (update.after(), rows),
            _ => return Some(lines(left, &[], &BTreeSet::new(), false)),
        }
    } else {
        (&observed, Vec::new())
    };
    let plan = setup::plan_setup(observed, request);
    if update.is_none() && plan.is_authorized() {
        return None;
    }
    let mut started = backend.presentation_start(observed, &plan, request);
    setup::UpdateFirst::add_to_plan(&mut started, &rows);
    Some(for_plan(left, &started, &plan).lines)
}

/// The open points alone, for a question that comes before the plan is known.
pub(super) fn points(left: &[LeftOver]) -> Vec<String> {
    lines(left, &[], &BTreeSet::new(), false)
}

pub(super) struct Page {
    pub(super) lines: Vec<String>,
    pub(super) changes: bool,
}

pub(super) fn for_plan(left: &[LeftOver], event: &SetupEvent, plan: &setup::SetupPlan) -> Page {
    let SetupEvent::Started { parts, .. } = event else {
        unreachable!("the opening page describes the plan")
    };
    let changes_part = |part: &SetupPart| matches!(part.action, "update" | "install" | "remove");
    let operations = plan.operations.iter().filter(|op| op.mutates());
    // Setup can only find out whether these checks restored anything by running them.
    let mut repairs = operations
        .clone()
        .filter(|op| {
            !matches!(
                op,
                SetupOperation::GrantComponentVault { .. }
                    | SetupOperation::GrantMessageKeys
                    | SetupOperation::ConfigureMessageBus
                    | SetupOperation::ConfigureMessageHub
            )
        })
        .map(|op| op.component().unwrap_or(Component::Core))
        .collect::<BTreeSet<_>>();
    // Permission repairs are counted even though the plan has no operation for them.
    if plan.mutation_count() > operations.count() {
        repairs.insert(Component::Core);
    }
    for part in parts.iter().filter(|part| changes_part(part)) {
        repairs.remove(&part.component);
    }
    Page {
        changes: !repairs.is_empty() || parts.iter().any(changes_part),
        lines: lines(left, parts, &repairs, plan.is_authorized()),
    }
}

pub(super) fn question(lines: &[String]) -> Question {
    let body = lines[1..].iter().map(String::as_str).collect::<Vec<_>>();
    Question::new(&lines[0], &body, &["Continue", "Cancel"])
}

pub(super) fn confirm_plan() -> Question {
    Question::new("Continue setup?", &[], &["Continue", "Cancel"])
}

fn lines(
    left: &[LeftOver],
    parts: &[SetupPart],
    repairs: &BTreeSet<Component>,
    known: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    if !left.is_empty() {
        lines.push("CortexKit is installed. Still open:".into());
        lines.extend(left.iter().map(|item| match item {
            LeftOver::CutOff => "- Setup was cut off before it finished.".into(),
            LeftOver::NoVault => "- The Credential Vault isn't set up yet.".into(),
            LeftOver::NoAlfonso | LeftOver::SettingsProtection | LeftOver::VaultLocked => {
                format!("- {}", item.problem())
            }
            _ => format!("- {}", item.name()),
        }));
    }
    for (action, verb) in [
        ("update", "updates"),
        ("configure", "repairs"),
        ("install", "installs"),
    ] {
        let (count, bytes) = parts
            .iter()
            .filter(|part| {
                if action == "configure" {
                    repairs.contains(&part.component)
                } else {
                    part.action == action
                }
            })
            .fold((0, 0), |(count, bytes), part| {
                (count + 1, bytes + part.download_bytes)
            });
        let count = if action == "configure" {
            repairs.len()
        } else {
            count
        };
        if count == 0 {
            continue;
        }
        let part = if count == 1 { "part" } else { "parts" };
        let also = if left.is_empty() { "" } else { " also" };
        if bytes == 0 {
            lines.push(format!("Setup{also} {verb} {count} {part}."));
        } else {
            lines.push(format!(
                "Setup{also} {verb} {count} {part} ({}).",
                presentation::rough_size(bytes)
            ));
        }
    }
    if lines.is_empty() {
        lines.push(
            if !known {
                "CortexKit is installed. Setup checks what needs to change."
            } else {
                "Everything is installed and up to date. Setup only checks it."
            }
            .into(),
        );
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_points_with_their_own_question_do_not_need_a_second_answer() {
        let mut left = vec![LeftOver::NoAlfonso, LeftOver::VaultLocked];
        assert!(!asks_about_pending(&left));
        left.push(LeftOver::SettingsProtection);
        assert!(asks_about_pending(&left));
        assert_eq!(
            lines(&left, &[], &BTreeSet::new(), true),
            [
                "CortexKit is installed. Still open:",
                "- Alfonso isn't installed.",
                "- Your vault is locked since this computer started.",
                "- Settings protection isn't on yet.",
            ]
        );
    }

    #[test]
    fn the_opening_names_updates_only_after_the_open_points() {
        let part = |component| SetupPart {
            component,
            name: component.label().into(),
            planned: String::new(),
            download_bytes: 10_000_000,
            limit: None,
            action: "update",
            version: None,
            from_version: None,
        };
        let updates = [
            part(Component::Core),
            part(Component::Aft),
            part(Component::Account),
        ];
        let repairs = BTreeSet::new();
        assert_eq!(
            lines(&[], &updates, &repairs, true),
            ["Setup updates 3 parts (30 MB)."]
        );
        assert_eq!(
            lines(&[LeftOver::NoAlfonso], &updates, &repairs, true),
            [
                "CortexKit is installed. Still open:",
                "- Alfonso isn't installed.",
                "Setup also updates 3 parts (30 MB).",
            ]
        );
        assert_eq!(
            lines(&[], &[], &BTreeSet::from([Component::Core]), true),
            ["Setup repairs 1 part."]
        );
    }
}
