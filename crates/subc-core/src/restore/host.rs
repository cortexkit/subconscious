use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use cortexkit_restore::{
    answer::AnswerResult,
    manifest::{How, RestoreMember},
    plan::PlanSettings,
    run::HereReply,
};
use serde_json::{json, Value};
use subc_client_rs::{CallError, CallOptions, ConsumerError, ConsumerOptions, SubcConsumer};
use subc_control::SupervisorHealthStatus;
use subc_daemon::daemon_config::{self, StorageConfig};
use subc_protocol::{manifest::ProviderRole, BindIdentity, RouteTarget};
use subc_transport::connection_file;

use crate::{
    machine::Held,
    setup::{self, Component},
};

use super::{
    backup::{self, Inventory, Route},
    control::error_body,
    plan::{Disk, Host, Installed, Release},
    program, Refusal,
};

pub(super) struct Local {
    pub client: SubcConsumer,
    pub root: PathBuf,
    /// The connection file of the service that `client` talks to.
    pub connection: PathBuf,
}

impl Local {
    pub async fn connect(connection: Option<&Path>) -> Result<Self, Refusal> {
        use tokio::time::{sleep, timeout_at, Instant};

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut last_error = None;
        let (client, connection) = loop {
            let connect = async {
                let path = match connection {
                    Some(path) => path.to_owned(),
                    None => {
                        connection_file::discover(None)
                            .map_err(|source| ConsumerError::Discovery { source })?
                            .path
                    }
                };
                let client = SubcConsumer::connect_local(&path, ConsumerOptions::default()).await?;
                Ok::<_, ConsumerError>((client, path))
            };
            match timeout_at(deadline, connect).await {
                Ok(Ok(connected)) => break connected,
                Ok(Err(error)) => last_error = Some(error.to_string()),
                Err(_) => (),
            }
            if Instant::now() >= deadline {
                let error = last_error.unwrap_or_else(|| "connection deadline elapsed".into());
                tracing::warn!(%error, "could not connect to CortexKit for a restore");
                let mut refusal = Refusal::new("service_unavailable", "CortexKit could not reach its service on this computer. Open CortexKit and try again.");
                refusal.values.insert(
                    "connection_error".into(),
                    json!(subc_control::restore::CauseValue::thing(&error)),
                );
                return Err(refusal);
            }
            sleep(Duration::from_millis(100)).await;
        };
        let root = setup::data_directory().map_err(|_| destination_unreadable())?;
        #[cfg(unix)]
        let root = root.canonicalize().map_err(|_| destination_unreadable())?;
        Ok(Self {
            client,
            root,
            connection,
        })
    }

    /// Nothing can come back while no module may run. An older service doesn't
    /// know the question, and holds nothing.
    pub async fn refuse_if_held(&self) -> Result<(), Refusal> {
        let held = self
            .client
            .machine_status()
            .await
            .ok()
            .and_then(|status| Held::from_state(&status.state));
        match held {
            Some(held) => Err(Refusal::new(held.code(), held.line())
                .with_causes_from(Some(&json!({"causes": [held.cause()]})))),
            None => Ok(()),
        }
    }

    pub async fn installed(&self) -> Result<(String, BTreeMap<String, Installed>), Refusal> {
        let releases = setup::kept_app::current_list(&self.root).map_err(|_| {
            Refusal::new(
                "update_first",
                "CortexKit could not verify its list of releases. Update CortexKit first.",
            )
        })?;
        self.installation(Some(&releases)).await
    }

    pub async fn runtime_installation(
        &self,
        check_release: bool,
    ) -> Result<(String, BTreeMap<String, Installed>), Refusal> {
        // Keep the installed roster even when the list cannot verify a new run.
        let releases = check_release
            .then(|| setup::kept_app::current_list(&self.root).ok())
            .flatten();
        self.installation(releases.as_ref()).await
    }

    async fn installation(
        &self,
        index: Option<&cortexkit_release_index::ReleaseIndex>,
    ) -> Result<(String, BTreeMap<String, Installed>), Refusal> {
        let description = self
            .client
            .server_describe()
            .await
            .map_err(destination_call_refusal)?;
        let machine_id = description.machine_id.ok_or_else(destination_unreadable)?;
        let config_path = description.config_path.ok_or_else(destination_unreadable)?;
        let config = daemon_config::load(&config_path)
            .ok()
            .flatten()
            .ok_or_else(destination_unreadable)?;
        let roster = self
            .client
            .supervisor_list()
            .await
            .map_err(destination_call_refusal)?;
        let live: BTreeMap<_, _> = roster
            .modules
            .into_iter()
            .map(|module| (module.module_id, module.live))
            .collect();
        let target = cortexkit_release_index::current_target();
        let rows = config
            .modules
            .into_iter()
            .map(|module| {
                let id = module.module_id;
                let data = config
                    .storage
                    .as_ref()
                    .map(|StorageConfig::Sqlite { data_home }| {
                        data_home.join("cortexkit").join(&id)
                    });
                let data = data.as_deref().map(resolve_data_root).transpose()?;
                let component = Component::ALL
                    .into_iter()
                    .find(|component| component.module_id() == Some(id.as_str()));
                let product = match component {
                    Some(component) => component.label(),
                    None => id.as_str(),
                };
                let listed = index.and_then(|index| index.components.get(product));
                let release = listed.map(|listed| {
                    let expected_program = component.and_then(setup::module_program);
                    let name = module
                        .program
                        .file_name()
                        .and_then(|name| name.to_str())
                        .map(|name| {
                            if cfg!(windows) {
                                name.strip_suffix(".exe").unwrap_or(name)
                            } else {
                                name
                            }
                        });
                    let executable_sha256 = name
                        .filter(|name| {
                            module.script.is_none()
                                && expected_program.is_none_or(|expected| *name == expected)
                        })
                        .and_then(|name| {
                            listed
                                .assets
                                .get(target?)?
                                .get(name)?
                                .executable_sha256
                                .clone()
                        });
                    let declaration = listed
                        .restore
                        .as_ref()
                        .map(|raw| {
                            let value = serde_json::from_str(raw.get()).map_err(|_| ())?;
                            RestoreMember::from_value(&value, &id).map_err(|_| ())
                        })
                        .transpose();
                    let formats = [listed.stores.as_ref(), listed.formats.as_ref()]
                        .into_iter()
                        .flatten()
                        .filter_map(|raw| {
                            serde_json::from_str::<BTreeMap<String, u64>>(raw.get()).ok()
                        })
                        .flatten()
                        .collect();
                    Release {
                        version: listed.version.clone().unwrap_or_default(),
                        executable_sha256,
                        declaration,
                        formats,
                    }
                });
                let installed = Installed {
                    program: module.program,
                    data,
                    live: live.get(&id).copied().unwrap_or(false),
                    release,
                };
                Ok((id, installed))
            })
            .collect::<Result<_, Refusal>>()?;
        Ok((machine_id, rows))
    }

    pub async fn running(&self, module: &str) -> Result<bool, Refusal> {
        let roster = self
            .client
            .supervisor_list()
            .await
            .map_err(destination_call_refusal)?;
        let entry = roster
            .modules
            .iter()
            .find(|row| row.module_id == module)
            .ok_or_else(destination_unreadable)?;
        if entry.health == SupervisorHealthStatus::Failing || entry.state == "failed" {
            return Err(Refusal::new(
                "module_start_failed",
                "A part of CortexKit couldn't start with the backup's data.",
            )
            .in_module(module));
        }
        Ok(entry.live)
    }
}

/// A storage base may be reached through a link. The module's own directory is
/// not followed, and it need not exist before a restore.
pub(super) fn resolve_data_root(path: &Path) -> Result<PathBuf, Refusal> {
    #[cfg(unix)]
    {
        let (parent, name) = path
            .parent()
            .zip(path.file_name())
            .ok_or_else(destination_unreadable)?;
        let parent = parent
            .canonicalize()
            .map_err(|_| destination_unreadable())?;
        Ok(parent.join(name))
    }
    #[cfg(windows)]
    {
        Ok(path.to_owned())
    }
}

/// What a part would lose here that is newer than a backup of this same computer.
const HERE_SINCE: &str = "restore.here_since";

impl Local {
    /// The query that the running part answers about its data here, by its manifest: for a
    /// backup of this same computer `restore.here_since`, if it offers that, else
    /// `restore.here`. `Some(None)` if it offers neither. Parts have many ways to refuse a method they don't know, so the refusal of one
    /// that never offered it couldn't be told from a failed answer. None while the
    /// part is starting and nobody can say yet.
    async fn query_here(
        &self,
        module: &str,
        since_ms: Option<u64>,
    ) -> Result<Option<Option<Value>>, Refusal> {
        let catalog = self
            .client
            .catalog_snapshot(Some(module))
            .await
            .map_err(|_| here_unreadable(module))?;
        let row = catalog
            .modules
            .into_iter()
            .find(|row| row.module_id == module);
        Ok(row.map(|row| {
            let offers = |method: &str| {
                row.roles.iter().any(|role| {
                    matches!(role, ProviderRole::ManagementSurface { operations, .. }
                        if operations.iter().any(|operation| operation.name == method))
                })
            };
            if let Some(since_ms) = since_ms.filter(|_| offers(HERE_SINCE)) {
                Some(json!({"method": HERE_SINCE, "params": {"since_ms": since_ms}}))
            } else {
                offers(HereReply::METHOD)
                    .then(|| json!({"method": HereReply::METHOD, "params": {}}))
            }
        }))
    }
}

fn destination_unreadable() -> Refusal {
    Refusal::new(
        "destination_unreadable",
        "CortexKit could not check this computer's data folders. Nothing has changed.",
    )
}

fn destination_call_refusal(error: CallError) -> Refusal {
    destination_unreadable()
        .with_causes_from(error_body(&error).and_then(|body| body.detail.as_ref()))
}

impl Route for Local {
    async fn call(&self, module: &str, body: Value) -> Result<Value, Refusal> {
        let result = self
            .client
            .call(
                RouteTarget::ManagementSurface {
                    module_id: module.into(),
                },
                BindIdentity::new("ck", "restore"),
                serde_json::to_vec(&body).map_err(|_| backup::bad_reply())?,
                CallOptions {
                    timeout: Duration::from_secs(30),
                    ..CallOptions::default()
                },
            )
            .await;
        match result {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| match module {
                "engram" => backup::bad_reply(),
                _ => here_unreadable(module),
            }),
            Err(error) => Err(route_refusal(module, error)),
        }
    }
}

fn route_refusal(module: &str, error: CallError) -> Refusal {
    let body = error_body(&error);
    let detail = body.and_then(|body| body.detail.as_ref());
    let code = body
        .map(|body| body.code.as_str())
        .or_else(|| error.code())
        .unwrap_or_default();
    let code = if matches!(&error, CallError::Module(body) if body.message.eq_ignore_ascii_case("unknown operation"))
    {
        "unknown_operation"
    } else {
        code
    };
    let refusal = match module {
        "engram" => backup::backup_refusal(code),
        _ if matches!(&error, CallError::Module(_)) && code != "unknown_operation" => {
            super::plan::here_refusal(module, Some(code)).with_part_sentence(
                detail
                    .and_then(|detail| detail["sentence"].as_str())
                    .or_else(|| body.map(|body| body.message.as_str())),
            )
        }
        _ => here_unreadable(module),
    };
    refusal.with_causes_from(detail)
}

#[cfg(test)]
#[test]
fn restore_keeps_a_routed_service_refusal_with_its_values() {
    let rows = json!([{"module":"subc","code":"part_stopped","group":"other","values":{"module":{"id":"example"}}}]);
    let error = CallError::RouteDead(Box::new(
        subc_protocol::ErrorBody::new("target_unavailable", "unavailable")
            .with_detail(json!({"causes":rows})),
    ));
    assert_eq!(
        serde_json::to_value(route_refusal("engram", error).into_causes()).unwrap(),
        rows
    );
}

fn here_unreadable(module: &str) -> Refusal {
    super::plan::here_refusal(module, None)
}

fn here_error(module: &str, error: &Value) -> Refusal {
    let detail = error.get("detail");
    super::plan::here_refusal(module, error["code"].as_str())
        .with_causes_from(Some(error))
        .with_causes_from(detail)
        .with_part_sentence(
            error["sentence"]
                .as_str()
                .or_else(|| detail.and_then(|detail| detail["sentence"].as_str()))
                .or_else(|| error["message"].as_str()),
        )
}

impl Host for Local {
    fn is_listed(&self, installed: &Installed, release: &Release) -> bool {
        installed.program.is_absolute()
            && !release.version.is_empty()
            && release.executable_sha256.as_ref().is_some_and(|expected| {
                setup::upgrade_assets::sha256_file(&installed.program)
                    .is_ok_and(|actual| &actual == expected)
            })
    }

    async fn here(
        &self,
        module: &str,
        installed: &Installed,
        how: How,
        since_ms: Option<u64>,
    ) -> Result<HereReply, Refusal> {
        let query = if installed.live {
            self.query_here(module, since_ms).await?
        } else {
            Some(None)
        };
        if let Some(Some(query)) = query {
            let reply = self.call(module, query).await?;
            return match reply.get("error") {
                Some(error) => Err(here_error(module, error)),
                None => {
                    let inner = reply.get("result").unwrap_or(&reply);
                    let sentence = inner["refused"]["sentence"].as_str().map(str::to_owned);
                    let mut reply =
                        HereReply::from_value(reply).map_err(|_| here_unreadable(module))?;
                    if let Some(sentence) = sentence {
                        reply.extra.insert("sentence".into(), sentence.into());
                    }
                    Ok(reply)
                }
            };
        }
        if how == How::Copy {
            // `ck` moves this part's files itself; its program has no restore command.
            return match query {
                Some(_) => Ok(HereReply::default()),
                None => Err(here_unreadable(module)),
            };
        }
        let settings =
            program::settings_for(how, &self.connection).ok_or_else(|| here_unreadable(module))?;
        let answer = program::invoke(
            installed.program.clone(),
            vec!["--here".into(), "--json".into()],
            settings,
        )
        .await
        .map_err(|_| here_unreadable(module))?;
        Ok(if answer.result == AnswerResult::Refused {
            let values = answer
                .extra
                .get("values")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok())
                .unwrap_or_default();
            let mut reply = HereReply::refused(answer.code, values);
            reply
                .extra
                .insert("sentence".into(), answer.sentence.into());
            if let Some(causes) = answer.extra.get("causes") {
                reply.extra.insert("causes".into(), causes.clone());
            }
            reply
        } else {
            HereReply::rows(answer.here_now)
        })
    }

    fn data_disk(&self, installed: &Installed) -> Result<Disk, Refusal> {
        disk_at(
            installed
                .data
                .as_deref()
                .ok_or_else(destination_unreadable)?,
        )
    }

    fn download_disk(&self) -> Result<Disk, Refusal> {
        disk_at(&self.root)
    }

    fn settings(&self, _: &Inventory, _: &BTreeMap<&str, &RestoreMember>) -> Option<PlanSettings> {
        // The backup's settings aren't readable before confirmation yet.
        None
    }
}

pub(super) fn old_bytes(path: &Path) -> io::Result<u64> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if setup::install_journal::is_reparse_point(&metadata) {
        return Err(io::Error::other("not a plain file or directory"));
    }
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    if !metadata.is_dir() {
        return Err(io::Error::other("not a plain file or directory"));
    }
    fs::read_dir(path)?.try_fold(0u64, |sum, child| {
        sum.checked_add(old_bytes(&child?.path())?)
            .ok_or_else(|| io::Error::other("directory size overflow"))
    })
}

pub(super) fn volume_id(path: &Path) -> io::Result<u64> {
    let dir = subc_os::open_directory_nofollow_all(path).map_err(io::Error::other)?;
    let identity = subc_os::retained_file_identity(&dir)?;
    #[cfg(unix)]
    return Ok(identity.device);
    #[cfg(windows)]
    return Ok(identity.volume_serial_number);
}

pub(super) fn disk_at(path: &Path) -> Result<Disk, Refusal> {
    let mut existing = path;
    loop {
        match fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or_else(destination_unreadable)?;
            }
            Err(_) => return Err(destination_unreadable()),
        }
    }
    let id = volume_id(existing).map_err(|_| destination_unreadable())?;
    let free_bytes = subc_os::host::disk_space(existing)
        .ok_or_else(destination_unreadable)?
        .free_bytes;
    let root = existing
        .ancestors()
        .skip(1)
        .take_while(|path| volume_id(path).is_ok_and(|other| other == id))
        .last()
        .unwrap_or(existing);
    Ok(Disk {
        id,
        label: root.display().to_string(),
        free_bytes,
    })
}
