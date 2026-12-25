#![forbid(unsafe_code)]

//! A program that an update replaces while the real service runs it as a
//! module. Setup and upgrade also run `ck-bus` and `ck-claustrum` as commands;
//! `vault-cli.rs`, which stands in for them in other tests, answers those here.

#[path = "vault-cli.rs"]
mod vault_cli;

use subc_client_rs::{
    async_trait, HandlerOutcome, HealthReport, ModuleHandler, RequestCtx, ServeOptions,
};
use subc_protocol::{
    manifest::{Concurrency, ModuleManifest, ProviderRole},
    session::HealthStatus,
};

struct Module;

#[async_trait]
impl ModuleHandler for Module {
    async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }

    async fn health(&self) -> HealthReport {
        let program = std::env::current_exe().unwrap();
        let installation = program.parent().unwrap().parent().unwrap();
        if program.ends_with("ck-claustrum") && installation.join("claustrum/locked").exists() {
            return HealthReport {
                status: HealthStatus::Degraded,
                metrics: Some(serde_json::json!({"locked": "password_needed"})),
                ..HealthReport::ok()
            };
        }
        HealthReport::ok()
    }
}

fn main() {
    let program = std::env::current_exe().unwrap();
    let program = program.file_name().unwrap().to_str().unwrap();
    if std::env::args().nth(1).as_deref() == Some("--version") {
        match program {
            "ck-aft" => return println!("ck-aft 1.0.0"),
            // A program of the core release that is newer than the release
            // itself would be left alone.
            "ck-nats-server" => return println!("ck-nats-server 0.1.1"),
            _ => {}
        }
    } else if std::env::var_os("SUBC_MODULE_ID").is_some() {
        return tokio::runtime::Runtime::new().unwrap().block_on(serve());
    }
    vault_cli::main();
}

async fn serve() {
    let id = std::env::var("SUBC_MODULE_ID").unwrap();
    let manifest = ModuleManifest::builder(&id, "1.0.0")
        .provides(vec![ProviderRole::ToolProvider {
            tools: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::ModuleManaged,
            emits_push: false,
            sub_supervises: false,
        }])
        .build();
    let (_handle, serving) = ServeOptions::default()
        .serve_from_env_with_handle(manifest, Module)
        .await
        .unwrap()
        .expect("started by the service");
    serving.await.unwrap();
}
