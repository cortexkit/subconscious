use std::{
    io::{self, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use ck_ui::setup::{Checklist, ChecklistRow, Question as ScreenQuestion};
use serde_json::Value;
use subc_core::setup::{
    own_apps::{Event, Presentation, Question, SearchKey},
    presentation::SetupSession,
};
use tokio::time;

pub(super) struct Ui<'a> {
    session: Option<&'a SetupSession>,
    terminal: bool,
    json: bool,
    stopped: Arc<AtomicBool>,
    notices: Mutex<Vec<String>>,
}

impl<'a> Ui<'a> {
    pub(super) fn new(session: Option<&'a SetupSession>, terminal: bool, json: bool) -> Self {
        Self {
            session,
            terminal,
            json,
            stopped: Arc::new(AtomicBool::new(false)),
            notices: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn take_notices(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .notices
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    pub(super) async fn interrupt(&self) {
        let stopped = async {
            while !self.stopped.load(Ordering::Relaxed)
                && !self.session.is_some_and(SetupSession::choice_stopping)
            {
                time::sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::select! {
            () = stopped => (),
            () = ctrl_c() => (),
        }
    }
}

async fn ctrl_c() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

impl Presentation for Ui<'_> {
    fn terminal(&self) -> bool {
        self.terminal
    }

    fn can_ask(&self) -> bool {
        self.terminal || self.session.and_then(SetupSession::stream).is_some()
    }

    async fn ask(&self, question: Question) -> Option<Vec<usize>> {
        if let Some(stream) = self.session.and_then(SetupSession::stream).cloned() {
            return tokio::task::spawn_blocking(move || stream.ask_connect(question))
                .await
                .ok()
                .flatten();
        }
        if let Some(screen) = self.session.and_then(SetupSession::screen) {
            screen.follow_up_progress(Vec::new());
            let (question, checklist) = screen_question(question);
            return match checklist {
                Some(checklist) => screen.ask_checklist(checklist),
                None => screen.ask(question).map(|answer| vec![answer]),
            };
        }
        tokio::task::spawn_blocking(move || terminal_question(question))
            .await
            .ok()
            .flatten()
    }

    async fn ask_move(&self, mut question: Question, apps: &[&str]) -> Option<Vec<usize>> {
        if self.session.and_then(SetupSession::screen).is_some() {
            question
                .body
                .insert(0, format!("For {} on this computer.", apps.join(" and ")));
        }
        self.ask(question).await
    }

    async fn search_key(&self, environment: &str) -> Option<SearchKey> {
        if !self.terminal || self.session.and_then(SetupSession::stream).is_some() {
            return None;
        }
        let environment = environment.to_owned();
        let stopped = Arc::clone(&self.stopped);
        let terminal = match self.session {
            Some(session) => session.release_terminal().ok()?,
            None => None,
        };
        let answer = tokio::task::spawn_blocking(move || {
            let answer = masked_key(&environment, &stopped);
            if let Some(terminal) = terminal {
                terminal.take_back().ok()?;
            }
            answer
        })
        .await
        .ok()
        .flatten();
        if self.stopped.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        answer
    }

    fn show_chat_report(&self) -> bool {
        !self.json && self.session.and_then(SetupSession::stream).is_none()
    }

    fn event(&self, event: Event) {
        let kind = match &event {
            Event::ConnectWaiting { .. } => "connect_waiting",
            Event::ConnectProgress { .. } => "connect_progress",
            Event::ConnectModelDownload { .. } => "connect_model_download",
            Event::ConnectProjectsLeft { .. } => "connect_projects_left",
            Event::Notice { .. } => "notice",
        };
        if let Some(stream) = self.session.and_then(SetupSession::stream) {
            if let Ok(Value::Object(mut members)) = serde_json::to_value(event) {
                members.remove("type");
                stream.send(kind, Value::Object(members));
            }
            return;
        }
        if let Some(screen) = self.session.and_then(SetupSession::screen) {
            let transient = matches!(
                event,
                Event::ConnectProgress { .. }
                    | Event::ConnectWaiting { .. }
                    | Event::ConnectModelDownload { .. }
            );
            let downloading = matches!(event, Event::ConnectModelDownload { .. });
            let mut lines = event_lines(event, true);
            if downloading && lines.is_empty() {
                lines.push("Downloading the search models…".into());
            }
            if transient {
                if !lines.is_empty() {
                    screen.follow_up_progress(lines);
                }
            } else {
                screen.follow_up_progress(Vec::new());
                for line in lines {
                    screen.important(&line);
                }
            }
        } else if !self.json {
            // `ck connect` and `ck disconnect` have no session of Setup.
            for line in event_lines(event, self.session.is_some()) {
                eprintln!("{line}");
            }
        } else if let Event::Notice { text } = event {
            self.notices
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(text);
        }
    }
}

fn screen_question(question: Question) -> (ScreenQuestion, Option<Checklist>) {
    let labels: Vec<_> = question
        .choices
        .iter()
        .map(|choice| choice.label.as_str())
        .collect();
    let body: Vec<_> = question.body.iter().map(String::as_str).collect();
    let details = question
        .choices
        .iter()
        .map(|choice| choice.detail.clone())
        .collect();
    let mut screen = ScreenQuestion::paragraphs(question.title, &body, &labels);
    if matches!(question.kind, "connect_search" | "connect_move") && body.len() > 3 {
        // Leave room for the opening sentence even on a short terminal.
        screen.body.retain(|line| !line.is_empty());
    }
    if question.select_many {
        let rows = labels
            .into_iter()
            .map(|name| ChecklistRow {
                name: name.into(),
                detail: String::new(),
                ticked: false,
                locked: false,
                requires: Vec::new(),
            })
            .collect();
        let checklist =
            Checklist::new(question.title, screen.body.clone(), rows).with_detail_lines(details);
        (screen, Some(checklist))
    } else {
        (screen.with_choice_details(details), None)
    }
}

fn masked_key(environment: &str, stopped: &AtomicBool) -> Option<SearchKey> {
    use crossterm::{
        event::{self, Event as Input, KeyCode, KeyEventKind, KeyModifiers},
        terminal,
    };

    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
        }
    }
    const LIMIT: usize = 16 * 1024;
    terminal::enable_raw_mode().ok()?;
    let _restore = Restore;
    write!(io::stderr(), "Your search service takes its key from the variable {environment}, which isn't set here. Paste the key, or press Enter to add it later.\r\n").ok()?;
    let mut buffer = [0; LIMIT];
    let mut len = 0;
    let answer = loop {
        let Ok(input) = event::read() else { break None };
        match input {
            Input::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Enter => break Some(SearchKey::from_bytes(buffer[..len].to_vec())),
                KeyCode::Backspace => {
                    if let Some(ch) = std::str::from_utf8(&buffer[..len])
                        .ok()
                        .and_then(|line| line.chars().next_back())
                    {
                        buffer[len - ch.len_utf8()..len].fill(0);
                        len -= ch.len_utf8();
                    }
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    stopped.store(true, Ordering::Relaxed);
                    break None;
                }
                KeyCode::Char(ch) if !ch.is_control() && len + ch.len_utf8() <= LIMIT => {
                    ch.encode_utf8(&mut buffer[len..]);
                    len += ch.len_utf8();
                }
                _ => (),
            },
            _ => (),
        }
    };
    buffer.fill(0);
    answer
}

fn terminal_question(question: Question) -> Option<Vec<usize>> {
    let mut output = io::stderr().lock();
    writeln!(output, "{}", question.title).ok()?;
    for line in &question.body {
        writeln!(output, "{line}").ok()?;
    }
    for (index, row) in question.choices.iter().enumerate() {
        writeln!(output, "  {}. {}", index + 1, row.label).ok()?;
        for line in &row.detail {
            writeln!(output, "     {line}").ok()?;
        }
    }
    loop {
        write!(
            output,
            "{}",
            if question.select_many {
                "Continue: "
            } else {
                "Choose an answer [1]: "
            }
        )
        .ok()?;
        output.flush().ok()?;
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).ok()? == 0 {
            return None;
        }
        if answer.trim().is_empty() {
            return Some(if question.select_many {
                vec![]
            } else {
                vec![0]
            });
        }
        let indexes: Option<Vec<_>> = answer
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<usize>()
                    .ok()
                    .filter(|n| (1..=question.choices.len()).contains(n))
                    .map(|n| n - 1)
            })
            .collect();
        if let Some(indexes) = indexes.filter(|indexes| question.select_many || indexes.len() == 1)
        {
            return Some(indexes);
        }
    }
}

/// `setup`: these lines stand in a run of Setup.
fn event_lines(event: Event, setup: bool) -> Vec<String> {
    match event {
        Event::ConnectWaiting {
            apps,
            running,
            details,
        } => {
            let mut lines = vec![
                format!("Close {} to go on", apps.join(" and ")),
                "Still open:".into(),
            ];
            for line in details {
                lines.push(format!("• {line}"));
            }
            let who = if setup { "Setup" } else { "This" };
            let (they_are, them) = if apps.len() == 1 {
                ("the app is", "it")
            } else {
                ("they are", "them")
            };
            let mut line = format!("{who} waits, and goes on by itself when {they_are} closed.");
            if !running
                .iter()
                .any(|row| row.kind == subc_core::setup::own_apps::RunningKind::Service)
            {
                line.push_str(&format!(" It never closes {them} for you."));
            }
            lines.push(line);
            lines
        }
        Event::ConnectProgress {
            projects,
            chats,
            messages,
        } => {
            let mut lines = vec!["Moving your data".into()];
            let counts = [
                ("Projects", projects),
                ("Chats", chats),
                ("Messages", messages),
            ];
            let line = counts
                .iter()
                .filter_map(|(name, count)| {
                    count.map(|[done, total]| format!("{name} {done} of {total}"))
                })
                .collect::<Vec<_>>()
                .join(" · ");
            if !line.is_empty() {
                lines.push(line);
            }
            let command = if setup { "ck setup" } else { "ck connect" };
            lines.push(format!(
                "You can stop with Ctrl+C. The next `{command}` goes on from here."
            ));
            lines
        }
        Event::ConnectModelDownload {
            done_bytes: Some(done),
            total_bytes: Some(total),
        } => vec![subc_core::setup::presentation::model_download_progress_text(done, total)],
        Event::ConnectModelDownload { .. } => Vec::new(),
        Event::ConnectProjectsLeft { projects } => std::iter::once("left behind:".into())
            .chain(projects.into_iter().map(|project| format!("• {project}")))
            .collect(),
        Event::Notice { text } => vec![text],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_run_of_setup_speaks_of_setup() {
        let waiting = |apps: &[&'static str]| Event::ConnectWaiting {
            apps: apps.to_vec(),
            running: Vec::new(),
            details: apps.iter().map(|app| (*app).into()).collect(),
        };
        let progress = Event::ConnectProgress {
            projects: Some([1, 2]),
            chats: None,
            messages: None,
        };
        assert_eq!(
            event_lines(waiting(&["OpenCode"]), false).last().unwrap(),
            "This waits, and goes on by itself when the app is closed. It never closes it for you."
        );
        for event in [
            waiting(&["OpenCode"]),
            waiting(&["OpenCode", "Pi"]),
            progress,
        ] {
            let own = event_lines(event.clone(), false).join("\n");
            assert!(!own.to_lowercase().contains("setup"), "{own}");
            let setup = event_lines(event, true).join("\n");
            assert!(setup.to_lowercase().contains("setup"), "{setup}");
        }
    }
}
