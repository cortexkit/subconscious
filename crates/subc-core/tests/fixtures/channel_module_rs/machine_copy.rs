use super::*;

use subc_client_rs::HealthReport;
use subc_protocol::manifest::{
    SelfSignalDeclaration, SelfSignalEffect, SelfSignalKind, SignalAnchor,
};

const REPORT_GAUGE: &str = "machine_report_in_flight";

pub(super) fn report_signals() -> Vec<SelfSignalDeclaration> {
    vec![SelfSignalDeclaration {
        name: REPORT_GAUGE.to_owned(),
        kind: SelfSignalKind::Busy,
        effect: SelfSignalEffect::Observe,
        anchored_to: SignalAnchor::HealthGauges {
            gauges: vec![REPORT_GAUGE.to_owned()],
        },
        cadence: None,
        domain: None,
        note: None,
    }]
}

pub(super) fn health(root: &Path, id: &str) -> HealthReport {
    let mut report = HealthReport::ok();
    if id == "callosum" {
        report.metrics = Some(json!({REPORT_GAUGE: u8::from(root.join(REPORT_GAUGE).exists())}));
    } else {
        report.detail = Some("no health implementation; inherited default".to_owned());
    }
    report
}

pub(super) fn startup(root: &Path, id: &str, record: &Path) {
    let mut starts = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(format!("{id}.started")))
        .unwrap();
    let body = fs::read(record)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    writeln!(
        starts,
        "{}",
        json!({"pid": std::process::id(), "record": body})
    )
    .unwrap();
}

pub(super) async fn serve_reports(root: PathBuf, handle: ModuleHandle) {
    let command = root.join("machine-account-command");
    loop {
        if let Ok(body) = fs::read(&command) {
            fs::remove_file(&command).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let epoch = request["at_ms"].as_u64().unwrap();
            // The account reporter is still doing work until it has recorded
            // the daemon's answer, even when it has no incoming routes.
            let busy = root.join(REPORT_GAUGE);
            fs::write(&busy, []).unwrap();
            let result = if request["op"] == "machine.replaced" {
                handle
                    .machine_replaced(epoch, request["same_key"].as_bool().unwrap())
                    .await
            } else {
                handle.machine_account_told(epoch).await
            };
            let (response, wire) = match result {
                Ok(()) => ("ok".to_owned(), json!({"op":request["op"]})),
                Err(ScopeCallError::Refused {
                    code,
                    message,
                    detail,
                }) => {
                    let mut body = json!({"code":code,"message":message});
                    if let Some(detail) = detail {
                        body["detail"] = detail;
                    }
                    (code, body)
                }
                Err(error) => (error.to_string(), serde_json::Value::Null),
            };
            fs::write(root.join("machine-account-wire"), wire.to_string()).unwrap();
            fs::write(root.join("machine-account-result"), response).unwrap();
            fs::remove_file(busy).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
