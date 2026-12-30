use std::{
    io::{self, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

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
        tokio::task::spawn_blocking(move || terminal_question(question))
            .await
            .ok()
            .flatten()
    }

    async fn search_key(&self, environment: &str) -> Option<SearchKey> {
        if !self.terminal || self.session.and_then(SetupSession::stream).is_some() {
            return None;
        }
        let environment = environment.to_owned();
        let stopped = Arc::clone(&self.stopped);
        let answer = tokio::task::spawn_blocking(move || masked_key(&environment, &stopped))
            .await
            .ok()
            .flatten();
        if self.stopped.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        answer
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
        if !self.json {
            render(event);
        } else if let Event::Notice { text } = event {
            self.notices
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(text);
        }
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
    eprintln!("Your search service takes its key from the variable {environment}, which isn't set here. Paste the key, or press Enter to add it later.");
    terminal::enable_raw_mode().ok()?;
    let _restore = Restore;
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

fn render(event: Event) {
    match event {
        Event::ConnectWaiting { apps } => {
            eprintln!("Close {} to go on", apps.join(" and "));
            eprintln!("Still open:");
            for app in apps {
                eprintln!("• {app}");
            }
            eprintln!("Setup waits, and goes on by itself when they are closed. It never closes them for you.");
        }
        Event::ConnectProgress {
            projects,
            chats,
            messages,
        } => {
            eprintln!("Moving your data");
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
                eprintln!("{line}");
            }
            eprintln!("You can stop with Ctrl+C. The next `ck setup` goes on from here.");
        }
        Event::ConnectModelDownload {
            done_bytes: Some(done),
            total_bytes: Some(total),
        } => {
            eprintln!(
                "{}",
                subc_core::setup::presentation::model_download_progress_text(done, total)
            );
        }
        Event::ConnectModelDownload { .. } => (),
        Event::ConnectProjectsLeft { projects } => {
            eprintln!("left behind:");
            for project in projects {
                eprintln!("• {project}");
            }
        }
        Event::Notice { text } => eprintln!("{text}"),
    }
}
