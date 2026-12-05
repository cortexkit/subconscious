use super::*;
use std::collections::VecDeque;

const JOB: &str = "fixture-job";

fn catalog(state: &str, runnable: bool) -> Value {
    json!({"models": [{
        "id": "qwen3-embedding-0.6b",
        "download_bytes": 1_203_010_848_u64,
        "install_state": state,
        "backends": [{"runnable": runnable}]
    }]})
}

#[test]
fn model_catalog_offers_only_missing_or_stale_models_with_a_runnable_backend() {
    assert_eq!(wire::offer(&catalog("installed", true)).unwrap(), None);
    assert_eq!(wire::offer(&catalog("not_installed", false)).unwrap(), None);
    for (state, update) in [("not_installed", false), ("stale", true)] {
        assert_eq!(
            wire::offer(&catalog(state, true)).unwrap(),
            Some(ModelOffer {
                bytes: 1_203_010_848,
                update
            })
        );
    }
}

struct FakeSynapse(VecDeque<Value>);

impl ModelCalls for FakeSynapse {
    async fn model_call(&mut self, method: &str, params: Value) -> Result<Value, CkError> {
        let body = self
            .0
            .pop_front()
            .expect("unexpected extra model operation");
        if body["kind"].is_null() {
            assert_eq!(method, "models.download");
            assert_eq!(params, json!({"catalog_id": "qwen3-embedding-0.6b"}));
        } else {
            assert_eq!(method, "model.status");
            assert_eq!(params, json!({"job_id": JOB}));
        }
        wire::operation_result(json!({"result": body}))
    }
}

fn status(state: &str) -> Value {
    json!({"kind": "models.download", "job_id": JOB, "state": state})
}

fn fake_synapse(statuses: impl IntoIterator<Item = Value>) -> FakeSynapse {
    let queued = json!({"job_id": JOB, "state": "queued"});
    FakeSynapse(std::iter::once(queued).chain(statuses).collect())
}

#[tokio::test(start_paused = true)]
async fn model_download_reports_bytes_and_verification_before_commit() {
    let mut fetching = status("downloading");
    fetching["bytes_done"] = json!(600_000_000);
    fetching["bytes_total"] = json!(1_203_010_848);
    let mut fake = fake_synapse([fetching, status("verifying"), status("committed")]);
    let mut progress = Vec::new();
    download(&mut fake, |line| progress.push(line))
        .await
        .unwrap();
    assert_eq!(
        progress,
        [
            "queued",
            "downloading the model, 600 MB of 1.2 GB",
            "verifying"
        ]
    );
    assert!(fake.0.is_empty());
}

#[tokio::test(start_paused = true)]
async fn model_download_reports_storage_full() {
    let mut failed = status("failed");
    failed["error"] = json!({"code": "download_failed", "details": {"file": "model.bin", "reason": "storage_full"}});
    let result = download(&mut fake_synapse([failed]), |_| {}).await;
    assert!(matches!(result, Err(DownloadError::DiskFull)), "{result:?}");
}

#[tokio::test(start_paused = true)]
async fn model_download_detects_cancellation() {
    let result = download(&mut fake_synapse([status("cancelled")]), |_| {}).await;
    assert!(
        matches!(result, Err(DownloadError::Cancelled)),
        "{result:?}"
    );
}
