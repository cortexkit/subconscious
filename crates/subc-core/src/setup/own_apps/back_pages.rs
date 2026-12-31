use std::path::Path;

use super::{
    entries::App,
    pages::{self, Choice, Presentation, Question},
    protocol::{terminal_name, Refusal},
    work::{app_name, cli_name},
};

pub(super) const MEMORIES: &str =
    "Memories and notes written since the move don't come along. Your chats stay in the apps.";
const KEPT: &str =
    "Those memories and notes stay in CortexKit and are there again if you connect again.";
const LONG_CHATS: &str = "In long chats the old plugin first has to summarize the time since the move. The first replies there can take longer.";
pub(super) const NOTICE_PENDING: &str = "The old plugins work again. CortexKit's memory part hasn't heard of it yet; `ck` tells it with the next command.";
pub(super) const CLEAN_UNKNOWN: &str =
    "CortexKit couldn't confirm what can be deleted, so nothing was deleted.";
pub(super) const CLEAN_UPDATE: &str = "Nothing deleted there yet: update CortexKit first.";

pub(super) fn clean_question(bytes: u64) -> Question {
    Question {
        kind: "connect_clean_up",
        title: "Delete what only the old plugins used?",
        body: vec![format!("The old search model and what it needed, about {}. If you go back later, the old plugins download their search model again.", size(bytes))],
        choices: vec![Choice::label("Delete"), Choice::label("Not now")],
        select_many: false,
    }
}

pub(super) fn database_stays(bytes: u64) -> String {
    format!(
        "The old database stays ({}). It still holds what wasn't moved.",
        size(bytes)
    )
}

fn size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1e6)
    } else {
        format!("{bytes} bytes")
    }
}

pub(super) fn clean_done(bytes: u64) -> String {
    format!(
        "Deleted: {}. If you go back later, the old plugins download their search model again.",
        size(bytes)
    )
}

pub(super) fn clean_kept(reason: &str, files: &str) -> String {
    format!("These files stay, because {reason} still needs them: {files}")
}

pub(super) fn clean_old(app: App) -> String {
    format!(
        "{} still uses the old plugins, so nothing was deleted.",
        app_name(app)
    )
}

pub(super) fn names(apps: &[App]) -> String {
    apps.iter()
        .copied()
        .map(app_name)
        .collect::<Vec<_>>()
        .join(" and ")
}

pub(super) fn command(apps: &[App]) -> String {
    let args = apps
        .iter()
        .copied()
        .map(cli_name)
        .collect::<Vec<_>>()
        .join(" ");
    format!("ck disconnect {args}")
}

pub(super) fn together(apps: &[App]) -> Refusal {
    Refusal::new(
        "disconnect_together",
        &format!("Go back together: `{}`.", command(apps)),
    )
}

pub(super) fn pending(apps: &[App]) -> Refusal {
    Refusal::new(
        "disconnect_pending",
        &format!("Going back isn't finished. Run `{}` again.", command(apps)),
    )
}

pub(super) fn question(apps: &[App]) -> Question {
    Question {
        kind: "disconnect_move",
        title: "Go back to the old plugins?",
        body: vec![
            format!(
                "{} {} their old plugins for AFT and Magic Context again, exactly as before.",
                names(apps),
                if apps.len() == 1 { "uses" } else { "use" }
            ),
            MEMORIES.into(),
            KEPT.into(),
            LONG_CHATS.into(),
        ],
        choices: vec![Choice::label("Go back"), Choice::label("Not now")],
        select_many: false,
    }
}

pub(super) fn not_connected(apps: &[App]) -> String {
    format!(
        "{} {} connected to CortexKit.",
        names(apps),
        if apps.len() == 1 { "isn't" } else { "aren't" }
    )
}

pub(super) fn restored(apps: &[App], had_old: bool) -> String {
    if had_old {
        format!(
            "{} {} the old plugins again.",
            names(apps),
            if apps.len() == 1 { "uses" } else { "use" }
        )
    } else {
        format!(
            "The CortexKit plugin was removed from {}. No older entries were kept.",
            names(apps)
        )
    }
}

pub(super) fn kept_settings(ui: &impl Presentation, apps: &[App]) {
    pages::notice(ui, format!("CortexKit's settings for {} stay, because they weren't confirmed. They do nothing now. To remove them: `{}`", names(apps), command(apps)));
}

pub(super) fn key(ui: &impl Presentation, id: &str) {
    pages::notice(
        ui,
        format!(
            "Your search key stays in CortexKit's vault. To delete it: `ck auth remove --id {}`",
            terminal_name(id)
        ),
    );
}

pub(super) fn changed_settings(ui: &impl Presentation, path: &Path) {
    pages::notice(
        ui,
        format!(
            "These settings were changed since, so they stay: {}",
            terminal_name(&path.to_string_lossy())
        ),
    );
}

pub(super) fn changed_entry(ui: &impl Presentation, path: &Path, line: usize, removed: bool) {
    let path = terminal_name(&path.to_string_lossy());
    pages::notice(
        ui,
        if removed {
            format!("The changed CortexKit entry was taken out of {path}, line {line}.")
        } else {
            format!("The old entry in {path}, line {line}, was left as it is.")
        },
    );
}

pub(super) fn before_removal(apps: &[App], moved_data: bool, upgrade: bool) -> String {
    let names = names(apps);
    let verb = if apps.len() == 1 { "uses" } else { "use" };
    let mut text = if upgrade {
        format!("{names} {verb} the CortexKit plugin, and the older version doesn't know it. Going back to that version puts the old plugins back first.")
    } else {
        format!("{names} {verb} the CortexKit plugin. Removing CortexKit puts the old plugins back first.")
    };
    if moved_data {
        text.push('\n');
        text.push_str(MEMORIES);
    }
    text
}
