use std::{cell::RefCell, collections::VecDeque, time::Duration};

use serde_json::{json, Value};

use super::*;
use crate::setup::own_apps::{Event, Question, Refusal};

#[derive(Default)]
struct Ui {
    titles: bool,
    lines: RefCell<Vec<String>>,
}

impl Presentation for Ui {
    fn terminal(&self) -> bool {
        false
    }
    fn can_ask(&self) -> bool {
        false
    }
    async fn ask(&self, _: Question) -> Option<Vec<usize>> {
        panic!("the last page asks nothing")
    }
    fn show_chat_report(&self) -> bool {
        self.titles
    }
    fn event(&self, event: Event) {
        let Event::Notice { text } = event else {
            panic!("the last page has only sentences")
        };
        self.lines.borrow_mut().push(text);
    }
}

/// Magic Context with these pages. A page names the next one by its number.
struct Report(VecDeque<Value>, usize);

impl Report {
    fn new(pages: impl IntoIterator<Item = Value>) -> Self {
        Self(pages.into_iter().collect(), 0)
    }
}

impl OwnAppsParts for Report {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        _: Duration,
    ) -> Result<Value, Refusal> {
        assert_eq!((module, method), ("magic-context", "app_move.report"));
        // It refuses a member that it doesn't know.
        let mut known = json!({"move_id":"mv_example", "limit":100});
        if self.1 > 0 {
            known["after"] = json!(format!("page-{}", self.1));
        }
        assert_eq!(params, known);
        self.1 += 1;
        let mut page = json!({"left": self.0.pop_front().expect("no more pages")});
        if !self.0.is_empty() {
            page["next"] = json!(format!("page-{}", self.1));
        }
        Ok(page)
    }
}

fn status(account: Value) -> Movement {
    serde_json::from_value(json!({"move_id":"mv_example","state":"switched","account":account}))
        .unwrap()
}

fn row(kind: &str, reason: &str, count: u64) -> Value {
    json!({"kind":kind,"reason":reason,"count":count})
}

async fn told(account: Value, pages: Vec<Value>, titles: bool) -> (Vec<LeftBehind>, Vec<String>) {
    let ui = Ui {
        titles,
        ..Ui::default()
    };
    let left = look(&mut Report::new(pages), "mv_example", &status(account)).await;
    left.tell(&ui, "Pi");
    (left.rows, ui.lines.into_inner())
}

#[tokio::test]
async fn a_memory_that_stayed_is_named_with_its_reason() {
    let account = json!([{"kind":"memory","old":13,"brought":12,"left":1}]);
    for titles in [true, false] {
        let (rows, lines) = told(
            account.clone(),
            vec![json!([row("memory", "folder_not_found", 1)])],
            titles,
        )
        .await;
        assert_eq!(
            lines,
            ["1 memory stayed in Magic Context's old database, because its folder no longer exists."]
        );
        assert_eq!(
            serde_json::to_value(rows).unwrap(),
            json!([{"kind":"memory","reason":"folder_not_found","count":1}])
        );
    }
}

#[tokio::test]
async fn what_stayed_is_counted_over_every_page() {
    let account = json!([{"kind":"memory","old":150,"brought":0,"left":150}]);
    let pages = vec![
        json!([row("memory", "folder_not_found", 100)]),
        json!([row("memory", "folder_not_found", 50)]),
    ];
    let (rows, lines) = told(account, pages, false).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].count, 150);
    assert_eq!(
        lines,
        ["150 memories stayed in Magic Context's old database, because their folders no longer exist."]
    );
}

#[tokio::test]
async fn every_kind_and_reason_reads_as_a_sentence_without_a_code() {
    let account = json!([{"kind":"chat","old":9,"brought":0,"left":9}]);
    let rows = json!([
        row("primer", "no_project", 2),
        row("note", "cannot_read", 1),
        row("chat", "folder_not_found", 3),
        row("chat", "subagent", 40),
        row("summary", "other_app", 7),
        row("summary", "not_in_app", 2),
        row("memory", "changed_in_both", 1),
        row("memory", "already_there", 2),
        row("memory", "a_new_reason", 1),
        row("a_new_kind", "cannot_read", 1),
        row("another_new_kind", "a_new_reason", 1),
    ]);
    let (left, lines) = told(account, vec![rows], false).await;
    assert_eq!(left.len(), 11, "a program gets every number");
    assert_eq!(
        lines,
        [
            "3 chats stayed in Magic Context's old database, because their folders no longer exist.",
            "2 summaries stayed in Magic Context's old database, because their chats weren't found in the app.",
            "1 memory stayed in Magic Context's old database.",
            "2 memories stayed in Magic Context's old database, because CortexKit already has them.",
            "1 memory was changed on both sides. CortexKit keeps its own text; the old one stays in the old database.",
            "1 note stayed in Magic Context's old database, because it couldn't be read.",
            "2 primers stayed in Magic Context's old database, because no project was found for them.",
            "2 other items stayed in Magic Context's old database.",
        ]
    );
}

#[tokio::test]
async fn a_report_that_cannot_be_read_still_leaves_the_numbers() {
    struct Silent;
    impl OwnAppsParts for Silent {
        async fn call(
            &mut self,
            _: &str,
            _: &str,
            _: Value,
            _: Duration,
        ) -> Result<Value, Refusal> {
            Err(Refusal::with_code("connect_reply_missing"))
        }
    }
    let ui = Ui::default();
    let account = json!([
        {"kind":"chat","old":4,"brought":4,"left":0},
        {"kind":"memory","old":13,"brought":11,"left":2},
    ]);
    let left = look(&mut Silent, "mv_example", &status(account)).await;
    left.tell(&ui, "Pi");
    assert_eq!(
        ui.lines.into_inner(),
        ["2 memories stayed in Magic Context's old database."]
    );
    assert_eq!(
        serde_json::to_value(left.rows).unwrap(),
        json!([{"kind":"memory","count":2}])
    );
}

#[test]
fn a_program_never_gets_a_persons_text_as_a_kind_or_reason() {
    assert_eq!(code("folder_not_found"), "folder_not_found");
    assert_eq!(code("My notes, 2026"), "unknown");
    assert_eq!(code(""), "unknown");
}
