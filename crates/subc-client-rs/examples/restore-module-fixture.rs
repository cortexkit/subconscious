//! A supervised module used by the real-daemon restore SDK tests.
#![forbid(unsafe_code)]

use serde_json::{json, Value};
use std::{error::Error, fs, path::PathBuf, time::Duration};
use subc_client_rs::{HandlerOutcome, ModuleHandle, ModuleHandler, RequestCtx, ScopeCallError};
use subc_control::restore::*;
use subc_protocol::manifest::ModuleManifest;

struct Fixture;

#[subc_client_rs::async_trait]
impl ModuleHandler for Fixture {
    async fn handle(&self, _: RequestCtx, _: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(Vec::new())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let root = PathBuf::from(std::env::var_os("RESTORE_MODULE_FIXTURE").ok_or("no fixture root")?);
    if let [_, subc, connection, restore, worker, run] =
        std::env::args_os().collect::<Vec<_>>().as_slice()
    {
        if subc == "--subc" && restore == "restore" && worker == "--worker" {
            return drive(
                PathBuf::from(connection),
                run.to_string_lossy().into_owned(),
                root,
            )
            .await;
        }
    }
    let id = std::env::var(subc_protocol::SUBC_MODULE_ID_ENV)?;
    let (module, serving) = subc_client_rs::serve_from_env_with_handle(
        ModuleManifest::builder(&id, "0.1.0").build(),
        Fixture,
    )
    .await?;
    let serving = tokio::spawn(serving);
    match id.as_str() {
        "engram" => {
            let backup = serde_json::from_slice(&fs::read(root.join("backup.json"))?)?;
            module.restore_backup_seen(backup).await?;
        }
        "callosum" => module.restore_computers_seen(None, vec![]).await?,
        _ => (),
    }
    fs::write(
        root.join("machine-id.tmp"),
        module.machine_id().ok_or("no machine ID")?.as_str(),
    )?;
    fs::rename(root.join("machine-id.tmp"), root.join("machine-id"))?;
    let request = loop {
        match fs::read(root.join("request.json")) {
            Ok(bytes) => break serde_json::from_slice::<Value>(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tokio::select! {
                    _ = module.closed() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_millis(20)) => (),
                }
            }
            Err(error) => return Err(error.into()),
        }
    };
    let outcome = match call(&module, &request).await {
        Ok(body) => body,
        Err(ScopeCallError::Refused {
            code,
            message,
            detail,
        }) => {
            json!({"code":code,"message":message,"detail":detail})
        }
        Err(error) => return Err(error.into()),
    };
    fs::write(root.join("reply.tmp"), serde_json::to_vec(&outcome)?)?;
    fs::rename(root.join("reply.tmp"), root.join("reply.json"))?;
    serving.await??;
    Ok(())
}

async fn drive(
    connection: PathBuf,
    run: String,
    root: PathBuf,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use subc_client_rs::{ConsumerOptions, SubcConsumer};
    let mut secret = String::new();
    std::io::stdin().read_line(&mut secret)?;
    let client = SubcConsumer::connect_local(&connection, ConsumerOptions::default()).await?;
    client
        .restore_drive_run(
            &RestoreDriveRequest::new(run.clone()).with_worker(secret.trim_end().into(), 0),
        )
        .await?;
    let add = serde_json::from_value(json!({"op":RESTORE_TODO_ADD,"run":run,"rows":[
        {"id":"review-settings","module":"ck","code":"review_settings","group":"settings","values":{},"done":false},
        {"id":"review-other-settings","module":"ck","code":"review_settings","group":"settings","values":{},"done":false}
    ]}))?;
    client.restore_todo_add(&add).await?;
    fs::write(root.join("todo-added"), b"yes")?;
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    while root.join("keep-worker").is_file() && tokio::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

async fn call(module: &ModuleHandle, request: &Value) -> Result<Value, ScopeCallError> {
    let run = || request["run"].as_str().expect("run in fixture request");
    match request["op"].as_str().unwrap() {
        RESTORE_STATUS => module.restore_status().await,
        RESTORE_RUN => module.restore_run(run()).await,
        RESTORE_TODO => module.restore_todo("review-settings", true).await,
        RESTORE_BACKUP_READY => module
            .restore_backup_ready(&RestoreBackupReadyRequest::new(
                run().into(),
                "fixture-backup".into(),
                "a".repeat(64),
            ))
            .await
            .map(|()| Value::Null),
        RESTORE_WATCH => {
            let mut watch = module.restore_watch().await?;
            let status = watch.next().await?.expect("a restore status");
            watch.unsubscribe();
            assert_eq!(watch.next().await?, None);
            Ok(json!({"status": status}))
        }
        op => panic!("unexpected fixture operation {op}"),
    }
}
