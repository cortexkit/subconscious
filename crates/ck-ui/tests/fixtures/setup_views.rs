//! The setup screen's golden frames: one view per frame, as the setup
//! command fills it from the engine's events.

use ck_ui::setup::{Mark, Question, Row, SetupView, Tone};

/// Every setup frame, by golden name.
pub const FRAMES: [&str; 9] = [
    "setup-confirm-120x36",
    "setup-working-120x36",
    "setup-question-120x36",
    "setup-prompt-120x36",
    "setup-limited-120x36",
    "setup-failed-120x36",
    "setup-summary-120x36",
    "setup-model-question-80x24",
    "setup-model-progress-80x24",
];

const NAMES: [&str; 6] = [
    "Daemon (subconscious)",
    "Credential Vault (claustrum)",
    "Model Runner (broca)",
    "Browser and Computer Use (cerebellum)",
    "Agent Coordination (prefrontal)",
    "Service Connections (plexus)",
];

const CHROME: &str = "installed; the agent browser stays off until Google Chrome is installed.";
const NETWORK: &str = "The download failed. Check the network connection, then run ck setup again.";
const JOINING: &str = "installed; joining your other computers is not finished. The steps follow.";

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

const SETTINGS: &str = "Settings were written to ~/.config/cortexkit/subc.jsonc.";
const DETAILS: &str = "Details: ~/.local/state/cortexkit/setup/setup-20261204T171500Z.log";

pub fn view(name: &str) -> SetupView {
    use Mark::*;
    let done = (Done, "installed");
    let running = (Done, "installed, running");
    let mut view = base();
    match name {
        "setup-confirm-120x36" => {
            view.rows = rows([
                (Planned, "would update 0.24.78 → 0.24.80"),
                (Planned, "would install"),
                (Planned, "would install"),
                (Planned, "would install"),
                (Planned, "would install"),
                (Planned, "would install"),
            ]);
            view.question = Some(Question::new(
                "Install CortexKit?",
                &[],
                &["Install", "Cancel"],
            ));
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
            view.prompt = Some("CortexKit will now ask you to approve GitHub agent policies so Service Connections can let your coding agents use them.".into());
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
            view.rows = rows([
                (Limited, JOINING),
                done,
                done,
                (Limited, CHROME),
                done,
                done,
            ]);
            view.messages = vec![
                "Message-bus hub: join your existing computers:".into(),
                "  1. On the new computer, run `ck callosum enroll`; approve the enrollment on an existing device.".into(),
                "  2. On each computer, run `ck callosum pair --computer <name of the other computer>`.".into(),
                "  3. On the new computer, run `ck hub join <hub computer>`.".into(),
            ];
            view.summary = summary(&[
                ("Done. 4 of 6 parts are installed and healthy.", Tone::Plain),
                (
                    "Daemon (subconscious): installed; joining your other computers is not finished. The steps follow.",
                    Tone::Warn,
                ),
                (
                    "Browser and Computer Use (cerebellum): installed; the agent browser stays off until Google Chrome is installed.",
                    Tone::Warn,
                ),
                (SETTINGS, Tone::Quiet),
                (DETAILS, Tone::Quiet),
            ]);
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
                let mut question = Question::new(
                    "Local AI Engine",
                    &["Download the local AI model for memory search (about 1.2 GB)?"],
                    &["Download", "Skip"],
                );
                question.selected = 1;
                view.question = Some(question);
            }
        }
        other => panic!("no setup frame named {other}"),
    }
    view
}
