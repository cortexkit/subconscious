//! The card for a project whose own settings files a Fonso changed.

use super::one_card_tests::{
    limit, modules, next_card, next_frame, register_surface, reply, wait_for, NOTHING_COMES,
};
use super::*;
use crate::config_gate::project_registry::{
    ProjectRegistry, RegistryBatchFuture, RegistryEnumerationFuture, RegistryFuture,
    RegistryRevision, RegistryScope,
};
use crate::config_gate::root_io::RootIoPool;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use subc_protocol::consent::{CONSENT_STRICT_V1, CONSENT_V1, CONSENT_WAITS_V1};
use subc_protocol::session::{ConfigEditBy, ConfigEditNote};

const FONSO: &str = "agent_a";
const TWO: &str = "{\"limit\":2}";
const THREE: &str = "{\"limit\":3}";
const EIGHT_HOURS: Duration = Duration::from_secs(8 * 60 * 60);

/// The projects that Shared Registry lists.
struct Projects {
    /// The folder of each project, and whether it is accepted.
    listed: Mutex<Vec<(&'static str, PathBuf, bool)>>,
    workspace: Mutex<Option<PathBuf>>,
    /// Whether the threads that read folders may be used. Only the status needs
    /// them, see [`on_the_real_clock`].
    status_reads: std::sync::atomic::AtomicBool,
    pool: RootIoPool,
}

impl Projects {
    fn reply(&self) -> cortexkit_project_identity::EnumerateReply {
        let workspace = self.workspace.lock().unwrap();
        let workspace_id = workspace.as_ref().map(|_| "W");
        let file_id = |folder: &Path| {
            let handle = subc_os::open_directory_nofollow_all(folder).unwrap();
            let file = subc_os::retained_file_identity(&handle).unwrap();
            format!("unix:{}:{}", file.device, file.inode)
        };
        let projects: Vec<_> = self
            .listed
            .lock()
            .unwrap()
            .iter()
            .map(|(id, folder, accepted)| {
                let state = if *accepted { "approved" } else { "pending" };
                json!({
                    "projectId": id, "name": id, "roots": [folder], "implicit": false,
                    "refKind": "local", "workspaceId": workspace_id,
                    "rootRecords": [{
                        "root": folder, "remotes": [], "registrationEpoch": null, "identity": "bound",
                        "incarnation": {"kind": "token", "value": "checkout"},
                        "approval": {"state": state, "journalSeq": 1},
                        "fileId": file_id(folder)
                    }]
                })
            })
            .collect();
        let workspaces: Vec<_> = workspace
            .iter()
            .map(|root| {
                json!({
                    "workspaceId": "W", "name": "Workspace", "root": root, "fileId": file_id(root),
                    "approval": {"state": "approved", "journalSeq": 1}
                })
            })
            .collect();
        serde_json::from_value(
            json!({"generation":7,"incarnation":"fixture","projects":projects,"workspaces":workspaces}),
        )
        .unwrap()
    }
}

impl ProjectRegistry for Projects {
    fn enumerate_live(&self) -> RegistryEnumerationFuture<'_> {
        Box::pin(async { Ok(self.reply()) })
    }

    fn root_io(&self) -> Option<&RootIoPool> {
        self.status_reads
            .load(Ordering::SeqCst)
            .then_some(&self.pool)
    }

    fn snapshot_scoped<'a>(&'a self, _: &'a str, _: &'a RegistryScope) -> RegistryFuture<'a> {
        unreachable!("no test reads one module's projects alone")
    }

    fn capture_batch<'a>(
        &'a self,
        scopes: &'a std::collections::BTreeMap<String, RegistryScope>,
    ) -> RegistryBatchFuture<'a> {
        let (reply, scopes) = (self.reply(), scopes.clone());
        Box::pin(on_the_real_clock(async move {
            let pool = RootIoPool::new().unwrap();
            let mut captured = std::collections::BTreeMap::new();
            for (module, scope) in &scopes {
                let revision = RegistryRevision::from_scope(&pool, &reply, module, scope).await?;
                captured.insert(module.clone(), revision);
            }
            Ok((Some(reply), captured))
        }))
    }
}

struct Rig {
    fixture: Fixture,
    projects: Arc<Projects>,
    workers: Vec<tokio::task::JoinHandle<()>>,
}

impl Rig {
    /// Modules `a` and `b`, which accept every change, a surface that keeps cards,
    /// and projects `P` and `Q`. The workers know the files as they are.
    async fn new() -> Self {
        Self::with_workspace(false).await
    }

    async fn with_workspace(workspace: bool) -> Self {
        let projects = Arc::new(Projects {
            listed: Mutex::default(),
            workspace: Mutex::default(),
            status_reads: Default::default(),
            pool: RootIoPool::new().unwrap(),
        });
        let mut fixture =
            Fixture::build_with_projects(false, false, Some(limit()), Some(projects.clone())).await;
        std::fs::write(
            fixture.scratch.0.join("cortexkit/a.jsonc"),
            b"{\"limit\":1}",
        )
        .unwrap();
        let handler = Arc::get_mut(&mut fixture.handler).unwrap();
        for module in ["a", "b"] {
            handler.config_review_test_replies.insert(
                module.into(),
                subc_protocol::config::ConfigReviewReply::new(vec![], vec![]),
            );
        }
        fixture
            .handler
            .registry
            .deregister_connection(PHONE)
            .unwrap();
        register_surface(&fixture, &[CONSENT_V1, CONSENT_WAITS_V1, CONSENT_STRICT_V1]);
        for id in ["P", "Q"] {
            let folder = fixture.scratch.0.join("projects").join(id);
            std::fs::create_dir_all(folder.join(".cortexkit")).unwrap();
            projects.listed.lock().unwrap().push((id, folder, true));
        }
        if workspace {
            let root = fixture.scratch.0.join("projects");
            std::fs::create_dir(root.join(".cortexkit")).unwrap();
            *projects.workspace.lock().unwrap() = Some(root);
        }
        tokio::time::pause();
        let mut rig = Self {
            fixture,
            projects,
            workers: Vec::new(),
        };
        rig.start().await;
        rig
    }

    async fn start(&mut self) {
        let handler = &self.fixture.handler;
        self.workers = vec![
            handler.spawn_pending_settings_worker().unwrap(),
            handler.spawn_project_settings_worker().unwrap(),
        ];
        tokio::time::sleep(Duration::from_secs(40)).await;
    }

    async fn end_workers(&mut self) {
        for worker in self.workers.drain(..) {
            worker.abort();
            let _ = worker.await;
        }
    }

    /// Restart the workers and reload project-card records from disk.
    async fn restart(&mut self) {
        self.end_workers().await;
        self.fixture.owner.forget_memory_of_edits_for_test();
        // The next service speaks over a connection of its own.
        while self.fixture.frames.try_recv().is_ok() {}
        self.start().await;
    }

    async fn stop(mut self) {
        self.end_workers().await;
        tokio::time::resume();
        self.fixture.stop().await;
    }

    fn file(&self, project: &str, module: &str) -> PathBuf {
        let folder = self.fixture.scratch.0.join("projects").join(project);
        folder.join(".cortexkit").join(format!("{module}.jsonc"))
    }

    fn personal(&self, module: &str) -> PathBuf {
        let folder = self.fixture.scratch.0.join("cortexkit");
        folder.join(format!("{module}.jsonc"))
    }

    /// Change a file and tell the service who did it, as the Agent Foundational Toolkit does.
    async fn fonso_writes(&self, path: &Path, text: &str) {
        let before = std::fs::read(path).ok();
        std::fs::write(path, text).unwrap();
        self.note(path, before.as_deref(), Some(text.as_bytes()))
            .await;
    }

    async fn note(&self, path: &Path, before: Option<&[u8]>, after: Option<&[u8]>) {
        use crate::config_gate::runtime::EditNoteAnswer;
        let mut note = ConfigEditNote::new(
            path.to_string_lossy(),
            before.map(subc_config::raw_digest),
            after.map(subc_config::raw_digest),
            ConfigEditBy::Tool,
        );
        note.agent_id = Some(FONSO.into());
        let owner = &self.fixture.owner;
        let recorded = match owner.record_edit_note(note).await.unwrap() {
            EditNoteAnswer::Recorded(recorded) => recorded,
            EditNoteAnswer::AsksForWorkspaces(asked) => {
                owner.record_workspace_edit_note(asked).await
            }
        };
        assert!(recorded, "{}", path.display());
    }

    async fn card(&mut self, seconds: u64) -> (u64, ConsentRequest) {
        next_card(&mut self.fixture, Duration::from_secs(seconds)).await
    }

    /// The card that is out goes, without another frame before it.
    async fn card_goes(&mut self, correlation: u64) {
        let frame = next_frame(&mut self.fixture, Duration::from_secs(10))
            .await
            .expect("the card goes at once");
        assert_eq!(
            (frame.header.ty, frame.header.corr),
            (FrameType::Cancel, correlation)
        );
        assert!(frame.header.channel == 0 && frame.body.is_empty());
    }

    async fn nothing_comes(&mut self, why: &str) {
        let frame = next_frame(&mut self.fixture, NOTHING_COMES).await;
        assert!(frame.is_none(), "{why}: {frame:?}");
    }

    fn base_revision(&self) -> u64 {
        self.fixture.owner.polled_status().unwrap().base_revision
    }

    async fn say_yes(&self, correlation: u64, card: &ConsentRequest) {
        let before = self.base_revision();
        reply(&self.fixture, correlation, card, ConsentDecision::Approved);
        wait_for("the yes must count", Duration::from_secs(60), || {
            self.base_revision() > before
        })
        .await;
    }

    async fn say_no(&self, correlation: u64, card: &ConsentRequest) {
        reply(&self.fixture, correlation, card, ConsentDecision::Declined);
        tokio::time::sleep(Duration::from_secs(10)).await;
    }

    async fn status(&self) -> subc_control::config::ConfigStatus {
        let reads = &self.projects.status_reads;
        reads.store(true, Ordering::SeqCst);
        let owner = self.fixture.owner.clone();
        let status = on_the_real_clock(async move {
            owner.forget_project_scans_for_test().await;
            let snapshot = owner.observed_snapshot().unwrap();
            owner.polled_status_from(snapshot).await.unwrap()
        })
        .await;
        reads.store(false, Ordering::SeqCst);
        assert_eq!(status.file_errors_incomplete, None);
        status
    }

    /// The modules and projects that `config.status` names as waiting.
    async fn waiting(&self) -> Vec<(String, String)> {
        self.status()
            .await
            .waiting_project_files
            .into_iter()
            .map(|file| (file.module_id, file.project_id))
            .collect()
    }
}

/// Projects' folders are read on threads of their own, with limits on the real
/// clock. The paused clock of a test would run past them at once.
async fn on_the_real_clock<T: Send + 'static>(
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(work)
    })
    .await
    .unwrap()
}

/// The project and module of every change on a card.
fn changes(card: &ConsentRequest) -> Vec<(&str, &str)> {
    card.plan
        .changeset
        .fields
        .iter()
        .map(|field| {
            (
                field.project_id.as_deref().unwrap_or("personal"),
                field.module_id.as_str(),
            )
        })
        .collect()
}

#[tokio::test]
async fn config_project_card_comes_for_a_fonsos_change_and_not_for_a_commit() {
    let mut rig = Rig::new().await;
    let file = rig.file("P", "a");
    std::fs::write(&file, TWO).unwrap();
    rig.nothing_comes("nobody noted this change").await;
    assert_eq!(rig.waiting().await, [("a".to_owned(), "P".to_owned())]);

    let changed = Instant::now();
    rig.fonso_writes(&file, THREE).await;
    let (_, card) = rig.card(60).await;
    let waited = changed.elapsed();
    assert!(waited >= Duration::from_secs(30), "{waited:?}");
    assert_eq!(changes(&card), [("P", "a")]);
    assert!(card.waits);
    let words = card.answer_words().unwrap();
    assert_eq!(
        (words.approve, words.decline, words.note),
        (
            "Use the new settings",
            "Keep the approved ones",
            "If you keep the approved ones, the file stays as it is and its new values have no effect."
        )
    );
    assert_eq!(
        serde_json::to_value((&card.authors, &card.field_authors)).unwrap(),
        json!([[{"agent_id":FONSO,"by":"tool"}], [{"authors":[0],"others":true}]]),
        "the commit before it was somebody else's"
    );
    let view = rig.fixture.owner.plan_get(&card.plan_digest).unwrap();
    let shown = view.settings_file_change.unwrap().files;
    assert_eq!(shown.len(), 1);
    assert_eq!(
        (&shown[0].path, shown[0].layer),
        (&file, subc_config::Layer::Project)
    );
    rig.nothing_comes("one card").await;
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_holds_all_modules_of_one_project() {
    let mut rig = Rig::new().await;
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    tokio::time::sleep(Duration::from_secs(20)).await;
    rig.fonso_writes(&rig.file("P", "b"), TWO).await;
    let last = Instant::now();
    let (correlation, card) = rig.card(60).await;
    assert!(last.elapsed() >= Duration::from_secs(30));
    assert_eq!(changes(&card), [("P", "a"), ("P", "b")]);

    // A surface has room for one card of a project. Q's is due already.
    rig.fonso_writes(&rig.file("Q", "a"), TWO).await;
    rig.nothing_comes("P's card is out").await;
    rig.say_yes(correlation, &card).await;
    let (_, next) = rig.card(10).await;
    assert_eq!(changes(&next), [("Q", "a")]);
    rig.stop().await;
}

#[tokio::test]
async fn config_settings_card_needs_a_row_but_can_include_a_file_without_one() {
    let mut rig = Rig::with_workspace(true).await;
    for project in ["P", "Q"] {
        rig.fonso_writes(&rig.file(project, "a"), TWO).await;
        let (correlation, card) = rig.card(60).await;
        rig.say_yes(correlation, &card).await;
    }
    let a = rig.fixture.scratch.0.join("projects/.cortexkit/a.jsonc");
    std::fs::write(&a, THREE).unwrap();
    rig.nothing_comes("every project overrides the workspace file")
        .await;
    // As with `config.plan`, a manual capture records workspace changes for status.
    let owner = rig.fixture.owner.clone();
    on_the_real_clock(async move {
        owner.prepare_capture(PlanKind::Change).await.unwrap();
    })
    .await;
    assert_eq!(rig.status().await.pending_proposals, 1);

    // Both files now wait at the same time. Only the personal file contributes a row.
    std::fs::write(&a, "{\"limit\":4}").unwrap();
    std::fs::write(rig.personal("b"), THREE).unwrap();
    let (_, card) = rig.card(60).await;
    assert_eq!(modules(&card), ["b"]);
    let view = rig.fixture.owner.plan_get(&card.plan_digest).unwrap();
    let files = view.settings_file_change.unwrap().files;
    assert_eq!(files.len(), 2);
    assert!(files.iter().any(|file| file.path == a));
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_rotates_unanswered_turns_over_a_day() {
    let mut rig = Rig::new().await;
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    let (_, mut card) = rig.card(60).await;
    assert_eq!(changes(&card), [("P", "a")]);
    rig.fonso_writes(&rig.file("Q", "b"), THREE).await;

    for (project, module) in [("Q", "b"), ("P", "a"), ("Q", "b")] {
        // Let the daemon finish sending the card before jumping to its next turn.
        tokio::time::sleep(Duration::from_secs(2)).await;
        tokio::time::advance(EIGHT_HOURS - Duration::from_secs(60)).await;
        assert!(next_frame(&mut rig.fixture, Duration::from_secs(30))
            .await
            .is_none());
        let (_, next) = rig.card(90).await;
        assert_eq!(changes(&next), [(project, module)]);
        assert_eq!(next.replaces, Some(card.plan_digest));
        card = next;
    }
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_rotated_to_the_next_project_can_be_approved() {
    let mut rig = Rig::new().await;
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    let (_, first) = rig.card(60).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    tokio::time::advance(EIGHT_HOURS).await;
    assert!(next_frame(&mut rig.fixture, Duration::from_secs(30))
        .await
        .is_none());
    rig.fonso_writes(&rig.file("Q", "b"), THREE).await;
    let (correlation, second) = rig.card(60).await;
    assert_eq!(changes(&second), [("Q", "b")]);
    assert_eq!(second.replaces, Some(first.plan_digest));
    rig.say_yes(correlation, &second).await;
    let (_, next) = rig.card(60).await;
    assert_eq!(changes(&next), [("P", "a")]);
    assert_eq!(next.replaces, None);
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_rotates_without_exchange_when_a_personal_card_stands() {
    let mut rig = Rig::new().await;
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    let (first_corr, first) = rig.card(60).await;
    assert_eq!(changes(&first), [("P", "a")]);
    std::fs::write(rig.personal("a"), THREE).unwrap();
    let (_, personal) = rig.card(60).await;
    assert_eq!(changes(&personal), [("personal", "a")]);
    rig.fonso_writes(&rig.file("Q", "b"), THREE).await;

    tokio::time::advance(EIGHT_HOURS).await;
    let cancel = next_frame(&mut rig.fixture, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(
        (cancel.header.ty, cancel.header.corr),
        (FrameType::Cancel, first_corr)
    );
    let (_, next) = rig.card(60).await;
    assert_eq!(changes(&next), [("Q", "b")]);
    assert_eq!(next.replaces, None);
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_is_replaced_after_two_quiet_minutes() {
    let mut rig = Rig::new().await;
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    let (_, first) = rig.card(60).await;
    rig.fonso_writes(&rig.file("P", "b"), TWO).await;
    let early = next_frame(&mut rig.fixture, Duration::from_secs(115)).await;
    assert!(early.is_none(), "the open card stays as it is");
    let (_, second) = rig.card(30).await;
    assert_eq!(changes(&second), [("P", "a"), ("P", "b")]);
    assert_eq!(second.replaces, Some(first.plan_digest));
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_yes_approves_only_what_it_showed() {
    let mut rig = Rig::new().await;
    // From a commit, and on no card.
    std::fs::write(rig.file("P", "b"), TWO).unwrap();
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    let (correlation, card) = rig.card(60).await;
    assert_eq!(changes(&card), [("P", "a")]);
    rig.say_yes(correlation, &card).await;
    assert_eq!(rig.waiting().await, [("b".to_owned(), "P".to_owned())]);
    assert_eq!(std::fs::read(rig.file("P", "a")).unwrap(), TWO.as_bytes());
    rig.nothing_comes("the change counts now").await;
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_no_writes_nothing_and_is_never_asked_again() {
    let mut rig = Rig::new().await;
    let file = rig.file("P", "a");
    rig.fonso_writes(&file, TWO).await;
    let written = std::fs::metadata(&file).unwrap();
    let (correlation, card) = rig.card(60).await;
    let before = rig.base_revision();
    rig.say_no(correlation, &card).await;

    use std::os::unix::fs::MetadataExt;
    let now = std::fs::metadata(&file).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), TWO.as_bytes());
    assert_eq!(now.modified().unwrap(), written.modified().unwrap());
    assert_eq!(
        (now.ino(), now.ctime_nsec()),
        (written.ino(), written.ctime_nsec())
    );
    assert_eq!(rig.base_revision(), before);
    let gone = rig.fixture.owner.plan_get(&card.plan_digest).unwrap_err();
    assert_eq!(gone.code, "unknown_plan", "no plan waits for another try");
    let waits = [("a".to_owned(), "P".to_owned())];
    assert_eq!(rig.waiting().await, waits, "the change still waits");
    rig.nothing_comes("the person has answered").await;

    // Another branch, and back again.
    for text in ["{\"limit\":7}", TWO] {
        std::fs::write(&file, text).unwrap();
        rig.nothing_comes("a branch switch is no Fonso's change")
            .await;
    }
    rig.restart().await;
    rig.nothing_comes("the answer outlives the service").await;

    rig.fonso_writes(&file, THREE).await;
    let (correlation, card) = rig.card(60).await;
    assert_eq!(changes(&card), [("P", "a")]);
    rig.say_no(correlation, &card).await;
    // Both answers count, not only the last one.
    rig.fonso_writes(&file, TWO).await;
    rig.nothing_comes("the first contents were answered, too")
        .await;
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_that_is_out_comes_again_once_after_a_restart() {
    let mut rig = Rig::new().await;
    // Use up the first request number so the old project reply does not address
    // the new connection's first request by coincidence.
    let personal = rig.personal("a");
    std::fs::write(&personal, THREE).unwrap();
    let (temporary, _) = rig.card(60).await;
    std::fs::write(personal, "{\"limit\":1}").unwrap();
    rig.card_goes(temporary).await;
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    // Another Fonso's change of long ago would look the same as a commit now.
    std::fs::write(rig.file("Q", "a"), TWO).unwrap();
    let (old_correlation, card) = rig.card(60).await;
    let base = rig.base_revision();
    rig.fixture.plan = rig.fixture.owner.plan_get(&card.plan_digest).unwrap();
    rig.end_workers().await;
    tokio::time::resume();
    rig.fixture = rig
        .fixture
        .restart_with_projects(rig.projects.clone())
        .await;
    let handler = Arc::get_mut(&mut rig.fixture.handler).unwrap();
    handler.config_review_test_replies.insert(
        "a".into(),
        subc_protocol::config::ConfigReviewReply::new(vec![], vec![]),
    );
    rig.fixture
        .handler
        .registry
        .deregister_connection(PHONE)
        .unwrap();
    register_surface(
        &rig.fixture,
        &[CONSENT_V1, CONSENT_WAITS_V1, CONSENT_STRICT_V1],
    );
    let refused = rig.fixture.apply().await.unwrap().unwrap_err();
    assert_eq!(refused.code, "plan_unknown");
    tokio::time::pause();
    rig.start().await;

    let (correlation, again) = rig.card(60).await;
    assert_eq!(changes(&again), [("P", "a")]);
    assert_eq!(
        again.plan_digest, card.plan_digest,
        "the surface recognizes the same contents"
    );
    assert_ne!(old_correlation, correlation);
    assert_eq!(again.authors, card.authors);
    reply(
        &rig.fixture,
        old_correlation,
        &card,
        ConsentDecision::Approved,
    );
    rig.nothing_comes("once").await;
    assert_eq!(rig.base_revision(), base);
    rig.say_yes(correlation, &again).await;
    assert_eq!(rig.waiting().await, [("a".into(), "Q".into())]);
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_goes_when_it_is_over() {
    let mut rig = Rig::new().await;
    let file = rig.file("P", "a");
    rig.fonso_writes(&file, TWO).await;
    let (correlation, _) = rig.card(60).await;
    std::fs::write(&file, "{\"limit\":7}").unwrap();
    rig.card_goes(correlation).await;
    rig.nothing_comes("nobody noted the new contents").await;

    // Another approval moves the store. The same card comes at once.
    rig.fonso_writes(&file, THREE).await;
    let (correlation, _) = rig.card(60).await;
    rig.set_here("b", "/other", 7).await;
    rig.card_goes(correlation).await;
    let (correlation, card) = rig.card(10).await;
    assert_eq!(changes(&card), [("P", "a")]);

    // `ck config apply` of everything that waits.
    let prepared = rig
        .fixture
        .owner
        .prepare_capture(PlanKind::Change)
        .await
        .unwrap();
    let handler = rig.fixture.handler.clone();
    let owner = rig.fixture.owner.clone();
    let view = handler.review_config_plan(owner.clone(), prepared).await;
    let approved = rig.apply_here(&view.unwrap()).await;
    assert!(approved > 0);
    rig.card_goes(correlation).await;
    rig.nothing_comes("the file says what is approved").await;

    // The project isn't accepted any more, and then it is again.
    rig.fonso_writes(&file, TWO).await;
    let (correlation, _) = rig.card(60).await;
    rig.projects.listed.lock().unwrap()[0].2 = false;
    rig.card_goes(correlation).await;
    rig.nothing_comes("the project doesn't count").await;
    rig.projects.listed.lock().unwrap()[0].2 = true;
    let (correlation, _) = rig.card(60).await;
    let listed = rig.projects.listed.lock().unwrap().remove(0);
    rig.card_goes(correlation).await;
    rig.projects.listed.lock().unwrap().insert(0, listed);
    rig.stop().await;
}

impl Rig {
    /// Change a personal setting on a settings page and approve it there.
    async fn set_here(&self, module: &str, setting: &str, value: u64) {
        let owner = &self.fixture.owner;
        let base = owner.module_base_generation_for_test(module);
        let edit = serde_json::from_value(json!({
            "module_id": module, "layer": "user", "path": setting, "set": value
        }))
        .unwrap();
        let prepared = owner
            .prepare_control_edits([(module.to_owned(), base)].into(), vec![edit])
            .await
            .unwrap();
        let handler = &self.fixture.handler;
        let view = handler.review_config_plan(owner.clone(), prepared).await;
        self.apply_here(&view.unwrap()).await;
    }

    async fn apply_here(&self, view: &subc_control::config::ConfigPlanView) -> u64 {
        let owner = &self.fixture.owner;
        let facts = ApprovalFacts {
            connection: CALLER.get(),
            owner_uid: true,
            desktop_app: true,
            attested_operator_app: true,
            os_prompt_available: true,
            phone: None,
            caller: Default::default(),
        };
        owner.desktop_view_delivered(CALLER, view).unwrap();
        let attempt = owner
            .begin_approval(&view.digest, &facts)
            .unwrap()
            .attempt();
        let witness = owner.recheck_capture_apply(attempt).await.unwrap();
        owner
            .finish_approval_with_commit_window(
                attempt,
                &facts,
                ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
                1,
                None,
                crate::config_gate::runtime::ApprovalRequest::for_attempt(attempt),
                witness,
            )
            .unwrap()
    }
}

#[tokio::test]
async fn config_project_card_goes_with_settings_protection_and_so_do_its_answers() {
    let mut rig = Rig::new().await;
    let (a, b) = (rig.file("P", "a"), rig.file("P", "b"));
    rig.fonso_writes(&a, TWO).await;
    let (correlation, card) = rig.card(60).await;
    rig.say_no(correlation, &card).await;
    rig.fonso_writes(&b, TWO).await;
    let (correlation, card) = rig.card(60).await;
    assert_eq!(changes(&card), [("P", "b")]);
    let rows = rig.fixture.scratch.0.join("project-settings-cards.json");
    assert!(rows.exists());

    let owner = rig.fixture.owner.clone();
    let off = owner
        .finish_plan(owner.prepare(PlanKind::Unstamp).unwrap(), daemon_review)
        .unwrap();
    rig.apply_here(&off).await;
    rig.card_goes(correlation).await;
    assert!(
        !rows.exists(),
        "what was said then has no question any more"
    );
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_comes_once_a_surface_connects() {
    let mut rig = Rig::new().await;
    let registry = rig.fixture.handler.registry.clone();
    registry.deregister_connection(PHONE).unwrap();
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    rig.nothing_comes("there is no device to ask").await;
    assert_eq!(rig.waiting().await, [("a".to_owned(), "P".to_owned())]);
    // An app on this computer can show it meanwhile.
    let shown = rig.fixture.owner.plans_here_for_test();
    assert_eq!(shown.len(), 1);
    let files = &shown[0].settings_file_change.as_ref().unwrap().files;
    assert_eq!(files[0].path, rig.file("P", "a"));
    assert_eq!(files[0].affected_projects, ["P"]);
    register_surface(
        &rig.fixture,
        &[CONSENT_V1, CONSENT_WAITS_V1, CONSENT_STRICT_V1],
    );
    let (_, card) = rig.card(30).await;
    assert_eq!(changes(&card), [("P", "a")]);
    rig.stop().await;
}

#[tokio::test]
async fn config_project_card_leaves_out_a_module_that_is_off_or_refuses() {
    let mut rig = Rig::new().await;
    let refuse = rig.fixture.handler.config_review_test_refuse.clone();
    refuse.lock().unwrap().insert("b".into());
    rig.fonso_writes(&rig.file("P", "b"), TWO).await;
    rig.nothing_comes("the module refuses all of it").await;
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    let (_, card) = rig.card(60).await;
    assert_eq!(modules(&card), ["a"]);
    rig.stop().await;

    let mut rig = Rig::new().await;
    rig.end_workers().await;
    let handler = Arc::get_mut(&mut rig.fixture.handler).unwrap();
    handler.config_review_test_replies.remove("b");
    rig.start().await;
    // Modules get their time to start before a card goes without one.
    tokio::time::sleep(Duration::from_secs(60)).await;
    rig.fonso_writes(&rig.file("P", "b"), TWO).await;
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    let (_, card) = rig.card(60).await;
    assert_eq!(modules(&card), ["a"]);
    rig.stop().await;
}

/// Two cards with two meanings of "no". Each is answered for itself.
#[tokio::test]
async fn config_project_card_is_out_beside_the_personal_one() {
    let mut rig = Rig::new().await;
    let (own, personal) = (rig.file("P", "a"), rig.personal("b"));
    rig.fonso_writes(&own, TWO).await;
    rig.fonso_writes(&personal, TWO).await;
    let mut cards = vec![rig.card(60).await, rig.card(60).await];
    cards.sort_by_key(|(_, card)| card.answers.is_empty());
    let (personal_card, project_card) = (cards.pop().unwrap(), cards.pop().unwrap());
    assert_eq!(changes(&project_card.1), [("P", "a")]);
    assert_eq!(personal_card.1.note, None);
    assert!(personal_card
        .1
        .plan
        .changeset
        .fields
        .iter()
        .all(|field| field.module_id == "b"));

    rig.say_no(project_card.0, &project_card.1).await;
    rig.nothing_comes("the other card stands").await;
    assert_eq!(
        rig.fixture.owner.pending_settings_card().unwrap(),
        Some(personal_card.1.plan_digest.clone())
    );
    rig.say_no(personal_card.0, &personal_card.1).await;
    assert_eq!(std::fs::read(&personal).unwrap(), b"{}", "put back");
    assert_eq!(std::fs::read(&own).unwrap(), TWO.as_bytes(), "left alone");
    rig.nothing_comes("both were answered").await;
    rig.stop().await;
}

/// The surface has two places for waiting cards. An exchange needs one more, so
/// the earlier card goes first.
#[tokio::test]
async fn config_project_card_leaves_no_place_for_an_exchange() {
    let mut rig = Rig::new().await;
    rig.fonso_writes(&rig.file("P", "a"), TWO).await;
    let _ = rig.card(60).await;
    rig.fonso_writes(&rig.personal("a"), TWO).await;
    let (correlation, _) = rig.card(60).await;
    rig.fonso_writes(&rig.personal("b"), TWO).await;
    let frame = next_frame(&mut rig.fixture, Duration::from_secs(140))
        .await
        .unwrap();
    assert_eq!(
        (frame.header.ty, frame.header.corr),
        (FrameType::Cancel, correlation)
    );
    let (_, second) = rig.card(10).await;
    assert_eq!(modules(&second), ["a", "b"]);
    assert_eq!(second.replaces, None);
    rig.stop().await;
}
