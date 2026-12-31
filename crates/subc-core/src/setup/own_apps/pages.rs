use std::{collections::BTreeSet, path::Path};

use serde::Serialize;

use super::{
    driver::{Interaction, Search},
    protocol::{self, Refusal},
    record::Claim,
    work::{app_name, RunningApp, Waiting},
};

#[derive(Serialize)]
pub struct Question {
    pub kind: &'static str,
    pub title: &'static str,
    pub body: Vec<String>,
    pub choices: Vec<Choice>,
    pub select_many: bool,
}

#[derive(Serialize)]
pub struct Choice {
    pub label: String,
    pub detail: Vec<String>,
}

impl Choice {
    pub(super) fn label(label: &str) -> Self {
        Self {
            label: label.into(),
            detail: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    ConnectWaiting {
        apps: Vec<&'static str>,
        running: Vec<RunningApp>,
        details: Vec<String>,
    },
    ConnectProgress {
        projects: Option<[u64; 2]>,
        chats: Option<[u64; 2]>,
        messages: Option<[u64; 2]>,
    },
    ConnectModelDownload {
        done_bytes: Option<u64>,
        total_bytes: Option<u64>,
    },
    ConnectProjectsLeft {
        projects: Vec<String>,
    },
    Notice {
        text: String,
    },
}

#[allow(async_fn_in_trait)]
pub trait Presentation {
    /// There is a local terminal, as distinct from the Setup application's stream.
    fn terminal(&self) -> bool;
    fn can_ask(&self) -> bool;
    async fn ask(&self, question: Question) -> Option<Vec<usize>>;
    async fn ask_move(&self, question: Question, _apps: &[&str]) -> Option<Vec<usize>> {
        self.ask(question).await
    }
    async fn search_key(&self, _environment: &str) -> Option<SearchKey> {
        None
    }
    fn show_chat_report(&self) -> bool {
        false
    }
    fn event(&self, event: Event);
}

/// A terminal-only answer. It is never a presentation event or a settings value.
pub struct SearchKey(Vec<u8>);

impl SearchKey {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SearchKey {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

pub(super) fn notice(presentation: &impl Presentation, text: impl Into<String>) {
    presentation.event(Event::Notice { text: text.into() });
}

#[derive(Default)]
pub(super) struct Survey {
    pub(super) small_model: bool,
    pub(super) engine: Option<super::engine::Offer>,
    pub(super) conditional_notes: bool,
    pub(super) pi_todos: bool,
}

pub(super) enum StopApproval {
    Ask,
    Yes,
    Unavailable,
}

pub(super) struct Pages<'a, P> {
    pub(super) ui: &'a P,
    pub(super) yes: bool,
    pub(super) stop_approval: StopApproval,
    pub(super) last_waiting: Vec<Waiting>,
}

impl<P: Presentation> Interaction for Pages<'_, P> {
    fn terminal(&self) -> bool {
        self.ui.terminal()
    }

    async fn project_notes(&mut self, notes: BTreeSet<String>) -> Result<(), Refusal> {
        project_notes(self.ui, self.yes, notes).await
    }

    async fn choose(
        &mut self,
        apps: &[Claim],
        choice: Option<Search>,
        survey: Survey,
    ) -> Result<Search, Refusal> {
        if !self.yes
            && apps
                .iter()
                .any(|app| app.parts.aft || app.parts.magic_context)
        {
            let mut body = vec!["One CortexKit plugin replaces the plugins for AFT and Magic Context. Your summaries, memories and notes move over. Your old database stays as it is, so you can go back.".into()];
            if survey.conditional_notes || survey.pi_todos {
                body.push("These things go away:".into());
            }
            if survey.conditional_notes {
                body.push(
                    "• Notes with a condition. The notes stay, but nothing checks the condition."
                        .into(),
                );
            }
            if survey.pi_todos {
                body.push("• The todo list in Pi.".into());
            }
            body.push(
                "If you go back later, memories written after the move don't come along.".into(),
            );
            let answer = self
                .ui
                .ask_move(
                    Question {
                        kind: "connect_move",
                        title: "Move to the new plugin",
                        body,
                        choices: vec![Choice::label("Continue"), Choice::label("Not now")],
                        select_many: false,
                    },
                    &apps.iter().map(|app| app_name(app.app)).collect::<Vec<_>>(),
                )
                .await;
            if answer.as_deref() != Some(&[0]) {
                return Err(declined());
            }
        }
        if let Some(choice) = choice {
            return Ok(choice);
        }
        if !survey.small_model {
            return Ok(Search::Keep);
        }
        let Some(offer) = survey.engine else {
            return Ok(Search::SmallModel);
        };
        if self.yes {
            return Ok(Search::LocalEngine);
        }
        let answer = self.ui.ask(search_question(offer)).await;
        match answer.as_deref() {
            Some([0]) => Ok(Search::LocalEngine),
            Some([1]) => Ok(Search::SmallModel),
            _ => Err(declined()),
        }
    }

    fn waiting(&mut self, blocked: &[Waiting]) {
        if blocked != self.last_waiting {
            let mut apps = Vec::new();
            for name in blocked.iter().map(|row| app_name(row.app())) {
                if !apps.contains(&name) {
                    apps.push(name);
                }
            }
            let mut details = Vec::new();
            for line in blocked.iter().flat_map(Waiting::details) {
                if !details.contains(&line) {
                    details.push(line);
                }
            }
            self.ui.event(Event::ConnectWaiting {
                apps,
                running: blocked.iter().filter_map(Waiting::running_app).collect(),
                details,
            });
            self.last_waiting = blocked.to_vec();
        }
    }

    async fn ask_to_stop(&mut self) -> bool {
        match self.stop_approval {
            StopApproval::Yes => return true,
            StopApproval::Unavailable => return false,
            StopApproval::Ask if !self.ui.can_ask() => return false,
            StopApproval::Ask => (),
        }
        self.ui
            .ask(Question {
                kind: "connect_stop_service",
                title: "OpenCode still runs in the background, without a window. End it now?",
                body: Vec::new(),
                choices: vec![Choice::label("End it"), Choice::label("Not now")],
                select_many: false,
            })
            .await
            .as_deref()
            == Some(&[0])
    }

    fn notice(&mut self, sentence: &str) {
        notice(self.ui, sentence);
    }

    fn progress(&mut self, movement: &protocol::Movement) {
        let count = |count: protocol::Progress| [count.done, count.total];
        self.ui.event(Event::ConnectProgress {
            projects: movement.projects.map(count),
            chats: movement.chats.map(count),
            messages: movement.messages.map(count),
        });
    }

    fn changed(&mut self, path: &Path) {
        changed(self.ui, path);
    }
}

fn search_question(offer: super::engine::Offer) -> Question {
    let size = crate::setup::presentation::rough_size(offer.bytes);
    let (mut body, local) = if offer.has_reranker {
        (vec![
            "Until now, AFT and Magic Context searched with a small model of their own, made for English. Now CortexKit's Local AI Engine does it for both, with two better models:".into(),
            "• One finds code, memories and old chats by what they mean, in any language.".into(),
            "• One puts the best results first. That's new.".into(),
        ], format!("Install both models (about {size})"))
    } else {
        (vec!["CortexKit's Local AI Engine has a model that finds code, memories and old chats by what they mean. There's no second model to reorder results on this computer.".into()],
         if offer.bytes == 0 { "Use the Local AI Engine".into() } else { format!("Install the model (about {size})") })
    };
    body.push("Your code, memories and old chats are indexed once more for the new model. That runs in the background, one project after the other, when you first open a chat there. It takes a few minutes for a small project, and an hour or more for a large one. Until it's done, search there finds exact words, as always.".into());
    let privacy =
        "Everything runs on this computer. Your text never leaves it, and it costs nothing.";
    if offer.has_reranker || offer.bytes != 0 {
        body.push(format!("It's one download of about {size}. {privacy}"));
    } else {
        body.push(privacy.into());
    }
    Question {
        kind: "connect_search",
        title: "Better search by meaning",
        body,
        choices: vec![Choice::label(&local), Choice::label("Keep the small model for code. Memories and old chats are then found by exact words only.")],
        select_many: false,
    }
}

#[cfg(test)]
#[test]
fn processor_search_question_names_one_download_or_uses_the_installed_model() {
    let question = search_question(super::engine::Offer {
        bytes: 170_000_000,
        has_reranker: false,
    });
    assert_eq!(
        question.choices[0].label,
        "Install the model (about 170 MB)"
    );
    assert!(question.body[0].contains("There's no second model to reorder results"));

    let installed = search_question(super::engine::Offer {
        bytes: 0,
        has_reranker: false,
    });
    assert_eq!(installed.choices[0].label, "Use the Local AI Engine");
    assert!(!installed.body.iter().any(|line| line.contains("download")));
}

pub(super) async fn project_notes(
    ui: &impl Presentation,
    yes: bool,
    notes: BTreeSet<String>,
) -> Result<(), Refusal> {
    if notes.is_empty() {
        return Ok(());
    }
    if yes {
        for line in notes {
            notice(ui, line);
        }
        return Ok(());
    }
    let answer = ui
        .ask(Question {
            kind: "connect_project_plugins",
            title: "Move to the new plugin",
            body: notes.into_iter().collect(),
            choices: vec![Choice::label("Continue")],
            select_many: false,
        })
        .await;
    if answer.as_deref() == Some(&[0]) {
        Ok(())
    } else {
        Err(declined())
    }
}

fn declined() -> Refusal {
    Refusal::new("connect_declined", "Not now")
}

pub(super) fn changed(ui: &impl Presentation, path: &Path) {
    let path = protocol::terminal_name(&path.to_string_lossy());
    notice(ui, format!("{path} changed while CortexKit was working."));
}
