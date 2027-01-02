//! The setup screen's golden frames: one view per frame, as the setup
//! command fills it from the engine's events.

use ck_ui::setup::{
    AddCode, Checklist, ChecklistRow, Mark, Page, PasswordForm, Question, Row, SetupView, Tone,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Every setup frame, by golden name.
pub const FRAMES: [&str; 56] = [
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
    "setup-own-apps-small-search-80x24",
    "setup-own-apps-small-search-120x36",
    "setup-own-apps-new-search-80x24",
    "setup-own-apps-new-search-120x36",
    "setup-own-apps-vault-80x24",
    "setup-own-apps-vault-120x36",
    "setup-own-apps-move-80x24",
    "setup-own-apps-move-120x36",
    "setup-own-apps-better-search-80x24",
    "setup-own-apps-better-search-120x36",
    "setup-own-apps-project-plugins-80x24",
    "setup-own-apps-project-plugins-120x36",
    "setup-own-apps-project-models-80x24",
    "setup-own-apps-project-models-120x36",
    "setup-add-starting-80x24",
    "setup-add-starting-120x36",
    "setup-add-code-80x24",
    "setup-add-code-120x36",
    "setup-add-code-no-room-70x24",
    "setup-add-allow-120x36",
    "setup-add-last-80x24",
    "setup-add-last-120x36",
    "setup-add-last-waits-120x36",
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
        header: "This installs CortexKit: 6 parts, about 64 MB to download.".into(),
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

fn own_apps_view(scenario: &str) -> SetupView {
    let mut view = SetupView {
        header: "This installs CortexKit: 10 parts, about 80 MB to download.".into(),
        rows: [
            "CortexKit",
            "Credential Vault",
            "CortexKit account",
            "Code Tools",
            "Context and Memory Manager",
            "Third-Party Harnesses",
            "AI Model Routing",
            "Fonsos and Projects",
            "Service Connections",
            "Model Catalog",
        ]
        .into_iter()
        .map(|name| Row {
            name: name.into(),
            mark: Mark::Done,
            text: "installed".into(),
        })
        .collect(),
        ..SetupView::default()
    };
    let engine = "Install the Local AI Engine (2480 MB)";
    let better = vec!["Better results, and other languages than English.".into()];
    let search = "Finds code by what it does, not only by its exact words. Everything runs on this computer.";
    view.question = Some(match scenario {
        "small-search" => Question::paragraphs("Search by meaning", &[search, "Your plugin has this already."], &["Keep it as it is", engine])
            .with_choice_details(vec![vec!["A small model, best with English text. No download.".into()], better]),
        "new-search" => Question::paragraphs("Search by meaning", &[search], &[engine, "Use a small model"])
            .with_choice_details(vec![better, vec!["Best with English text. About 110 MB, loaded with the first search.".into()]]),
        "vault" => Question::paragraphs("Your Credential Vault", &[
            "CortexKit keeps keys in one encrypted vault on this computer, for example the key of a search service.",
            "OpenCode and Pi keep their own sign-ins, as before.",
            "If you use Alfonso one day, your AI subscriptions and website logins go here, too.",
        ], &["Continue"]),
        "move" => Question::paragraphs("Move to the new plugin", &[
            "For OpenCode and Pi on this computer.",
            "One CortexKit plugin replaces the plugins for AFT and Magic Context. Your summaries, memories and notes move over. Your old database stays as it is, so you can go back.",
            "If you go back later, memories written after the move don't come along.",
        ], &["Continue", "Not now"]).with_choice_details(vec![vec![], vec![]]),
        "better-search" => {
            let mut question = Question::paragraphs("Better search by meaning", &[
            "Until now, AFT and Magic Context searched with a small model of their own, made for English. Now CortexKit's Local AI Engine does it for both, with two better models:",
            "• One finds code, memories and old chats by what they mean, in any language.",
            "• One puts the best results first. That's new.",
            "Your code, memories and old chats are indexed once more for the new model. That runs in the background, one project after the other, when you first open a chat there. It takes a few minutes for a small project, and an hour or more for a large one. Until it's done, search there finds exact words, as always.",
            "It's one download of about 2.4 GB. Everything runs on this computer. Your text never leaves it, and it costs nothing.",
            ], &["Install both models (about 2.4 GB)", "Keep the small model for code. Memories and old chats are then found by exact words only."]).with_choice_details(vec![vec![], vec![]]);
            question.body.retain(|line| !line.is_empty());
            question
        }
        "project-plugins" => Question::paragraphs("Move to the new plugin", &[
            "/home/lee/code/.pi/settings.json, line 6, also loads an old CortexKit plugin. `ck` doesn't change files in a project. Remove the line, or chats in this project have both.",
        ], &["Continue"]).with_choice_details(vec![vec![]]),
        "project-models" => {
            view.checklist = Some(Checklist::new("Use the models that these projects name?", vec![
                "These projects have a settings file of their own that names models. Such a file can come from somebody else. Tick the projects whose models you want to use.".into(),
            ], ["/home/lee/code/first", "/home/lee/code/second"].into_iter().enumerate().map(|(index, name)| ChecklistRow {
                name: name.into(), detail: String::new(), ticked: index == 1, locked: false, requires: Vec::new(),
            }).collect()).with_detail_lines(vec![vec!["Summaries: example/first".into()], vec!["Summaries: example/second".into()]]));
            return view;
        }
        _ => panic!("unknown own-apps Setup frame {scenario}"),
    });
    view
}

pub fn view(name: &str) -> SetupView {
    use Mark::*;
    let done = (Done, "installed");
    let running = (Done, "installed, running");
    let mut view = base();
    if let Some(scenario) = name.strip_prefix("setup-checklist-") {
        return checklist_view(scenario.split_once('-').unwrap().0);
    }
    if let Some(scenario) = name.strip_prefix("setup-own-apps-") {
        return own_apps_view(scenario.rsplit_once('-').unwrap().0);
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
            view.header = "This removes CortexKit: 6 parts.".into();
            view.rows = rows([(Planned, "will remove"); 6]);
            view.question = Some(Question::new(
                "Remove CortexKit?",
                &[KEPT],
                &["Remove", "Cancel"],
            ));
        }
        "setup-uninstall-summary-80x24" => {
            view.header = "This removes CortexKit: 6 parts.".into();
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
                ("Join your other computers: pair with Build box / choose the main computer. Run `ck setup join` to finish.", Tone::Plain),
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
        // The words are those of `ck_hub_setup::add_computer` in subc-core.
        _ if name.starts_with("setup-add-") => view.page = Some(add_page(name)),
        "setup-join-sign-in-120x36"
        | "setup-join-pair-120x36"
        | "setup-join-choose-hub-120x36"
        | "setup-join-hub-120x36" => {
            view.rows = rows([running, done, done, done, done, done]);
            view.question = Some(match name {
                "setup-join-sign-in-120x36" => Question::new("Sign in to join", &["Sign in to your CortexKit account now to join your other computers?"], &["Sign in now", "Skip for now"]),
                "setup-join-pair-120x36" => Question::new("Pair with a computer", &["Pair with Build box (Linux) now?", "On Build box, open the Alfonso app's Computers screen or run `ck callosum pair --computer \"New Mac\"`, then confirm the same 6-digit code on both computers."], &["Pair now", "Skip"]),
                "setup-join-choose-hub-120x36" => Question::new("Choose your main computer", &["Which of your computers is the main computer?"], &["Build box", "Studio PC", "Skip"]),
                _ => Question::new("Keep your computers in sync", &["Use Build box as the main computer of this one?"], &["Use it", "Skip"]),
            });
        }
        "setup-model-question-80x24" | "setup-model-progress-80x24" => {
            let asking = name == "setup-model-question-80x24";
            view.header = "This installs CortexKit: 1 part, about 24 MB to download.".into();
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

fn add_page(name: &str) -> Page {
    let with_code = ["Sign in instead", "Later"];
    let mut page = Page::new("Add this computer", &[], &with_code);
    let lines: &[&str] = match name {
        "setup-add-starting-80x24" | "setup-add-starting-120x36" => &["Getting a code…"],
        "setup-add-allow-120x36" => &["Now allow it on your device."],
        "setup-add-last-80x24" | "setup-add-last-120x36" => &[
            "Continue only if this is your account. Until then nothing is shared.",
            "",
            "It will work with:",
            "  mac-studio",
            "  server",
            "  and computers that you add later",
        ],
        "setup-add-last-waits-120x36" => &[
            "Continue only if this is your account. Until then nothing is shared.",
            "For your safety it works with your other computers from 18:42.",
            "",
            "It will work with:",
            "  mac-studio",
            "  and computers that you add later",
        ],
        _ => {
            page.code = Some(AddCode::new(
                "471183025519",
                "https://cortexkit.io/add#4711.SAMPLE1NOTAREALCODEAAAAAAAAAAAAAAAAAAAAAAAA",
            ));
            &[]
        }
    };
    page.lines = lines.iter().map(|line| line.to_string()).collect();
    if name.starts_with("setup-add-last-") {
        page.lead =
            Some("This computer is added to olga@example.com's account, allowed on iPhone.".into());
        page.choices = vec!["Continue".into(), "That's wrong: undo it".into()];
    }
    page
}
