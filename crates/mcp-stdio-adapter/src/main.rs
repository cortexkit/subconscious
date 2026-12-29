#![forbid(unsafe_code)]

use std::{env, error::Error, ffi::OsString, path::PathBuf, process};

use cortexkit_cli_output::{outln, write_all};
use mcp_stdio_adapter::{
    adapter::{AdapterHandler, ClaustrumCredentialResolver, CONNECTORS_LIST, CONNECTORS_WATCH},
    attestation::StartupAttestation,
    settings::{UserSettings, MODULE_ID},
};
use serde_json::json;
use subc_client_rs::serve_with_handle;
use subc_protocol::{
    manifest::{
        CapabilityDeclarations, Concurrency, IdentityScope, ManagementOperation,
        ManagementOperationKind, ModuleManifest, ObservabilityKind, ObservabilitySurface,
        OperationDelivery, ProviderRole,
    },
    peer::OPERATOR_APP_CAPABILITY,
};

static LOGGER_INSTALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

fn main() {
    subc_os::protect_current_thread().expect("protect main thread");
    let runtime = runtime(subc_os::protect_current_thread).expect("build the runtime");
    let exit_code = match runtime.block_on(run()) {
        Ok(()) => 0,
        Err(error) => {
            if LOGGER_INSTALLED.load(std::sync::atomic::Ordering::Relaxed) {
                tracing::error!("adapter failed: {error}");
            } else {
                // Offline probes and attestation refusals have no logger yet.
                eprintln!("ck-mcp-stdio-adapter: {error}");
            }
            1
        }
    };
    process::exit(exit_code);
}

/// The async runtime, in which every thread runs `protect` before anything
/// else. On Windows, another program of the same account could otherwise take
/// over one of them.
fn runtime(protect: fn() -> std::io::Result<()>) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(move || protect().expect("protect runtime thread"))
        .enable_all()
        .build()
}

async fn run() -> Result<()> {
    // Emit static discovery data before attestation, config, or daemon setup so
    // offline checks can inspect the binary without runtime side effects.
    if env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--manifest")
    {
        print_manifest(manifest())?;
        return Ok(());
    }

    if env::args_os().any(|arg| arg == "--version") {
        outln!("ck-mcp-stdio-adapter {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if env::args_os().any(|arg| arg == "--help" || arg == "-h") {
        outln!("usage: ck-mcp-stdio-adapter --subc <connection-file>");
        return Ok(());
    }

    // This is intentionally first: no config read or daemon connection may occur
    // before a hand-launched process is refused.
    // The SDK reuses the same validated channel or cached legacy launch nonce.
    StartupAttestation::require()?;
    let _logger = cortexkit_log::init_from_env()?;
    LOGGER_INSTALLED.store(true, std::sync::atomic::Ordering::Relaxed);
    tracing::info!("adapter starting");

    let args = StartupArgs::parse(env::args_os().skip(1))?;
    let connection_file = args.subc_connection_file.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "missing --subc <connection-file>",
        )
    })?;

    let credential_resolver = ClaustrumCredentialResolver::new(connection_file.clone());
    let handler = AdapterHandler::managed(
        UserSettings::locate()?,
        std::sync::Arc::new(credential_resolver),
    )
    .protecting_connection_file(connection_file.clone());
    let (_handle, serve_future) = serve_with_handle(&connection_file, manifest(), handler).await?;
    serve_future.await?;
    Ok(())
}

fn manifest_json(manifest: ModuleManifest) -> Result<serde_json::Value> {
    let mut value = serde_json::to_value(manifest)?;
    // The adapter executes third-party servers; its identity must never qualify
    // their calls for first-party automatic grants.
    value["hosts_third_party_code"] = serde_json::Value::Bool(true);
    value
        .as_object_mut()
        .expect("serialized module manifest is an object")
        .insert(
            "runtime_computed".to_string(),
            serde_json::Value::Array(Vec::new()),
        );
    Ok(value)
}

fn print_manifest(manifest: ModuleManifest) -> Result<()> {
    let mut text = serde_json::to_string(&manifest_json(manifest)?)?;
    text.push('\n');
    write_all(text.as_bytes())?;
    Ok(())
}

fn manifest() -> ModuleManifest {
    ModuleManifest::builder(MODULE_ID, env!("CARGO_PKG_VERSION"))
        .display_name(Some("Local MCP Servers".to_string()))
        .expect("the display name is valid")
        .module_name(Some("ck-mcp-stdio-adapter".into()))
        .expect("the module name is valid")
        .icon("plug")
        .expect("the icon name is valid")
        .provides(vec![ProviderRole::ManagementSurface {
        operations: vec![
            ManagementOperation {
                name: "tools/list".to_string(),
                kind: ManagementOperationKind::Query,
                description: Some(
                    "List the MCP tools exposed by the configured child servers and return their names, descriptions, and input schemas."
                        .to_string(),
                ),
            },
            ManagementOperation {
                name: "tools/call".to_string(),
                kind: ManagementOperationKind::Mutate,
                description: Some(
                    "Invoke a named tool on a configured child server and return the child's MCP result."
                        .to_string(),
                ),
            },
            ManagementOperation {
                name: "mcp.server_entry".to_string(),
                kind: ManagementOperationKind::Query,
                description: Some(
                    "Read an installed MCP server entry and its digest without resolving credentials."
                        .to_string(),
                ),
            },
            ManagementOperation {
                name: "mcp.server_list".to_string(),
                kind: ManagementOperationKind::Query,
                description: Some(
                    "List installed MCP server slugs, digests, and disabled flags for reserved:plexus."
                        .to_string(),
                ),
            },
            ManagementOperation {
                name: CONNECTORS_LIST.to_string(),
                kind: ManagementOperationKind::Query,
                description: Some(
                    "See the MCP servers set up on this computer, whether they run, and which folders they may change."
                        .to_string(),
                ),
            },
            ManagementOperation {
                name: CONNECTORS_WATCH.to_string(),
                kind: ManagementOperationKind::Query,
                description: Some(
                    "Be told when an MCP server on this computer changes or stops."
                        .to_string(),
                ),
            },
        ],
        config_schema: json!({"type": "object"}),
        observability: vec![ObservabilitySurface {
            name: "health".to_string(),
            kind: ObservabilityKind::Snapshot,
        }],
        identity_scope: vec![IdentityScope::Project, IdentityScope::Session],
        concurrency: Concurrency::ModuleManaged,
    }])
    // A paired phone shows these two operations beside a switch.
    .operation_title(CONNECTORS_LIST, "See local MCP servers")
    .expect("the operation is declared above and its title is plain text")
    .operation_title(CONNECTORS_WATCH, "Follow local MCP servers")
    .expect("the operation is declared above and its title is plain text")
    .operation_delivery(
        [(CONNECTORS_WATCH.to_string(), OperationDelivery::WATCH)].into(),
    )
    // Do not add `scope-federated/v1`. Connected Devices opens every route of a
    // paired device under a federated scope once a module declares it, phones
    // included, and the connectors operations refuse every scoped route.
    .capabilities(Some(CapabilityDeclarations {
        provides: vec![
            // Callers send `expect_digest` on tool routes only to an adapter that declares this.
            EXPECT_DIGEST_CAPABILITY.to_string(),
            // Asks the daemon to say when a route comes from the desktop app.
            OPERATOR_APP_CAPABILITY.to_string(),
        ],
        requires: Vec::new(),
        must_never_reach: Vec::new(),
    }))
    .build()
}

const EXPECT_DIGEST_CAPABILITY: &str = "mcp-expect-digest/v1";

#[derive(Debug, Default)]
struct StartupArgs {
    subc_connection_file: Option<PathBuf>,
}

impl StartupArgs {
    fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Self> {
        let mut parsed = Self::default();
        let mut arguments = arguments.into_iter();
        while let Some(argument) = arguments.next() {
            match argument.to_str() {
                Some("--subc") => {
                    parsed.subc_connection_file =
                        Some(PathBuf::from(required_value(&mut arguments, "--subc")?))
                }
                Some(argument) => {
                    if let Some(value) = argument.strip_prefix("--subc=") {
                        if value.is_empty() {
                            return Err("missing value for --subc".into());
                        }
                        parsed.subc_connection_file = Some(PathBuf::from(value));
                    } else {
                        return Err(format!("unknown argument {argument}").into());
                    }
                }
                None => return Err("arguments must be valid Unicode".into()),
            }
        }
        Ok(parsed)
    }
}

fn required_value(arguments: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<OsString> {
    arguments
        .next()
        .ok_or_else(|| format!("missing value for {flag}").into())
}

#[cfg(test)]
mod tests {
    use super::{manifest, StartupArgs, MODULE_ID};
    use subc_protocol::manifest::{Concurrency, ManagementOperationKind, ProviderRole};

    #[test]
    fn management_surface_manifest_has_the_adapter_identity_and_health() {
        let manifest = manifest();

        assert_eq!(manifest.module_id, MODULE_ID);
        assert!(matches!(
            &manifest.provides[0],
            ProviderRole::ManagementSurface {
                observability,
                concurrency: Concurrency::ModuleManaged,
                ..
            } if observability.iter().any(|surface| surface.name == "health")
        ));
        let ProviderRole::ManagementSurface { operations, .. } = &manifest.provides[0] else {
            panic!("adapter manifest must expose a management surface");
        };
        assert_eq!(operations[0].description.as_deref(), Some(
            "List the MCP tools exposed by the configured child servers and return their names, descriptions, and input schemas."
        ));
        assert_eq!(operations[1].description.as_deref(), Some(
            "Invoke a named tool on a configured child server and return the child's MCP result."
        ));
        assert_eq!(manifest.provides.len(), 1);
    }

    #[test]
    fn manifest_declares_exactly_the_capabilities_the_adapter_honours() {
        let capabilities = manifest()
            .capabilities
            .expect("adapter manifest declares capabilities");
        // Declaring `scope-federated/v1` would lock paired phones out of the
        // connectors operations; see the note where the manifest is built.
        assert_eq!(
            capabilities.provides,
            vec!["mcp-expect-digest/v1", "operator-app/v1"]
        );
        assert!(capabilities.requires.is_empty());
    }

    #[test]
    fn a_paired_phone_can_offer_the_connectors_operations() {
        let manifest = manifest();
        let ProviderRole::ManagementSurface { operations, .. } = &manifest.provides[0] else {
            panic!("adapter manifest must expose a management surface");
        };
        let watches: Vec<_> = operations
            .iter()
            .map(|operation| operation.name.as_str())
            .filter(|name| manifest.is_watch_operation(name))
            .collect();
        assert_eq!(watches, ["connectors.watch"]);
        for (name, title) in [
            ("connectors.list", "See local MCP servers"),
            ("connectors.watch", "Follow local MCP servers"),
        ] {
            assert_eq!(manifest.operation_titles[name], title);
            let operation = operations.iter().find(|operation| operation.name == name);
            assert_eq!(operation.unwrap().kind, ManagementOperationKind::Query);
        }
    }

    #[test]
    fn only_the_daemon_connection_path_can_be_overridden() {
        let parsed = StartupArgs::parse(["--subc=/tmp/subc.json".into()]).unwrap();

        assert_eq!(
            parsed.subc_connection_file.unwrap().to_string_lossy(),
            "/tmp/subc.json"
        );
        assert!(StartupArgs::parse(["--config=/tmp/registry.jsonc".into()]).is_err());
    }
}

#[cfg(test)]
mod runtime_tests {
    use std::cell::Cell;

    thread_local!(static PROTECTED: Cell<bool> = const { Cell::new(false) });

    #[test]
    fn every_thread_of_the_runtime_is_protected_before_it_works() {
        let runtime = super::runtime(|| {
            PROTECTED.set(true);
            Ok(())
        })
        .unwrap();
        let (task, blocking) = runtime.block_on(async {
            (
                tokio::spawn(async { PROTECTED.get() }).await.unwrap(),
                tokio::task::spawn_blocking(|| PROTECTED.get())
                    .await
                    .unwrap(),
            )
        });
        assert!(task && blocking);
    }
}
