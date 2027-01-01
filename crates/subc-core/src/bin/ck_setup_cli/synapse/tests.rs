use super::*;
use models::{GTE_EMBEDDING, GTE_RERANKER, QWEN_EMBEDDING, QWEN_RERANKER};
use std::{
    collections::VecDeque,
    io::{self, Write},
    sync::{Arc, Mutex},
};

const JOB: &str = "fixture-job";

fn row(id: &str, bytes: u64, state: &str, runnable: bool) -> Value {
    let (name, task) = match id {
        QWEN_EMBEDDING => ("Qwen3 Embedding 0.6B", "embed"),
        QWEN_RERANKER => ("Qwen3 Reranker 0.6B", "rerank"),
        GTE_EMBEDDING => ("GTE ModernBERT Base", "embed"),
        GTE_RERANKER => ("GTE Reranker ModernBERT Base", "rerank"),
        _ => panic!("unknown model {id}"),
    };
    json!({
        "id": id,
        "name": name,
        "task": task,
        "download_bytes": bytes,
        "install_state": state,
        "backends": [{"runnable": runnable}]
    })
}

#[test]
fn model_catalog_names_override_the_fallback_names() {
    let mut catalog = catalog("not_installed", true, true);
    catalog["models"][0]["name"] = json!("Catalog embedding name");
    catalog["models"][1].as_object_mut().unwrap().remove("name");
    let offers = available(&catalog, false);
    let choice = offers[0].choice();
    assert!(choice
        .models
        .contains("Catalog embedding name + Qwen3 Reranker 0.6B"));
}

fn catalog(qwen_state: &str, qwen_reranker: bool, gte_reranker: bool) -> Value {
    json!({"models": [
        row(QWEN_EMBEDDING, 1_203_010_848, qwen_state, true),
        row(QWEN_RERANKER, 1_203_011_111, "not_installed", qwen_reranker),
        row(GTE_EMBEDDING, 400_000_000, "not_installed", true),
        row(GTE_RERANKER, 500_000_000, "not_installed", gte_reranker),
    ]})
}

fn available(catalog: &Value, macos: bool) -> Vec<Offer> {
    match models::offers(catalog, macos).unwrap() {
        ModelOptions::Available(offers) => offers,
        other => panic!("expected model choices, got {other:?}"),
    }
}

fn pair(offer: &Offer) -> (&str, Option<&str>) {
    (
        &offer.embedding.id,
        offer.reranker.as_ref().map(|model| model.id.as_str()),
    )
}

const BEKKO: &str = "bekko-embedding-a25m";

fn marked_embedding() -> Value {
    json!({
        "id": BEKKO,
        "task": "embed",
        "default_for_task": true,
        "name": "Bekko Embedding A25M",
        "publisher": "Bekko",
        "languages": ["af", "ar", "az", "be", "bg", "bn", "ca", "cs", "cy", "da", "de",
            "el", "en", "es", "et", "eu", "fa", "fi", "fr", "ga", "gl", "he", "hi", "hr", "hu",
            "hy", "id", "is", "it", "ja", "ka", "kk", "ko", "lt", "lv", "mk", "ms", "mt", "nl",
            "no", "pl", "pt", "ro", "ru", "sk", "sl", "sv", "th", "tr", "zh"],
        "download_bytes": 170_000_000,
        "install_state": "not_installed",
        "backends": [{"backend": "cpu", "runnable": true}]
    })
}

#[test]
fn model_catalog_offers_only_the_marked_embedding_on_a_processor() {
    let mut marked = marked_embedding();
    marked["name"] = json!("Bekko\nEmbedding A25M");
    marked["publisher"] = json!("Bekko\x1b");
    let catalog =
        json!({"models": [marked, row(QWEN_RERANKER, 200_000_000, "not_installed", false)]});
    let offers = available(&catalog, false);
    assert_eq!(offers.len(), 1);
    assert_eq!(pair(&offers[0]), (BEKKO, None));
    let choice = offers[0].choice();
    assert_eq!(choice.label, "Any language");
    assert_eq!(choice.bytes, 170_000_000);
    assert!(choice.models.contains("(50 languages)"));
    assert!(choice.models.contains("published by Bekko"));
    assert!(!choice.models.chars().any(char::is_control));
    assert_eq!(download_question(&offers).choices.len(), 2);
    assert_eq!(
        deferred_download_lines(&offers[0]).nth(1).unwrap().0,
        "ck synapse models download bekko-embedding-a25m"
    );
    let mut installed = marked_embedding();
    installed["install_state"] = json!("installed");
    let options = models::offers(&json!({"models":[installed]}), false).unwrap();
    assert!(matches!(options, ModelOptions::Installed));
    assert!(missing_model(&options).is_none());
}

/// What Local AI Engine 0.1.0-alpha.10 answers on a server without a graphics card.
#[test]
fn model_catalog_of_a_computer_without_a_card_offers_the_engines_own_choice() {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/processor-search-v1/models-catalog.json"
    ))
    .unwrap();
    let mut catalog = recorded["response"]["result"].clone();
    // It was recorded after the download.
    assert!(matches!(
        models::offers(&catalog, false).unwrap(),
        ModelOptions::Installed
    ));
    catalog["models"][0]["install_state"] = json!("not_installed");
    let offers = available(&catalog, false);
    assert_eq!(offers.len(), 1);
    assert_eq!(pair(&offers[0]), (BEKKO, None));
    let choice = offers[0].choice();
    assert_eq!(choice.bytes, 171_363_826);
    assert!(
        choice
            .models
            .contains("Bekko Embedding A25M (50 languages)")
            && choice.models.contains("published by hotchpotch"),
        "{}",
        choice.models
    );
}

#[test]
fn model_catalog_keeps_installed_embeddings_and_ignores_ineligible_marks() {
    let mut catalog = catalog("not_installed", true, true);
    let recommended = |catalog: &Value| available(catalog, false)[0].embedding.id.clone();
    // Among the models that Setup knows, its own order wins, and a mark needs no publisher.
    catalog["models"][2]["default_for_task"] = json!(true);
    catalog["models"][3]["default_for_task"] = json!(true);
    assert_eq!(recommended(&catalog), QWEN_EMBEDDING);
    // The engine marks one model per task.
    catalog["models"][2]["default_for_task"] = json!(false);
    catalog["models"]
        .as_array_mut()
        .unwrap()
        .push(marked_embedding());
    let marked = &mut catalog["models"][4];
    marked.as_object_mut().unwrap().remove("languages");
    assert_eq!(
        pair(&available(&catalog, false)[0]),
        (BEKKO, Some(QWEN_RERANKER))
    );
    catalog["models"][0]["install_state"] = json!("installed");
    assert_eq!(recommended(&catalog), QWEN_EMBEDDING);
    catalog["models"][0]["install_state"] = json!("not_installed");
    catalog["models"][4]["install_state"] = json!("installed");
    assert_eq!(recommended(&catalog), BEKKO);
    assert!(!available(&catalog, false)[0].needs_embedding());
    catalog["models"][4]["backends"][0]["runnable"] = json!(false);
    assert_eq!(recommended(&catalog), QWEN_EMBEDDING);
    catalog["models"][4]["backends"][0]["runnable"] = json!(true);
    catalog["models"][4]["task"] = json!("rerank");
    assert_eq!(recommended(&catalog), QWEN_EMBEDDING);
    catalog["models"][4]["task"] = json!("embed");
    for bad in ["bekko; echo bad".into(), "BEKKO".into(), "a".repeat(101)] {
        catalog["models"][4]["id"] = json!(bad);
        assert_eq!(recommended(&catalog), QWEN_EMBEDDING);
    }
}

#[test]
fn model_catalog_recommends_a_runnable_pair_for_each_platform() {
    let linux_windows = available(&catalog("not_installed", true, true), false);
    assert_eq!(
        pair(&linux_windows[0]),
        (QWEN_EMBEDDING, Some(QWEN_RERANKER))
    );
    assert_eq!(pair(&linux_windows[1]), (GTE_EMBEDDING, Some(GTE_RERANKER)));
    assert_eq!(linux_windows[0].choice().bytes, 2_406_021_959);
    assert_eq!(linux_windows[1].choice().bytes, 900_000_000);

    let mac_both = available(&catalog("not_installed", true, true), true);
    assert_eq!(pair(&mac_both[0]), (QWEN_EMBEDDING, Some(GTE_RERANKER)));
    assert!(mac_both[0].choice().label.contains("English-only reranker"));

    let mac = available(&catalog("not_installed", false, true), true);
    assert_eq!(pair(&mac[0]), (QWEN_EMBEDDING, Some(GTE_RERANKER)));
    assert!(mac[0].choice().label.contains("English-only reranker"));
    assert_eq!(pair(&mac[1]), (GTE_EMBEDDING, Some(GTE_RERANKER)));

    let only_embedding = available(&catalog("stale", false, false), true);
    assert_eq!(only_embedding.len(), 1);
    assert_eq!(pair(&only_embedding[0]), (QWEN_EMBEDDING, None));
    let choice = only_embedding[0].choice();
    assert_eq!(choice.bytes, 1_203_010_848);
    let panel = presentation::model_download_question(&[choice]);
    assert!(panel.body.ends_with(&[
        "Results won't be reordered by a reranker on this computer.".into(),
        "This model runs on this computer. Your text never leaves it.".into(),
    ]));
}

#[test]
fn model_catalog_counts_only_missing_downloads_and_skips_a_complete_offer() {
    let mut catalog = catalog("installed", true, true);
    let offers = available(&catalog, false);
    assert_eq!(offers[0].choice().bytes, 1_203_011_111);
    assert_eq!(
        offers[0]
            .downloads()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        [QWEN_RERANKER]
    );

    catalog["models"][2]["install_state"] = json!("installed");
    catalog["models"][3]["install_state"] = json!("installed");
    assert!(matches!(
        models::offers(&catalog, false).unwrap(),
        ModelOptions::Installed
    ));

    let none = json!({"models": [row(QWEN_EMBEDDING, 1, "not_installed", false)]});
    assert!(matches!(
        models::offers(&none, false).unwrap(),
        ModelOptions::Unavailable
    ));
}

#[test]
fn model_catalog_only_offers_the_missing_role_and_status_names_it() {
    let mut catalog = catalog("not_installed", true, true);
    catalog["models"][2]["install_state"] = json!("installed");
    let options = models::offers(&catalog, false).unwrap();
    assert_eq!(
        missing_model(&options).unwrap().problem(),
        "Search finds by meaning, but doesn't sort its results by a second model yet."
    );
    let offers = available(&catalog, false);
    assert_eq!(offers.len(), 1);
    assert_eq!(pair(&offers[0]), (GTE_EMBEDDING, Some(QWEN_RERANKER)));
    assert_eq!(
        offers[0]
            .downloads()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        [QWEN_RERANKER]
    );
    let question = download_question(&offers);
    assert!(question
        .body
        .iter()
        .any(|line| line.contains("Qwen3 Reranker")));
    assert!(!question
        .body
        .iter()
        .any(|line| line.contains("GTE ModernBERT")));
    assert_eq!(question.choices.last().unwrap(), "Not now");

    // On Linux the recommended reranker isn't installed, but another one is.
    catalog["models"][2]["install_state"] = json!("not_installed");
    catalog["models"][3]["install_state"] = json!("installed");
    let options = models::offers(&catalog, false).unwrap();
    assert_eq!(missing_model(&options), Some(LeftOver::SearchModels));
    let offers = available(&catalog, false);
    assert!(offers
        .iter()
        .all(|offer| offer.reranker.as_ref().unwrap().id == GTE_RERANKER));
    assert_eq!(
        offers
            .iter()
            .flat_map(Offer::downloads)
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        [QWEN_EMBEDDING, GTE_EMBEDDING]
    );
    assert!(!download_question(&offers)
        .body
        .iter()
        .any(|line| line.contains("GTE Reranker")));

    catalog["models"][2]["install_state"] = json!("installed");
    assert!(matches!(
        models::offers(&catalog, false).unwrap(),
        ModelOptions::Installed
    ));
    catalog["models"][1]["backends"][0]["runnable"] = json!(false);
    catalog["models"][3]["backends"][0]["runnable"] = json!(false);
    assert!(matches!(
        models::offers(&catalog, false).unwrap(),
        ModelOptions::Installed
    ));
}

#[test]
fn deferred_model_download_shows_one_plain_command_per_missing_model() {
    let offers = available(&catalog("not_installed", true, true), false);
    let (terminal, app): (Vec<_>, Vec<_>) = deferred_download_lines(&offers[0]).unzip();
    assert_eq!(
        terminal,
        [
            "To download local search models later, run:",
            "ck synapse models download qwen3-embedding-0.6b",
            "ck synapse models download qwen3-reranker-0.6b",
        ]
    );
    assert_eq!(
        app,
        [
            "You can download these local search models later:",
            "Qwen3 Embedding 0.6B",
            "Qwen3 Reranker 0.6B"
        ]
    );

    let offers = available(&catalog("installed", true, true), false);
    assert_eq!(
        deferred_download_lines(&offers[0])
            .map(|(terminal, _)| terminal)
            .collect::<Vec<_>>(),
        [
            "To download local search models later, run:",
            "ck synapse models download qwen3-reranker-0.6b",
        ]
    );
}

#[test]
fn model_backend_check_distinguishes_unsupported_and_uncertain() {
    assert!(unavailable_reason(&SynapseBackendCheck::Usable).is_none());
    assert!(unavailable_reason(&SynapseBackendCheck::UsableExperimental).is_none());
    assert!(unavailable_reason(&SynapseBackendCheck::ProcessorOnly).is_none());
    for (check, exact_words, checks_again) in [
        (
            SynapseBackendCheck::Unsupported,
            "no graphics hardware",
            false,
        ),
        (
            SynapseBackendCheck::Blocked("Restart the computer.".into()),
            "Restart the computer. Until then,",
            true,
        ),
        (SynapseBackendCheck::Uncertain, "couldn't decide", true),
    ] {
        let panel = presentation::search_unavailable_question(&unavailable_reason(&check).unwrap());
        assert_eq!(panel.choices, ["Continue"]);
        assert_eq!(panel.selected, 0);
        assert!(panel.body[0].contains(exact_words));
        assert!(
            panel.body[0].contains("search works by exact words")
                || panel.body[0].contains("Search works by exact words")
        );
        assert_eq!(
            panel.body[0].contains("check again next time"),
            checks_again
        );
    }
}

type Call = (&'static str, Value, Value);
struct FakeSynapse(VecDeque<Call>);

impl ModelCalls for FakeSynapse {
    async fn model_call(&mut self, method: &str, params: Value) -> Result<Value, CkError> {
        let (expected_method, expected_params, body) = self
            .0
            .pop_front()
            .expect("unexpected extra model operation");
        assert_eq!(method, expected_method);
        assert_eq!(params, expected_params);
        wire::operation_result(json!({"result": body}))
    }
}

struct StartingCatalog {
    refusals: usize,
    reason: &'static str,
    calls: usize,
}

impl ModelCalls for StartingCatalog {
    async fn model_call(&mut self, method: &str, params: Value) -> Result<Value, CkError> {
        assert_eq!(method, "models.catalog");
        assert_eq!(params, json!({"runnable_here": true}));
        self.calls += 1;
        if self.calls <= self.refusals {
            return Err(CkError::Rejected {
                code: Some(self.reason.into()),
                message: self.reason.into(),
            });
        }
        Ok(catalog("not_installed", true, true))
    }
}

#[tokio::test(start_paused = true)]
async fn model_catalog_retries_a_warming_route_but_not_other_refusals() {
    let mut client = StartingCatalog {
        refusals: 2,
        reason: "module_warming",
        calls: 0,
    };
    let offers = catalog_check(
        catalog_while_warming(&mut client, false),
        std::future::pending(),
    )
    .await;
    assert!(matches!(offers.unwrap(), ModelOptions::Available(_)));
    assert_eq!(client.calls, 3);

    client.calls = 0;
    client.reason = "owner_required";
    let error = catalog_while_warming(&mut client, false).await.unwrap_err();
    assert!(
        matches!(error, CkError::Rejected { code: Some(code), .. } if code == "owner_required")
    );
    assert_eq!(client.calls, 1);
}

#[tokio::test(start_paused = true)]
async fn model_catalog_stops_on_interrupt_or_after_thirty_seconds() {
    let mut client = StartingCatalog {
        refusals: usize::MAX,
        reason: "module_warming",
        calls: 0,
    };
    let start = time::Instant::now();
    let interrupted = catalog_check(
        catalog_while_warming(&mut client, false),
        time::sleep(Duration::from_millis(1500)),
    )
    .await;
    assert!(matches!(
        interrupted,
        Err(CkError::RenderedExit { exit_code: 130 })
    ));
    assert_eq!(client.calls, 2);
    assert_eq!(start.elapsed(), Duration::from_millis(1500));

    let start = time::Instant::now();
    let timeout = catalog_check(
        catalog_while_warming(&mut client, false),
        std::future::pending(),
    )
    .await;
    assert!(
        matches!(timeout, Err(CkError::Message(message)) if message == "model catalog check timed out")
    );
    assert_eq!(start.elapsed(), Duration::from_secs(30));
}

fn status(state: &str) -> Value {
    json!({"kind": "models.download", "job_id": JOB, "state": state})
}

fn fake_synapse(statuses: impl IntoIterator<Item = Value>) -> FakeSynapse {
    FakeSynapse(job(QWEN_EMBEDDING, JOB, statuses).collect())
}

fn job(
    id: &str,
    job: &str,
    statuses: impl IntoIterator<Item = Value>,
) -> impl Iterator<Item = Call> {
    let params = json!({"job_id": job});
    std::iter::once((
        "models.download",
        json!({"catalog_id": id}),
        json!({"job_id": job, "state": "queued"}),
    ))
    .chain(
        statuses
            .into_iter()
            .map(move |body| ("model.status", params.clone(), body)),
    )
}

#[tokio::test(start_paused = true)]
async fn model_download_reads_runnable_catalog_then_downloads_each_selected_model_in_order() {
    let mut fake = FakeSynapse(
        std::iter::once((
            "models.catalog",
            json!({"runnable_here": true}),
            catalog("not_installed", false, true),
        ))
        .chain(job(QWEN_EMBEDDING, "embed-job", [status("committed")]))
        .chain(job(GTE_RERANKER, "rerank-job", [status("committed")]))
        .collect(),
    );
    let ModelOptions::Available(offers) = catalog_offers(&mut fake, true).await.unwrap() else {
        panic!("expected runnable model choices");
    };
    let mut reports = Vec::new();
    assert!(
        download_offer(
            &mut fake,
            &offers[0],
            |_, _| {},
            |model, result| {
                reports.push((model.id.clone(), result.is_ok()));
            }
        )
        .await
    );
    assert_eq!(
        reports,
        [
            (QWEN_EMBEDDING.to_owned(), true),
            (GTE_RERANKER.to_owned(), true)
        ]
    );
    assert!(fake.0.is_empty());
}

#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn model_processor_notice_is_visible_in_both_terminals_only_on_first_install() {
    use presentation::{ScreenRenderer, SetupLog, TerminalRenderer};

    let root = cortexkit_test_support::ScratchDir::new("setup-processor-notice");
    let notice = || search_hardware_notice(&SynapseBackendCheck::ProcessorOnly, true).unwrap();
    assert!(search_hardware_notice(&SynapseBackendCheck::ProcessorOnly, false).is_none());
    assert!(search_hardware_notice(&SynapseBackendCheck::Usable, true).is_none());

    let mut screen = ScreenRenderer::new(SetupLog::at(root.join("screen.log")).unwrap(), false);
    let mut view = ck_ui::setup::SetupView::default();
    screen.handle(notice());
    screen.fill(&mut view);
    assert_eq!(view.messages, [PROCESSOR_ONLY]);

    let output = Output::default();
    let mut plain = TerminalRenderer::new(
        output.clone(),
        SetupLog::at(root.join("plain.log")).unwrap(),
        false,
        false,
        false,
    );
    plain.handle(notice());
    plain.check().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.0.lock().unwrap()).trim_end(),
        PROCESSOR_ONLY
    );
}

#[tokio::test(start_paused = true)]
async fn model_download_preserves_experimental_status_but_processor_notice_is_not_limited() {
    for (check, outcome, expected_state, expected_text) in [
        (
            SynapseBackendCheck::Usable,
            "committed",
            "done",
            "search models ready",
        ),
        (
            SynapseBackendCheck::ProcessorOnly,
            "committed",
            "done",
            "search models ready",
        ),
        (
            SynapseBackendCheck::Usable,
            "cancelled",
            "limited",
            "not all model downloads finished",
        ),
        (
            SynapseBackendCheck::UsableExperimental,
            "committed",
            "limited",
            "Experimental on this computer: not yet tested on this hardware.",
        ),
        (
            SynapseBackendCheck::UsableExperimental,
            "cancelled",
            "limited",
            "Experimental on this computer: not yet tested on this hardware.",
        ),
    ] {
        let output = Output::default();
        let stream = presentation::SetupStream::new(output.clone(), None, false, false);
        stream.start(None);
        let session = SetupSession::Stream(stream);
        let _events = session.event_scope();
        let processor_only = check == SynapseBackendCheck::ProcessorOnly;
        let (offers, mut engine) = if processor_only {
            presentation::emit(search_hardware_notice(&check, true).unwrap());
            (
                available(&json!({"models":[marked_embedding()]}), false),
                FakeSynapse(job(BEKKO, JOB, [status(outcome)]).collect()),
            )
        } else {
            (
                available(&catalog("not_installed", false, false), false),
                fake_synapse([status(outcome)]),
            )
        };

        download_selected_offer(&session, &mut engine, &offers[0], check)
            .await
            .unwrap();
        assert!(engine.0.is_empty());

        let output = output.0.lock().unwrap();
        let events: Vec<Value> = String::from_utf8_lossy(&output)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let parts: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "part" && event["component"] == "synapse")
            .collect();
        assert_eq!(parts.len(), 2, "{events:?}");
        assert_eq!(parts[0]["state"], "model_download");
        assert_eq!(parts[1]["schema"], "ck.setup.event/v1");
        assert_eq!(parts[1]["state"], expected_state);
        assert_eq!(parts[1]["text"], expected_text);
        if processor_only {
            let notices: Vec<_> = events
                .iter()
                .filter(|event| event["type"] == "notice")
                .collect();
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0]["text"], PROCESSOR_ONLY);
            assert!(notices[0]["causes"].is_null());
            assert!(
                events.iter().position(|event| event["type"] == "notice")
                    < events.iter().position(|event| event["type"] == "part")
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn model_download_reports_bytes_and_verification_before_commit() {
    let mut fetching = status("downloading");
    fetching["bytes_done"] = json!(600_000_000);
    fetching["bytes_total"] = json!(1_203_010_848);
    let mut fake = fake_synapse([fetching, status("verifying"), status("committed")]);
    let mut progress = Vec::new();
    download(&mut fake, QWEN_EMBEDDING, |update, _| progress.push(update))
        .await
        .unwrap();
    assert_eq!(
        progress
            .iter()
            .map(|update| update.phrase.as_str())
            .collect::<Vec<_>>(),
        [
            "queued",
            "downloading the model, 600 MB of 1.2 GB",
            "verifying"
        ]
    );
    assert_eq!(progress[1].done_bytes, Some(600_000_000));
    assert_eq!(progress[1].total_bytes, Some(1_203_010_848));
    assert_eq!(progress[2].done_bytes, None);
    assert!(fake.0.is_empty());
}

#[tokio::test(start_paused = true)]
async fn model_download_reports_storage_full() {
    let mut failed = status("failed");
    failed["error"] = json!({"code": "download_failed", "details": {"file": "model.bin", "reason": "storage_full"}});
    let result = download(&mut fake_synapse([failed]), QWEN_EMBEDDING, |_, _| {}).await;
    assert!(matches!(result, Err(DownloadError::DiskFull)), "{result:?}");
}

#[tokio::test(start_paused = true)]
async fn model_download_detects_cancellation() {
    let result = download(
        &mut fake_synapse([status("cancelled")]),
        QWEN_EMBEDDING,
        |_, _| {},
    )
    .await;
    assert!(
        matches!(result, Err(DownloadError::Cancelled)),
        "{result:?}"
    );
}
