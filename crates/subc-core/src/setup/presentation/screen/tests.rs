use super::*;
use crate::setup::presentation::{PartState, SetupPart, TerminalRenderer};
use cortexkit_test_support::ScratchDir;

fn part(component: Component, name: &str, bytes: u64) -> SetupPart {
    SetupPart {
        component,
        name: name.into(),
        planned: "would install".into(),
        download_bytes: bytes,
        limit: None,
        action: "install",
        version: None,
        from_version: None,
    }
}

fn renderer(scratch: &ScratchDir, verbose: bool) -> ScreenRenderer {
    let log = SetupLog::at(scratch.path().join("setup/setup-20261204T171500Z.log")).unwrap();
    ScreenRenderer::new(log, verbose)
}

fn started(renderer: &mut ScreenRenderer, dry_run: bool) {
    renderer.handle(SetupEvent::Started {
        parts: vec![
            part(Component::Core, "CortexKit (subconscious)", 12_000_000),
            part(Component::Broca, "Model Runner (broca)", 8_000_000),
            part(
                Component::Cerebellum,
                "Browser and Computer Use (cerebellum)",
                4_000_000,
            ),
        ],
        total_download_bytes: 24_000_000,
        dry_run,
        removing: false,
    });
}

fn view(renderer: &ScreenRenderer) -> SetupView {
    let mut view = SetupView::default();
    renderer.fill(&mut view);
    view
}

fn rows(view: &SetupView) -> Vec<(Mark, &str)> {
    view.rows
        .iter()
        .map(|row| (row.mark, row.text.as_str()))
        .collect()
}

fn details(renderer: &ScreenRenderer) -> String {
    details_line(renderer.log_path())
}

#[test]
fn setup_summary_does_not_count_work_that_never_finished() {
    let scratch = ScratchDir::new("setup-summary-unfinished-download");
    let mut screen = renderer(&scratch, false);
    let path = scratch.path().join("stream.jsonl");
    let stream =
        super::super::SetupStream::new(std::fs::File::create(&path).unwrap(), None, false, false);
    let events = [
        SetupEvent::Started {
            parts: vec![
                part(Component::Core, "CortexKit", 0),
                part(Component::Claustrum, "Credential Vault", 0),
                part(Component::AlfonsoDesktop, "Alfonso", 112_000_000),
            ],
            total_download_bytes: 112_000_000,
            dry_run: false,
            removing: false,
        },
        SetupEvent::Part {
            component: Component::Core,
            state: PartState::Done {
                result: "already current".into(),
            },
        },
        SetupEvent::Part {
            component: Component::AlfonsoDesktop,
            state: PartState::Working {
                phrase: "downloading".into(),
            },
        },
        SetupEvent::Summary {
            settings_path: "subc.jsonc".into(),
        },
    ];
    stream.with_test_events(|| {
        for event in events {
            screen.handle(event.clone());
            super::super::emit(event);
        }
    });
    let lines = view(&screen).summary.unwrap();
    assert_eq!(
        lines[0].0,
        "Not finished: 1 of 3 parts are installed and healthy."
    );
    assert!(lines
        .iter()
        .any(|(line, _)| line.contains("Alfonso: Setup did not finish")));
    assert!(lines
        .iter()
        .any(|(line, _)| line.contains("Credential Vault: Setup did not reach")));
    assert_eq!(stream.finish(0), 1);
    let json = std::fs::read_to_string(path).unwrap();
    assert!(json.contains("Alfonso: Setup did not finish"), "{json}");
    let end: serde_json::Value = serde_json::from_str(json.lines().last().unwrap()).unwrap();
    assert_eq!(end["type"], "end");
    assert_eq!(end["exit_code"], 1);
}

#[test]
fn only_an_interactive_terminal_gets_the_full_screen() {
    assert!(full_screen_wanted(true, true, false, false, None));
    assert!(full_screen_wanted(true, true, false, false, Some("xterm")));
    // Anything a person can't both see and answer keeps the plain renderer
    // and its goldens.
    assert!(!full_screen_wanted(false, true, false, false, None));
    assert!(!full_screen_wanted(true, false, false, false, None));
    assert!(!full_screen_wanted(false, false, false, false, None));
    assert!(!full_screen_wanted(true, true, true, false, None));
    assert!(!full_screen_wanted(true, true, false, true, None));
    assert!(!full_screen_wanted(true, true, false, false, Some("dumb")));
}

#[cfg(unix)]
mod terminal_handoff;

#[test]
fn model_question_shows_both_sizes_and_defaults_to_the_recommendation() {
    let question = model_download_question(&[
        SearchModelChoice {
            label: "Any language",
            bytes: 2_406_021_959,
            models: "Qwen3 Embedding 0.6B + Qwen3 Reranker 0.6B, from huggingface.co, published by Qwen (Alibaba Cloud).".into(),
            has_reranker: true,
        },
        SearchModelChoice {
            label: "English only, smaller",
            bytes: 900_000_000,
            models: "GTE ModernBERT Base + GTE Reranker ModernBERT Base, from huggingface.co, published by Alibaba's NLP group.".into(),
            has_reranker: true,
        },
    ]);
    assert_eq!(question.title, "Search by meaning");
    assert_eq!(
        question.choices,
        [
            "Any language (recommended) — about 2.4 GB",
            "English only, smaller — about 900 MB",
            "Not now — search by exact words"
        ]
    );
    assert_eq!(question.selected, 0);
    assert!(question.body[0].contains("code search, memory and history search, and skill search"));
    assert!(question.body[1].contains("published by Qwen (Alibaba Cloud)"));
    assert!(question.body[2].contains("published by Alibaba's NLP group"));
    assert_eq!(
        question.body[3],
        "These models run on this computer. Your text never leaves it."
    );
}

#[test]
fn model_progress_stays_on_its_row_and_interrupt_says_it_continues() {
    let scratch = ScratchDir::new("setup-screen-model");
    let mut renderer = renderer(&scratch, false);
    renderer.handle(SetupEvent::Started {
        parts: vec![part(
            Component::Synapse,
            "Local AI Engine (synapse)",
            24_000_000,
        )],
        total_download_bytes: 24_000_000,
        dry_run: false,
        removing: false,
    });
    renderer.handle(SetupEvent::Part {
        component: Component::Synapse,
        state: PartState::ModelDownload {
            phrase: "downloading the model, 600 MB of 1.2 GB".into(),
        },
    });
    assert_eq!(
        rows(&view(&renderer)),
        [(Mark::Working, "downloading the model, 600 MB of 1.2 GB")]
    );
    assert!(renderer
        .interrupted_lines(true)
        .iter()
        .any(|line| line == MODEL_DOWNLOAD_CONTINUES));

    renderer.handle(SetupEvent::Part {
        component: Component::Synapse,
        state: PartState::Done {
            result: "model installed".into(),
        },
    });
    assert!(!renderer
        .interrupted_lines(true)
        .iter()
        .any(|line| line == MODEL_DOWNLOAD_CONTINUES));
}

#[test]
fn the_first_install_page_keeps_its_text_and_choices() {
    let scratch = ScratchDir::new("setup-first-install-page");
    let mut renderer = renderer(&scratch, false);
    started(&mut renderer, false);
    let question = confirm_question(false);

    assert_eq!(
        view(&renderer).header,
        "This installs CortexKit Stack (2 modules, download about 24 MB)."
    );
    assert_eq!(question.title, "Install CortexKit?");
    assert!(question.body.is_empty());
    assert_eq!(question.choices, ["Install", "Cancel"]);
}

#[test]
fn the_rows_show_the_plan_until_a_part_starts_then_change_in_place() {
    let scratch = ScratchDir::new("setup-screen-rows");
    let mut renderer = renderer(&scratch, false);
    let before = view(&renderer);
    assert_eq!(before.header, "");
    assert!(before.rows.is_empty());

    started(&mut renderer, false);
    let confirm = view(&renderer);
    assert_eq!(
        confirm.header,
        "This installs CortexKit Stack (2 modules, download about 24 MB)."
    );
    assert_eq!(confirm.rows[1].name, "Model Runner (broca)");
    assert_eq!(
        rows(&confirm),
        [(Mark::Planned, "will install"); 3],
        "before the confirmation, each row says what the plan will do"
    );

    renderer.handle(SetupEvent::Part {
        component: Component::Core,
        state: PartState::Done {
            result: "installed, running".into(),
        },
    });
    renderer.handle(SetupEvent::Part {
        component: Component::Broca,
        state: PartState::Working {
            phrase: "downloading".into(),
        },
    });
    let working = view(&renderer);
    assert_eq!(
        rows(&working),
        [
            (Mark::Done, "installed, running"),
            (Mark::Working, "downloading 8 MB"),
            (Mark::Waiting, "waiting"),
        ]
    );
    assert_eq!(working.rows.len(), 3, "rows change in place, never repeat");
    assert_eq!(working.summary, None);

    renderer.ensure_finished();
    assert_eq!(
        rows(&view(&renderer)),
        [
            (Mark::Done, "installed, running"),
            (Mark::Waiting, "not finished"),
            (Mark::Waiting, "not finished"),
        ],
        "the last page doesn't look as if something still goes on"
    );
}

#[test]
fn both_pages_of_another_run_keep_the_open_points_under_their_heading() {
    let opening = [
        "CortexKit is installed. Still open:",
        "- Recovery key",
        "- Local AI Engine",
        "Setup also repairs 2 parts.",
    ];
    let scratch = ScratchDir::new("setup-open-points");
    let mut screen = renderer(&scratch, false);
    let log = SetupLog::at(scratch.path().join("plain.log")).unwrap();
    let mut plain = TerminalRenderer::new(Vec::new(), log, true, true, false);
    let events = [
        SetupEvent::Opening {
            lines: opening.map(str::to_owned).into(),
        },
        SetupEvent::Started {
            parts: vec![part(Component::Core, "CortexKit", 0)],
            total_download_bytes: 0,
            dry_run: false,
            removing: false,
        },
    ];
    for event in events {
        screen.handle(event.clone());
        plain.handle(event);
    }
    let printed = String::from_utf8(plain.output().clone()).unwrap();
    let (above, parts) = printed.split_once("\n\n").unwrap();
    assert_eq!(above, format!("CortexKit setup\n{}", opening.join("\n")));
    assert!(parts.contains("CortexKit  will install"), "{printed}");

    // They stay there while the parts change.
    for state in [
        None,
        Some(PartState::Working {
            phrase: "configuring".into(),
        }),
    ] {
        if let Some(state) = state {
            screen.handle(SetupEvent::Part {
                component: Component::Core,
                state,
            });
        }
        let page = view(&screen);
        assert_eq!(page.header.lines().collect::<Vec<_>>(), opening);
        assert!(page.messages.is_empty(), "{:?}", page.messages);
    }
    screen.handle(SetupEvent::NothingChanged);
    assert_eq!(view(&screen).header, "");
}

#[test]
fn uninstall_question_names_only_the_vault_that_is_installed() {
    for (vault, sentence) in [
        (false, "Your chats and settings stay on this computer."),
        (
            true,
            "Your chats, settings and vault stay on this computer.",
        ),
    ] {
        let question = uninstall_question(vault);
        assert_eq!(question.title, "Remove CortexKit?");
        assert_eq!(question.choices, ["Remove", "Cancel"]);
        assert_eq!(question.body, [sentence]);
    }
}

#[test]
fn uninstall_screen_rows_distinguish_confirmation_and_dry_run() {
    for (dry_run, expected) in [(false, "will remove"), (true, "would remove")] {
        let scratch = ScratchDir::new("uninstall-screen-rows");
        let mut renderer = renderer(&scratch, false);
        let mut core = part(Component::Core, "CortexKit (subconscious)", 0);
        core.action = "remove";
        core.planned = "would remove".into();
        renderer.handle(SetupEvent::Started {
            parts: vec![core],
            total_download_bytes: 0,
            dry_run,
            removing: true,
        });
        assert_eq!(rows(&view(&renderer)), [(Mark::Planned, expected)]);
    }
}

#[test]
fn uninstall_screen_keeps_the_folders_and_changed_app_on_the_last_page() {
    let kept = [
        "  ~/.config/cortexkit",
        "Kept Alfonso because it was changed: ~/Applications/Alfonso.app",
    ];
    for started in [false, true] {
        let scratch = ScratchDir::new("uninstall-screen-summary");
        let mut renderer = renderer(&scratch, false);
        if started {
            renderer.handle(SetupEvent::Started {
                parts: vec![],
                total_download_bytes: 0,
                dry_run: false,
                removing: true,
            });
        }
        renderer.handle(SetupEvent::Notice {
            line: "retained after uninstall:".into(),
        });
        renderer.handle(SetupEvent::UninstallSummary {
            lines: kept.map(str::to_owned).into(),
        });
        if started {
            renderer.handle(SetupEvent::Summary {
                settings_path: "subc.jsonc".into(),
            });
        } else {
            renderer.ensure_finished();
        }
        let shown = view(&renderer);
        let summary = shown.summary.unwrap();
        for line in kept {
            assert!(summary.contains(&(line.into(), Tone::Plain)), "{summary:?}");
            assert!(renderer.closing_lines(false).contains(&line.into()));
        }
        assert!(!summary
            .iter()
            .any(|(line, _)| line == "retained after uninstall:"));
    }
}

#[test]
fn uninstall_summary_counts_only_parts_that_were_removed() {
    let scratch = ScratchDir::new("uninstall-summary-count");
    let mut renderer = renderer(&scratch, false);
    renderer.handle(SetupEvent::Started {
        parts: vec![
            part(Component::Core, "CortexKit", 0),
            part(Component::AlfonsoDesktop, "Alfonso", 0),
            part(Component::Cerebellum, "Browser and Computer Use", 0),
        ],
        total_download_bytes: 0,
        dry_run: false,
        removing: true,
    });
    for (component, result) in [
        (Component::Core, "removed"),
        (
            Component::AlfonsoDesktop,
            "kept: ~/Applications/Alfonso.app",
        ),
        (Component::Cerebellum, "partly removed; kept: /program"),
    ] {
        renderer.handle(SetupEvent::Part {
            component,
            state: PartState::Done {
                result: result.into(),
            },
        });
    }
    renderer.handle(SetupEvent::Summary {
        settings_path: "subc.jsonc".into(),
    });
    let count = "Done. 1 of 3 parts were removed.";
    assert_eq!(
        view(&renderer).summary.unwrap()[0],
        (count.into(), Tone::Plain)
    );
    assert!(renderer.closing_lines(false).contains(&count.into()));
}

#[test]
fn a_prompt_shows_its_panel_until_it_ends_and_asks_for_a_repaint() {
    let scratch = ScratchDir::new("setup-screen-prompt");
    let mut renderer = renderer(&scratch, false);
    started(&mut renderer, false);
    let sentence = "Your computer will ask for your password to set up the key vault.";
    renderer.handle(SetupEvent::Prompt {
        sentence: sentence.into(),
    });
    assert_eq!(view(&renderer).prompt.as_deref(), Some(sentence));
    assert!(!renderer.take_repaint());
    renderer.handle(SetupEvent::PromptEnded);
    assert_eq!(view(&renderer).prompt, None);
    assert!(renderer.take_repaint(), "the screen redraws every cell");
    assert!(!renderer.take_repaint());
    let log = std::fs::read_to_string(renderer.log_path()).unwrap();
    assert!(log.contains(sentence));
}

#[test]
fn notices_go_to_the_messages_and_log_lines_only_to_the_log() {
    let scratch = ScratchDir::new("setup-screen-messages");
    let mut renderer = renderer(&scratch, false);
    started(&mut renderer, false);
    renderer.handle(SetupEvent::Notice {
        line: "Message-bus hub: join your existing computers:".into(),
    });
    renderer.handle(SetupEvent::Log {
        line: "detailed engine output".into(),
    });
    let shown = view(&renderer);
    assert_eq!(
        shown.messages,
        ["Message-bus hub: join your existing computers:"]
    );
    assert_eq!(shown.rows.len(), 3);
    let log = std::fs::read_to_string(renderer.log_path()).unwrap();
    assert!(log.contains("detailed engine output"));
}

#[test]
fn a_failed_step_outside_the_plan_is_not_finished_either() {
    let scratch = ScratchDir::new("setup-screen-unfinished");
    let mut renderer = renderer(&scratch, false);
    started(&mut renderer, false);
    for component in [Component::Core, Component::Broca, Component::Cerebellum] {
        let state = PartState::Done {
            result: "installed, running".into(),
        };
        renderer.handle(SetupEvent::Part { component, state });
    }
    renderer.handle(SetupEvent::SummaryNote {
        line: "Safety level Balanced: failed".into(),
    });
    renderer.handle(SetupEvent::Unfinished);
    renderer.handle(SetupEvent::Summary {
        settings_path: PathBuf::from("/settings/subc.jsonc"),
    });
    let first = "Not finished: 3 of 3 parts are installed and healthy.";
    let summary = view(&renderer).summary.unwrap();
    assert_eq!(summary[0], (first.to_string(), Tone::Bad));
    assert_eq!(renderer.closing_lines(true)[0], first);
}

/// The summary takes the place of the messages, so an unfinished run says there
/// why it stopped.
#[test]
fn the_summary_of_an_unfinished_run_says_why() {
    let why = "It wasn't confirmed that it's you. Nothing was changed.";
    for unfinished in [true, false] {
        let scratch = ScratchDir::new("setup-screen-why");
        let mut renderer = renderer(&scratch, false);
        started(&mut renderer, false);
        renderer.handle(SetupEvent::Notice { line: why.into() });
        if unfinished {
            renderer.handle(SetupEvent::Unfinished);
        }
        renderer.handle(SetupEvent::Summary {
            settings_path: PathBuf::from("/settings/subc.jsonc"),
        });
        let summary = view(&renderer).summary.unwrap();
        assert_eq!(summary.iter().any(|(line, _)| line == why), unfinished);
        let closing = renderer.closing_lines(true);
        assert_eq!(closing.iter().filter(|line| *line == why).count(), 1);
    }
}

/// The page has a frame and wraps its lines, so a command can't be copied from it.
#[test]
fn a_command_to_copy_stands_whole_in_the_terminal_and_not_on_the_page() {
    let scratch = ScratchDir::new("setup-screen-command");
    let mut renderer = renderer(&scratch, false);
    started(&mut renderer, false);
    let command = "sudo /bin/sh -c '\nfirst\nsecond'";
    renderer.handle(SetupEvent::SummaryCommand {
        line: "Ask one to run this command:".into(),
        command: command.into(),
    });
    renderer.handle(SetupEvent::Summary {
        settings_path: PathBuf::from("/settings/subc.jsonc"),
    });
    let summary = view(&renderer).summary.unwrap();
    assert!(summary.iter().all(|(line, _)| !line.contains("sudo")));
    assert!(summary.iter().any(|(line, _)| line
        == "Ask one to run this command. It stands in the terminal when you close this page."));
    let closing = renderer.closing_lines(true).join("\n");
    assert!(
        closing.contains(&format!(
            "\n\nAsk one to run this command:\n\n{command}\n\n"
        )),
        "{closing}"
    );
}

#[test]
fn setup_summary_counts_healthy_parts_after_a_rolled_back_install() {
    let scratch = ScratchDir::new("setup-screen-part-not-installed");
    let mut renderer = renderer(&scratch, false);
    started(&mut renderer, false);
    let sentence = "Browser and Computer Use isn't installed. Run `ck setup` to try again.";
    for (component, state) in [
        (
            Component::Core,
            PartState::Done {
                result: "installed".into(),
            },
        ),
        (
            Component::Broca,
            PartState::Done {
                result: "installed".into(),
            },
        ),
        (
            Component::Cerebellum,
            PartState::InstallFailed {
                kept: false,
                sentence: sentence.into(),
            },
        ),
    ] {
        renderer.handle(SetupEvent::Part { component, state });
    }
    renderer.handle(SetupEvent::Summary {
        settings_path: PathBuf::from("/settings/subc.jsonc"),
    });
    assert!(!renderer.summary_incomplete());
    let lines = renderer.closing_lines(true);
    assert_eq!(lines[0], "Done. 2 of 3 parts are installed and healthy.");
    assert!(lines.iter().any(|line| line == sentence));
}

#[test]
fn the_summary_names_each_limited_and_failed_part_and_stays_in_the_terminal() {
    let scratch = ScratchDir::new("setup-screen-summary");
    let mut renderer = renderer(&scratch, false);
    started(&mut renderer, false);
    for (component, state) in [
        (
            Component::Core,
            PartState::Done {
                result: "installed, running".into(),
            },
        ),
        (
            Component::Broca,
            PartState::Failed {
                reason:
                    "The download failed. Check the network connection, then run ck setup again."
                        .into(),
            },
        ),
        (
            Component::Cerebellum,
            PartState::Limited {
                reason:
                    "installed; run ck upgrade, then ck setup, to refresh the Chrome extension."
                        .into(),
            },
        ),
    ] {
        renderer.handle(SetupEvent::Part { component, state });
    }
    renderer.important("Message-bus hub: join your existing computers:");
    renderer.handle(SetupEvent::Summary {
        settings_path: PathBuf::from("/settings/subc.jsonc"),
    });
    let details = details(&renderer);
    assert_eq!(
        view(&renderer).summary.unwrap(),
        [
            ("Not finished: 1 of 3 parts are installed and healthy.".to_string(), Tone::Bad),
            (
                "Model Runner (broca): The download failed. Check the network connection, then run ck setup again."
                    .into(),
                Tone::Bad
            ),
            (
                "Browser and Computer Use (cerebellum): installed; run ck upgrade, then ck setup, to refresh the Chrome extension."
                    .into(),
                Tone::Warn
            ),
            ("Your settings file is at /settings/subc.jsonc.".into(), Tone::Quiet),
            (details.clone(), Tone::Quiet),
        ]
    );
    assert_eq!(
        renderer.closing_lines(true),
        [
            "Message-bus hub: join your existing computers:".to_string(),
            String::new(),
            "Not finished: 1 of 3 parts are installed and healthy.".into(),
            "  ✗  Model Runner (broca)                   The download failed. Check the network connection, then run ck setup again.".into(),
            "  !  Browser and Computer Use (cerebellum)  installed; run ck upgrade, then ck setup, to refresh the Chrome extension.".into(),
            "Your settings file is at /settings/subc.jsonc.".into(),
            details,
        ]
    );
}

#[test]
fn a_dry_run_shows_the_plan_and_changes_nothing() {
    let scratch = ScratchDir::new("setup-screen-dry-run");
    let mut renderer = renderer(&scratch, true);
    started(&mut renderer, true);
    renderer.handle(SetupEvent::Log {
        line: "  1. would download and verify ck-broca".into(),
    });
    renderer.handle(SetupEvent::Summary {
        settings_path: PathBuf::from("/settings/subc.jsonc"),
    });
    let shown = view(&renderer);
    assert_eq!(
        shown.header,
        "This would install CortexKit Stack (2 modules, download about 24 MB)."
    );
    assert_eq!(rows(&shown), [(Mark::Planned, "would install"); 3]);
    let details = details(&renderer);
    assert_eq!(
        shown.summary.unwrap(),
        [
            ("Nothing was changed.".to_string(), Tone::Plain),
            (details.clone(), Tone::Quiet)
        ]
    );
    // --verbose keeps the detailed lines for after the screen closes.
    assert_eq!(
        renderer.closing_lines(true),
        [
            "  1. would download and verify ck-broca".to_string(),
            String::new(),
            "Nothing was changed.".into(),
            details,
        ]
    );
}

#[test]
fn a_run_that_stops_before_its_summary_still_names_the_log() {
    let scratch = ScratchDir::new("setup-screen-stopped");
    let mut renderer = renderer(&scratch, false);
    renderer.important("setup could not continue; nothing was installed");
    renderer.show_only("could not read the release index");
    renderer.ensure_finished();
    let shown = view(&renderer);
    let details = details(&renderer);
    assert_eq!(
        shown.messages,
        [
            "setup could not continue; nothing was installed",
            "could not read the release index"
        ]
    );
    assert_eq!(shown.summary.unwrap(), [(details.clone(), Tone::Quiet)]);
    // The error is the caller's to print; only the refusal stays.
    assert_eq!(
        renderer.closing_lines(true),
        [
            "setup could not continue; nothing was installed".to_string(),
            String::new(),
            details,
        ]
    );
}

#[test]
fn ctrl_c_leaves_each_rows_last_state_and_the_log() {
    let scratch = ScratchDir::new("setup-screen-interrupted");
    let mut renderer = renderer(&scratch, false);
    started(&mut renderer, false);
    renderer.handle(SetupEvent::Part {
        component: Component::Core,
        state: PartState::Done {
            result: "installed, running".into(),
        },
    });
    let details = details(&renderer);
    assert_eq!(
        renderer.interrupted_lines(false),
        [
            "  ok CortexKit (subconscious)               installed, running".to_string(),
            "  -  Model Runner (broca)                   waiting".into(),
            "  -  Browser and Computer Use (cerebellum)  waiting".into(),
            String::new(),
            details,
        ]
    );
}

#[test]
fn the_confirmation_is_a_choice_between_doing_it_and_cancelling() {
    assert_eq!(confirm_question(false).choices, ["Install", "Cancel"]);
    assert_eq!(confirm_question(true).choices, ["Remove", "Cancel"]);
    assert_eq!(confirm_question(false).selected, 0);
}

/// The question comes before the plan, so the screen has nothing else yet.
#[test]
fn the_app_question_fits_80_columns_and_starts_on_yes() {
    use ratatui::{buffer::Buffer, layout::Rect};

    let question = app_question(94_300_000);
    assert_eq!(question.choices[question.selected], "Yes");
    let view = SetupView {
        question: Some(question.clone()),
        ..Default::default()
    };
    let mut frame = Buffer::empty(Rect::new(0, 0, 80, 24));
    ck_ui::screens::setup::render(&mut frame, &view, ck_ui::Theme::dark());
    let screen: String = frame
        .content
        .as_chunks::<80>()
        .0
        .iter()
        .map(|row| {
            let row: String = row.iter().map(|cell| cell.symbol()).collect();
            format!("{}\n", row.trim_end())
        })
        .collect();

    let mut plain = Vec::new();
    let answer = crate::setup::presentation::ask_paragraph_question(
        &question,
        80,
        &mut b"\n".as_slice(),
        &mut plain,
    );
    assert_eq!(answer.unwrap(), Some(0));
    let plain = format!("{}\n", String::from_utf8(plain).unwrap());

    for (name, actual) in [("screen-80x24", screen), ("plain-80", plain)] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/golden/setup/app-question-{name}.txt"));
        let expected = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(actual, expected, "{name}:\n{actual}");
    }
}

/// The plain page and the full-screen one close with the same line.
#[test]
fn both_closing_pages_say_whether_settings_protection_is_on() {
    use crate::setup::settings_protection::TurnOn;

    for (outcome, words) in [
        (
            TurnOn::TurnedOn,
            "Settings protection is on: when a program or a Fonso changes CortexKit's settings, the change waits for your approval.",
        ),
        (
            TurnOn::NotStandard(vec!["Model Runner starts with a line that somebody added by hand.".into()]),
            "Settings protection is off. Turn it on in Alfonso: Settings, Settings protection. Model Runner starts with a line that somebody added by hand.",
        ),
        (
            TurnOn::NobodyToAsk("Set it up with `ck setup operator-prompt`.".into()),
            "Settings protection is off for now. Set it up with `ck setup operator-prompt`.",
        ),
    ] {
        let scratch = ScratchDir::new("setup-closing-protection");
        let events = || {
            let (on, reason) = outcome.state().unwrap();
            [
                SetupEvent::SettingsProtection {
                    on,
                    reason,
                    line: outcome.line(),
                },
                SetupEvent::Summary {
                    settings_path: PathBuf::from("/settings/subc.jsonc"),
                },
            ]
        };
        let mut screen = renderer(&scratch, false);
        started(&mut screen, false);
        events().into_iter().for_each(|event| screen.handle(event));
        let page = view(&screen).summary.unwrap();
        assert!(page.contains(&(words.to_owned(), Tone::Plain)), "{page:?}");
        assert!(screen.closing_lines(true).contains(&words.to_owned()));

        let log = SetupLog::at(scratch.path().join("plain.log")).unwrap();
        let mut plain = TerminalRenderer::new(Vec::new(), log, false, true, false);
        events().into_iter().for_each(|event| plain.handle(event));
        let shown = String::from_utf8(plain.output().clone()).unwrap();
        assert!(shown.lines().any(|line| line == words), "{shown}");
    }
}
