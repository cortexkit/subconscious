//! The setup screen's golden frames: one view per frame, as the setup
//! command fills it from the engine's events.

use ck_ui::setup::{Checklist, ChecklistRow, Mark, PasswordForm, Question, Row, SetupView, Tone};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Every setup frame, by golden name.
pub const FRAMES: [&str; 33] = [
    "setup-confirm-120x36",
    "setup-open-points-120x40",
    "setup-open-points-80x24",
    "setup-uninstall-confirm-80x24",
    "setup-uninstall-summary-80x24",
    "setup-working-120x36",
    "setup-question-120x36",
    "setup-prompt-120x36",
    "setup-limited-120x36",
    "setup-failed-120x36",
    "setup-summary-120x36",
    "setup-protection-on-120x36",
    "setup-protection-not-standard-120x36",
    "setup-protection-nobody-to-ask-120x36",
    "setup-model-question-80x24",
    "setup-model-progress-80x24",
    "setup-join-sign-in-120x36",
    "setup-join-pair-120x36",
    "setup-join-choose-hub-120x36",
    "setup-join-hub-120x36",
    "setup-password-120x36",
    "setup-password-80x24",
    "setup-password-short-80x24",
    "setup-unlock-120x36",
    "setup-kept-vault-120x36",
    "setup-unlock-forgotten-80x24",
    "setup-kept-vault-forgotten-80x24",
    "setup-checklist-tick-100x30",
    "setup-checklist-untick-100x30",
    "setup-checklist-locked-100x30",
    "setup-checklist-tick-160x40",
    "setup-checklist-untick-160x40",
    "setup-checklist-locked-160x40",
];

const NAMES: [&str; 6] = [
    "CortexKit (subconscious)",
    "Credential Vault (claustrum)",
    "Model Runner (broca)",
    "Browser and Computer Use (cerebellum)",
    "Agent Coordination (prefrontal)",
    "Service Connections (plexus)",
];

/// Every part of an installation, as a second run lists them.
const INSTALLED: [&str; 21] = [
    "CortexKit",
    "Credential Vault",
    "Message Bus",
    "Model Runner",
    "Code Tools",
    "Browser and Computer Use",
    "Agent Coordination",
    "Service Connections",
    "Connected Devices",
    "CortexKit account",
    "Local AI Engine",
    "Magic Context",
    "Scheduler",
    "Web Search",
    "Backup and Restore",
    "Notifications",
    "Files",
    "Terminal",
    "Skills",
    "Tool Gateway",
    "Alfonso",
];

const CHROME: &str = "installed; the agent browser stays off until Google Chrome is installed.";
const PROTECTION_ON: &str = "Settings protection is on: when a program or a Fonso changes CortexKit's settings, the change waits for your approval.";
const PROTECTION_NOT_STANDARD: &str = "Settings protection is off. Turn it on in Alfonso: Settings, Settings protection. Model Runner starts with a line that somebody added by hand.";
const PROTECTION_NOBODY: &str = "Settings protection is off for now. CortexKit can't ask whether it's you yet. Set it up with `ck setup operator-prompt`. It needs your administrator password once.";
const NETWORK: &str = "The download failed. Check the network connection, then run ck setup again.";

fn rows(states: [(Mark, &str); 6]) -> Vec<Row> {
    NAMES
        .iter()
        .zip(states)
        .map(|(name, (mark, text))| Row {
            name: name.to_string(),
            mark,
            text: text.to_string(),
        })
        .collect()
}

fn base() -> SetupView {
    SetupView {
        header: "This installs CortexKit Stack (5 modules, download about 64 MB).".into(),
        tick: 3,
        ..SetupView::default()
    }
}

fn summary(lines: &[(&str, Tone)]) -> Option<Vec<(String, Tone)>> {
    Some(
        lines
            .iter()
            .map(|(line, tone)| (line.to_string(), *tone))
            .collect(),
    )
}

const SETTINGS: &str = "Your settings file is at ~/.config/cortexkit/subc.jsonc.";
const DETAILS: &str = "Details: ~/.local/state/cortexkit/setup/setup-20261204T171500Z.log";
const KEPT: &str = "Your chats, settings and vault stay on this computer.";

pub fn view(name: &str) -> SetupView {
    use Mark::*;
    let done = (Done, "installed");
    let running = (Done, "installed, running");
    let mut view = base();
    if let Some(scenario) = name.strip_prefix("setup-checklist-") {
        return checklist_view(scenario.split_once('-').unwrap().0);
    }
    match name {
        "setup-confirm-120x36" => {
            view.rows = rows([
                (Planned, "will update 0.24.78 → 0.24.80"),
                (Planned, "will install"),
                (Planned, "will install"),
                (Planned, "will install"),
                (Planned, "will install"),
                (Planned, "will install"),
            ]);
            view.question = Some(Question::new(
                "Install CortexKit?",
                &[],
                &["Install", "Cancel"],
            ));
        }
        "setup-open-points-120x40" | "setup-open-points-80x24" => {
            view.header = "CortexKit is installed. Still open:\n- Recovery key\n- Local AI Engine\nSetup also repairs 2 parts.".into();
            view.rows = INSTALLED
                .iter()
                .enumerate()
                .map(|(index, name)| Row {
                    name: name.to_string(),
                    mark: Planned,
                    text: if index % 5 == 3 {
                        "already current"
                    } else {
                        "will configure"
                    }
                    .into(),
                })
                .collect();
            view.question = Some(Question::new(
                "Continue setup?",
                &[],
                &["Continue", "Cancel"],
            ));
        }
        "setup-uninstall-confirm-80x24" => {
            view.header = "This removes CortexKit Stack (5 modules).".into();
            view.rows = rows([(Planned, "will remove"); 6]);
            view.question = Some(Question::new(
                "Remove CortexKit?",
                &[KEPT],
                &["Remove", "Cancel"],
            ));
        }
        "setup-uninstall-summary-80x24" => {
            view.header = "This removes CortexKit Stack (5 modules).".into();
            view.rows = rows([(Done, "removed"); 6]);
            view.rows.push(Row {
                name: "Alfonso".into(),
                mark: Done,
                text: "kept: ~/Applications/Alfonso.app".into(),
            });
            view.summary = summary(&[
                ("Done. 6 of 7 parts were removed.", Tone::Plain),
                (KEPT, Tone::Plain),
                ("  ~/.local/share/cortexkit", Tone::Plain),
                ("  ~/.config/cortexkit", Tone::Plain),
                ("  ~/.local/state/cortexkit", Tone::Plain),
                ("To delete them too, delete these folders. Your chats and every saved key go with them.", Tone::Plain),
                ("Kept Alfonso because it was changed: ~/Applications/Alfonso.app", Tone::Plain),
                (DETAILS, Tone::Quiet),
            ]);
        }
        "setup-working-120x36" => {
            view.rows = rows([
                running,
                done,
                (Working, "downloading 8 MB"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
            ]);
        }
        "setup-question-120x36" => {
            view.rows = rows([running, done, done, done, done, done]);
            let mut question = Question::new(
                "Your computers",
                &["Is this your first CortexKit computer, or are you adding one to computers you already have?"],
                &[
                    "This is my first CortexKit computer",
                    "Add this computer to my other computers",
                ],
            );
            question.selected = 1;
            view.question = Some(question);
        }
        "setup-prompt-120x36" => {
            view.rows = rows([running, done, done, done, done, (Working, "configuring")]);
            view.prompt = Some("CortexKit will now ask you to approve GitHub Fonso policies so Service Connections can let your coding agents use them.".into());
        }
        "setup-limited-120x36" => {
            view.rows = rows([
                running,
                done,
                done,
                (Limited, CHROME),
                (Working, "starting"),
                (Waiting, "waiting"),
            ]);
        }
        "setup-failed-120x36" => {
            view.rows = rows([
                running,
                done,
                (Failed, NETWORK),
                done,
                (Working, "writing settings"),
                (Waiting, "waiting"),
            ]);
        }
        "setup-summary-120x36" => {
            view.rows = rows([running, done, done, (Limited, CHROME), done, done]);
            view.summary = summary(&[
                ("Done. 5 of 6 parts are installed and healthy.", Tone::Plain),
                (
                    "Browser and Computer Use (cerebellum): installed; the agent browser stays off until Google Chrome is installed.",
                    Tone::Warn,
                ),
                ("Join your other computers: pair with Build box / join the hub. Run `ck setup join` to finish.", Tone::Plain),
                (SETTINGS, Tone::Quiet),
                (DETAILS, Tone::Quiet),
            ]);
        }
        // How the closing page speaks about settings protection. The words are
        // those of `settings_protection` in subc-core.
        "setup-protection-on-120x36"
        | "setup-protection-not-standard-120x36"
        | "setup-protection-nobody-to-ask-120x36" => {
            view.rows = rows([running, done, done, done, done, done]);
            view.summary = summary(&[
                ("Done. 6 of 6 parts are installed and healthy.", Tone::Good),
                (
                    match name {
                        "setup-protection-on-120x36" => PROTECTION_ON,
                        "setup-protection-not-standard-120x36" => PROTECTION_NOT_STANDARD,
                        _ => PROTECTION_NOBODY,
                    },
                    Tone::Plain,
                ),
                (SETTINGS, Tone::Quiet),
                (DETAILS, Tone::Quiet),
            ]);
        }
        "setup-join-sign-in-120x36"
        | "setup-join-pair-120x36"
        | "setup-join-choose-hub-120x36"
        | "setup-join-hub-120x36" => {
            view.rows = rows([running, done, done, done, done, done]);
            view.question = Some(match name {
                "setup-join-sign-in-120x36" => Question::new("Sign in to join", &["Sign in to your CortexKit account now to join your other computers?"], &["Sign in now", "Skip for now"]),
                "setup-join-pair-120x36" => Question::new("Pair with a computer", &["Pair with Build box (Linux) now?", "On Build box, open the Alfonso app's Computers screen or run `ck callosum pair --computer \"New Mac\"`, then confirm the same 6-digit code on both computers."], &["Pair now", "Skip"]),
                "setup-join-choose-hub-120x36" => Question::new("Choose the hub computer", &["Which paired computer holds your message hub?"], &["Build box", "Studio PC", "Skip"]),
                _ => Question::new("Join the message hub", &["Use Build box's message hub for this computer?"], &["Join the hub", "Skip"]),
            });
        }
        "setup-model-question-80x24" | "setup-model-progress-80x24" => {
            let asking = name == "setup-model-question-80x24";
            view.header = "This installs CortexKit Stack (1 module, download about 24 MB).".into();
            view.rows = vec![Row {
                name: "Local AI Engine (synapse)".into(),
                mark: if asking { Done } else { Working },
                text: if asking {
                    "installed".into()
                } else {
                    "downloading the model, 600 MB of 1.2 GB".into()
                },
            }];
            if asking {
                view.question = Some(Question::new(
                    "Search by meaning",
                    &[
                        "Your Fonsos can find code, memories, notes and skills by what they mean, not only by exact words. It's used by code search, memory and history search, and skill search.",
                        "Any language: Qwen3 Embedding 0.6B + Qwen3 Reranker 0.6B, from huggingface.co, published by Qwen (Alibaba Cloud).",
                        "English only, smaller: GTE ModernBERT Base + GTE Reranker ModernBERT Base, from huggingface.co, published by Alibaba's NLP group.",
                        "These models run on this computer. Your text never leaves it.",
                    ],
                    &["Any language (recommended) — about 2.4 GB", "English only, smaller — about 900 MB", "Not now — search by exact words"],
                ));
            }
        }
        "setup-password-120x36" | "setup-password-80x24" | "setup-password-short-80x24" => {
            view.rows = rows([
                running,
                (Working, "protecting credentials"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
            ]);
            let mut form = PasswordForm::choose_for_vault();
            form.paste("correct");
            if name != "setup-password-short-80x24" {
                form.paste(" horse");
            }
            form.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            if name != "setup-password-short-80x24" {
                form.paste("corr");
            }
            view.password = Some(form.page());
        }
        "setup-unlock-120x36" => {
            view.header.clear();
            let form = PasswordForm::unlock_vault().with_status(ck_ui::setup::PASSWORD_WRONG);
            view.password = Some(form.page());
        }
        "setup-kept-vault-120x36" => {
            view.rows = rows([
                running,
                (Working, "protecting credentials"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
            ]);
            let mut form = PasswordForm::unlock_kept_vault();
            form.paste("correct horse");
            view.password = Some(form.page());
        }
        "setup-unlock-forgotten-80x24" => {
            view.header.clear();
            let note = [
                "Forgot it? You need your recovery key. In another terminal, run:",
                "  ck module stop claustrum",
                "  ck auth recover --data-dir ~/.local/share/cortexkit/claustrum",
                "  ck module start claustrum",
                "No recovery key? Run `ck setup` in a terminal. There you can start from the beginning.",
            ]
            .map(String::from);
            let form = PasswordForm::unlock_vault()
                .with_status(ck_ui::setup::PASSWORD_WRONG)
                .with_note(&note);
            view.password = Some(form.page());
        }
        "setup-kept-vault-forgotten-80x24" => {
            view.rows = rows([
                running,
                (Working, "protecting credentials"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
                (Waiting, "waiting"),
            ]);
            let note = [
                "Forgot it? You need your recovery key. Run this in another terminal while Setup waits here:",
                "  ck auth recover --data-dir ~/.local/share/cortexkit/claustrum",
                "No recovery key? Run `ck setup` in a terminal. There you can start from the beginning.",
            ]
            .map(String::from);
            let form = PasswordForm::unlock_kept_vault()
                .with_status(ck_ui::setup::PASSWORD_WRONG)
                .with_note(&note);
            view.password = Some(form.page());
        }
        other => panic!("no setup frame named {other}"),
    }
    view
}

fn checklist_view(scenario: &str) -> SetupView {
    let rows = [
        (NAMES[0], "installed", true, vec![]),
        (NAMES[1], "installed", true, vec![]),
        ("Memory Search (entorhinal)", "12 MB", false, vec![]),
        (NAMES[5], "8 MB", false, vec![2]),
    ]
    .into_iter()
    .map(|(name, detail, locked, requires)| ChecklistRow {
        name: name.into(),
        detail: detail.into(),
        locked,
        ticked: locked,
        requires,
    })
    .collect();
    let mut view = SetupView {
        checklist: Some(Checklist::new("Choose modules", vec![], rows)),
        ..SetupView::default()
    };
    let keys: &[KeyCode] = match scenario {
        "tick" => &[KeyCode::Down, KeyCode::Char(' ')],
        "untick" => &[
            KeyCode::Down,
            KeyCode::Char(' '),
            KeyCode::Up,
            KeyCode::Char(' '),
        ],
        "locked" => &[KeyCode::Up, KeyCode::Char(' ')],
        _ => panic!("unknown checklist scenario {scenario}"),
    };
    for &key in keys {
        view.key(KeyEvent::new(key, KeyModifiers::NONE));
    }
    view
}
