use super::*;

const DEFAULT: &str = "qwen3-asr-1.7b";
const OTHER: &str = "parakeet-tdt-0.6b-v3";
const DEFAULT_NAME: &str = "Qwen3-ASR 1.7B";
const OTHER_NAME: &str = "Parakeet TDT 0.6B v3";
const SETTING: &str = "/local_speech_model";

#[derive(Clone, Copy)]
pub(super) enum Pick {
    Default,
    OtherUnprotected,
    OtherRefused,
    RestoreDefault,
}

impl Pick {
    pub(super) fn index(self) -> usize {
        usize::from(matches!(self, Self::OtherUnprotected | Self::OtherRefused))
    }

    fn id(self) -> &'static str {
        [DEFAULT, OTHER][self.index()]
    }
}

pub(super) fn index(base: &str, fixture: &SetupFixture) -> (Value, BTreeMap<String, Vec<u8>>) {
    let (mut document, mut assets) = synapse_index(base, fixture, true);
    let target = host_target();
    let mut asset = |name| {
        let archive = fixture_archive(fixture._root.path(), name, &format!("{name} 0.1.0"), 0);
        let path = format!("/{name}.zip");
        let entry = fixture_asset(
            format!("{base}{path}"),
            sha256_hex(&archive),
            archive.len() as u64,
            Some("0.1.0"),
        );
        assets.insert(path, archive);
        (name, entry)
    };
    document["components"]["fusiform"] = index_component(
        "fusiform-v0.1.0",
        Some("0.1.0"),
        &target,
        [asset("ck-fusiform"), asset("ck-models")],
    );
    document["components"]["striatum"] = index_component(
        "striatum-v0.1.0",
        Some("0.1.0"),
        &target,
        [asset("ck-striatum")],
    );
    document["components"]["colliculus"] = index_component(
        "colliculus-v0.1.0",
        Some("0.1.0"),
        &target,
        [asset("ck-colliculus")],
    );
    (document, assets)
}

pub(super) fn module_calls(pick: Pick) -> Vec<ScriptedControlStep> {
    let row = |id, name, publisher, note, download_bytes, languages| {
        json!({
            "id":id, "name":name, "publisher":publisher, "task":"transcribe", "note":note,
            "languages":languages, "download_bytes":download_bytes, "install_state":"not_installed",
            "default_for_task":id == OTHER, "backends":[{"backend":"cuda","runnable":true}]
        })
    };
    let catalog = json!({"catalog_revision":2, "models":[
        row(OTHER, OTHER_NAME, "NVIDIA", "Smaller and faster, and the better choice for Czech, Danish, Finnish, Hungarian, Romanian and Swedish. Knows 25 European languages. It doesn't notice any other language and writes wrong text then.", 2_509_472_233_u64,
            ["bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt", "mt", "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk"].as_slice()),
        row(DEFAULT, DEFAULT_NAME, "Qwen (Alibaba)", "Recognizes the language itself and gets names right more often. Needs more memory.", 4_703_055_333_u64,
            ["zh", "en", "de", "es", "fr", "it", "ja", "ko", "pt", "ru", "ar", "id", "th", "vi", "tr", "nl", "sv", "da", "fi", "pl", "ms", "hi"].as_slice()),
    ]});
    vec![
        health_ok("colliculus"),
        setup_call(
            "setup-model",
            "synapse",
            "models.catalog",
            json!({"task":"transcribe", "runnable_here":true}),
            Ok(catalog),
        ),
        // A queued job never reports completion. Setup must not even ask for its status.
        setup_call(
            "setup-model",
            "synapse",
            "models.download",
            json!({"catalog_id":pick.id()}),
            Ok(json!({"job_id":"speech-job", "state":"queued"})),
        ),
    ]
}

pub(super) fn setting_calls(pick: Pick) -> Vec<Vec<LocalStep>> {
    let schema = (
        json!({"op":"config.schema", "module_id":"colliculus"}),
        Ok(
            json!({"op":"config.schema", "module_id":"colliculus", "schema_digest":format!("sha256:{}", "a".repeat(64)),
                "schema":{"type":"object", "properties":{"local_speech_model":{"type":"string", "enum":[DEFAULT, OTHER], "default":DEFAULT}}}
            }),
        ),
    );
    let current = if matches!(pick, Pick::RestoreDefault) {
        OTHER
    } else {
        DEFAULT
    };
    let mut session = vec![(
        json!({"op":"config.show", "module_id":"colliculus"}),
        Ok(
            json!({"op":"config.show", "module_id":"colliculus", "stamped":matches!(pick, Pick::OtherRefused),
                "base_generation":0, "effective":{"local_speech_model":current}, "sources":{}, "layers":[]
            }),
        ),
    )];
    if pick.id() != current {
        let view = safety_plan("colliculus", SETTING, json!(current), json!(pick.id()));
        session.push((
            json!({"op":"config.plan", "base_generations":{"colliculus":0}, "edits":[
                {"module_id":"colliculus", "layer":"user", "path":SETTING, "set":pick.id()}
            ]}),
            Ok(json!({"op":"config.plan","view":view})),
        ));
        session.push((
            json!({"op":"config.apply", "digest":view["digest"]}),
            if matches!(pick, Pick::OtherRefused) {
                Err(subc_protocol::ErrorBody::new(
                    "operator_declined",
                    "the person declined",
                ))
            } else {
                Ok(json!({"op":"config.apply", "generation":1, "restart_required":false}))
            },
        ));
        if matches!(pick, Pick::OtherRefused) {
            session.push((
                json!({"op":"config.plan_discard", "digest":view["digest"]}),
                Ok(json!({"op":"config.plan_discard"})),
            ));
        }
    }
    vec![vec![schema], session]
}

pub(super) fn check_question(question: &Value) {
    assert_eq!(question["title"], "Voice messages");
    assert_eq!(
        question["choices"][0]["label"],
        "Qwen3-ASR 1.7B — about 4.7 GB"
    );
    assert_eq!(
        question["choices"][1]["label"],
        "Parakeet TDT 0.6B v3 — about 2.5 GB"
    );
    assert_eq!(
        question["choices"].as_array().unwrap().last().unwrap()["label"],
        "Not now"
    );
    assert_eq!(question["selected"], 2);
    assert_eq!(question["leave"], "Not now");
}

pub(super) fn check_outcome(pick: Pick, lines: &[Value]) {
    let name = [DEFAULT_NAME, OTHER_NAME][pick.index()];
    let size = ["4.7 GB", "2.5 GB"][pick.index()];
    let refused = matches!(pick, Pick::OtherRefused);
    let follow_up = if refused {
        format!(
            "Voice and Media uses {DEFAULT_NAME} until you choose {OTHER_NAME} in its settings."
        )
    } else {
        "Voice messages use it as soon as it is ready.".into()
    };
    let note = format!("{name} is downloading in the background (about {size}). {follow_up}");
    assert!(
        lines
            .iter()
            .any(|line| line["type"] == "summary_note" && line["text"] == note),
        "{lines:?}"
    );
    let approval = format!("If asked, approve the change to use {name} for voice messages.");
    assert_eq!(
        lines
            .iter()
            .any(|line| line["type"] == "notice" && line["text"] == approval),
        refused
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_speech_models_applies_the_other_model_without_asking_when_unprotected() {
    full_install(Pick::OtherUnprotected, false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_speech_models_refused_approval_still_downloads_and_finishes() {
    full_install(Pick::OtherRefused, false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_speech_models_restores_the_default_if_it_was_overridden() {
    full_install(Pick::RestoreDefault, false, false).await;
}
