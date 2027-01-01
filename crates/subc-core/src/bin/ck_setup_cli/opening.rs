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
/// If the plan page won't follow, return what we know to show before an update
/// or a refusal.
pub(super) async fn page_without_plan(
    program: &Path,
    connection: Option<&Path>,
    request: &SetupRequest,
    session: &setup::presentation::SetupSession,
    left: &mut Vec<LeftOver>,
    compact: bool,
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
            return Some(points(left, compact));
        }
    };
    let request = &preview;
    let update = update_first::needed(&observed, request, None);
    let (observed, rows) = if let Some(update) = &update {
        match update_first::review(program, connection).await {
            Ok((_, rows)) if update.is_done_by(&rows) => (update.after(), rows),
            _ => return Some(points(left, compact)),
        }
    } else {
        (&observed, Vec::new())
    };
    let plan = setup::plan_setup(observed, request);
    if update.is_none() && plan.is_authorized() {
        return None;
    }
    if compact && !plan.is_authorized() {
        return Some(points(left, true));
    }
    let mut started = backend.presentation_start(observed, &plan, request);
    setup::UpdateFirst::add_to_plan(&mut started, &rows);
    Some(plan_page(left, &started, &plan, compact).lines)
}

/// The open points alone, for a question that comes before the plan is known.
pub(super) fn points(left: &[LeftOver], compact: bool) -> Vec<String> {
    if compact {
        terminal_lines(left, &[], &BTreeSet::new(), false, false)
    } else {
        lines(left, &[], &BTreeSet::new(), false)
    }
}

pub(super) struct Page {
    pub(super) lines: Vec<String>,
    pub(super) changes: bool,
}

pub(super) fn for_plan(left: &[LeftOver], event: &SetupEvent, plan: &setup::SetupPlan) -> Page {
    plan_page(left, event, plan, false)
}

pub(super) fn plan_page(
    left: &[LeftOver],
    event: &SetupEvent,
    plan: &setup::SetupPlan,
    compact: bool,
) -> Page {
    let SetupEvent::Started { parts, .. } = event else {
        unreachable!("the opening page describes the plan")
    };
    let operations = plan.operations.iter().filter(|op| op.mutates());
    // Setup can only find out whether these checks restored anything by running them.
    let mut repairs = operations
        .clone()
        .filter(|op| {
            let maintenance = matches!(
                op,
                SetupOperation::GrantComponentVault { .. }
                    | SetupOperation::GrantMessageKeys
                    | SetupOperation::ConfigureMessageBus
                    | SetupOperation::ConfigureMessageHub
            );
            !maintenance && (!compact || known_terminal_change(op))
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
        lines: if compact {
            terminal_lines(
                left,
                parts,
                &repairs,
                plan.is_authorized(),
                plan.operations
                    .iter()
                    .any(SetupOperation::creates_deployment_key),
            )
        } else {
            lines(left, parts, &repairs, plan.is_authorized())
        },
    }
}

fn changes_part(part: &SetupPart) -> bool {
    matches!(part.action, "update" | "install" | "remove")
}

fn known_terminal_change(operation: &SetupOperation) -> bool {
    // Registration and grants can be checked again without changing an installed part.
    match operation {
        SetupOperation::RegisterCerebellumNativeHost => false,
        SetupOperation::EnsureBrocaKey { .. } => operation.creates_deployment_key(),
        _ => true,
    }
}

fn terminal_lines(
    left: &[LeftOver],
    parts: &[SetupPart],
    repairs: &BTreeSet<Component>,
    known: bool,
    creates_deployment_key: bool,
) -> Vec<String> {
    // The status check groups its results by where they were found. Setup asks
    // about the vault and the app first, then about models, safety and approval.
    let mut left = left.iter().collect::<Vec<_>>();
    left.sort_by_key(|item| match item {
        LeftOver::CutOff | LeftOver::NoVault | LeftOver::MissingPart(_) => 0,
        LeftOver::VaultLocked | LeftOver::VaultClosed(_) => 1,
        LeftOver::NoAlfonso => 2,
        LeftOver::ComputerAdded { .. } | LeftOver::RecoveryKey(_) => 3,
        LeftOver::SearchModels | LeftOver::RankingModel => 4,
        LeftOver::SafetyLevel => 5,
        LeftOver::Confirm(_)
        | LeftOver::Protection { .. }
        | LeftOver::Limits
        | LeftOver::PowerShell => 6,
        LeftOver::SettingsProtection => 7,
    });
    let mut page = open_points(left);
    let mut changes = Vec::new();
    let mut kept = 0;
    for part in parts {
        let action = if changes_part(part) || repairs.contains(&part.component) {
            match part.planned.strip_prefix("would ") {
                Some(verb) if verb != "configure" => format!("will {verb}"),
                _ if part.component == Component::Broca && creates_deployment_key => {
                    "will create a deployment key".into()
                }
                _ => "will repair".into(),
            }
        } else {
            kept += 1;
            continue;
        };
        changes.push(format!(
            "- {}: {action}",
            presentation::part_plain_name(part.component)
        ));
    }
    for &component in repairs {
        if parts.iter().all(|part| part.component != component) {
            changes.push(format!(
                "- {}: will repair",
                presentation::part_plain_name(component)
            ));
        }
    }
    if !changes.is_empty() {
        page.push(
            if page.is_empty() {
                "Setup will change:"
            } else {
                "Setup will also change:"
            }
            .into(),
        );
        page.extend(changes);
    }
    if page.is_empty() {
        page.push(nothing_open(known).into());
    } else {
        match kept {
            0 => {}
            1 => page.push("The other part is up to date.".into()),
            count => page.push(format!("The other {count} parts are up to date.")),
        }
    }
    page
}

pub(super) fn question(lines: &[String]) -> Question {
    let body = lines[1..].iter().map(String::as_str).collect::<Vec<_>>();
    Question::new(&lines[0], &body, &["Continue", "Cancel"])
}

pub(super) fn confirm_plan() -> Question {
    Question::new("Continue setup?", &[], &["Continue", "Cancel"])
}

fn open_points<'a>(left: impl IntoIterator<Item = &'a LeftOver>) -> Vec<String> {
    let mut left = left.into_iter().peekable();
    let mut lines = Vec::new();
    if left.peek().is_some() {
        lines.push("CortexKit is installed. Still open:".into());
        lines.extend(left.map(|item| match item {
            LeftOver::CutOff => "- Setup was cut off before it finished.".into(),
            LeftOver::NoVault => "- The Credential Vault isn't set up yet.".into(),
            LeftOver::NoAlfonso | LeftOver::SettingsProtection | LeftOver::VaultLocked => {
                format!("- {}", item.problem())
            }
            _ => format!("- {}", item.name()),
        }));
    }
    lines
}

fn nothing_open(known: bool) -> &'static str {
    if known {
        "Everything is installed and up to date. Setup only checks it."
    } else {
        "CortexKit is installed. Setup checks what needs to change."
    }
}

fn lines(
    left: &[LeftOver],
    parts: &[SetupPart],
    repairs: &BTreeSet<Component>,
    known: bool,
) -> Vec<String> {
    let mut lines = open_points(left);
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
        lines.push(nothing_open(known).into());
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

    #[test]
    fn the_terminal_lists_recovery_before_models_and_counts_the_kept_parts() {
        let kept = SetupPart {
            component: Component::Core,
            name: "CortexKit".into(),
            planned: "would configure".into(),
            download_bytes: 0,
            limit: None,
            action: "configure",
            version: None,
            from_version: None,
        };
        let left = [
            LeftOver::SearchModels,
            LeftOver::RecoveryKey(setup::left_over::RecoveryKey::Nowhere),
        ];
        let expected = [
            "CortexKit is installed. Still open:",
            "- Recovery key",
            "- Local AI Engine",
        ];
        assert_eq!(
            terminal_lines(&left, &[], &BTreeSet::new(), true, false),
            expected
        );
        assert_eq!(
            terminal_lines(&left, &[kept], &BTreeSet::new(), true, false),
            [expected.as_slice(), &["The other part is up to date."]].concat()
        );
    }

    #[test]
    fn the_terminal_says_also_only_after_open_points() {
        let repairs = BTreeSet::from([Component::Core]);
        assert_eq!(
            terminal_lines(&[], &[], &repairs, true, false),
            ["Setup will change:", "- CortexKit: will repair"]
        );
    }

    #[test]
    fn the_terminal_only_counts_a_deployment_key_when_it_is_missing() {
        let keys = |observation: &str| SetupOperation::EnsureBrocaKey {
            path: "broca.jsonc".into(),
            observation: observation.into(),
        };
        assert!(!known_terminal_change(&keys(
            "found 1 active key; ensures Broca's read grant on each"
        )));
        assert!(!known_terminal_change(
            &SetupOperation::RegisterCerebellumNativeHost
        ));
        assert!(known_terminal_change(&keys(
            "found no active keys; creates a deployment key and ensures Broca's read grant"
        )));
    }
}
