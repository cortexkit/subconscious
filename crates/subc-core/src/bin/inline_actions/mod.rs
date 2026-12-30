//! Terminal lifecycle progress and optional plain summaries of observed outcomes.

use std::future::Future;
use std::pin::Pin;

use ck_ui::glyphs;
use ck_ui::live::actions::{self, ActionSource, Reading};
use ck_ui::live::{LiveProcess, State};
use ck_ui::model::ActionKind;
use ck_ui::time::Timestamp;
use subc_control::{SupervisorDrainNowReply, SupervisorDrainNowRequest};
use subc_core::setup::restart_wait::{shows_restart_now, DrainDisplay, DrainDisplayMode, DrainKey};

use super::*;
use std::io::Write;

pub(super) fn set_wait(wait: &mut Option<bool>, value: bool) -> Result<(), CkError> {
    if wait.is_some_and(|old| old != value) {
        return Err(CkError::Usage(
            "pass either --wait or --no-wait, not both".into(),
        ));
    }
    *wait = Some(value);
    Ok(())
}

pub(super) async fn run(
    client: &mut CkClient,
    kind: ActionKind,
    module: &str,
    drain_timeout_ms: Option<u64>,
    inline: bool,
    force_wait: bool,
) -> Result<(), CkError> {
    let not_following = if inline && !force_wait {
        match spawns(client).await {
            Ok(processes) => module_ancestor(std::process::id(), &processes, subc_os::parent_pid)
                .map(|module| format!("Not following: this shell runs inside {module}, so waiting could hold a drain. Check it with ck module list.")),
            Err(_) => Some("Not following: ck couldn't read the module roster.".into()),
        }
    } else {
        None
    };
    let source = CliAction {
        path: client.path.clone(),
        client: tokio::sync::Mutex::new(client),
        module: module.into(),
        gauges: std::sync::Mutex::new(None),
        inline,
        shows_progress: inline && not_following.is_none(),
        restart: kind == ActionKind::Restart,
        drain_display: std::sync::Mutex::new(DrainDisplay::new(if inline {
            DrainDisplayMode::Terminal
        } else {
            DrainDisplayMode::Lines
        })),
        offers_restart_now: std::sync::Mutex::new(None),
    };
    if let Some(reason) = not_following {
        source.send(kind, module, drain_timeout_ms).await?;
        println!("{reason}");
        return Ok(());
    }
    let mut line = String::new();
    let following = actions::run_action(
        &source,
        kind,
        module,
        drain_timeout_ms,
        true,
        |_phase, text| {
            // The line would land in the middle of the question for the password.
            if inline
                && text != line
                && !ck_terminal_confirm::is_asking()
                && !source.drain_display.lock().unwrap().showing()
            {
                print!(
                    "\r\x1b[2K{}",
                    glyphs::text(&ck_ui::draw::trunc(
                        &text,
                        terminal_size::terminal_size().map_or(100, |(w, _)| w.0 as usize)
                    ))
                );
                let _ = io::stdout().flush();
                line = text;
            }
        },
    );
    tokio::pin!(following);
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let outcome = loop {
        let interrupted = tokio::select! {
            result = &mut following => break result,
            _ = &mut interrupt => true,
            _ = tokio::time::sleep(Duration::from_millis(70)), if inline && source.restart => {
                let key = source.drain_display.lock().unwrap().key();
                match key {
                    Ok(Some(DrainKey::Interrupted)) => true,
                    Ok(Some(DrainKey::RestartNow)) => {
                        source.drain_display.lock().unwrap().end();
                        let ended = source.end_drain().await.unwrap_or(false);
                        source.drain_display.lock().unwrap().requested(module, ended);
                        false
                    }
                    Err(_) => {
                        source.drain_display.lock().unwrap().end();
                        false
                    }
                    Ok(None) => false,
                }
            }
        };
        if interrupted {
            source.drain_display.lock().unwrap().end();
            if inline {
                print!("\r\x1b[2K");
            }
            println!(
                "Stopped watching; the action was not cancelled. Check it with ck module list."
            );
            return Ok(());
        }
    };
    source.drain_display.lock().unwrap().end();
    if inline {
        print!("\r\x1b[2K");
    }
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            if inline {
                println!("{} {module}: {error}", glyphs::text("✗"));
            }
            return Err(error);
        }
    };
    println!(
        "{}",
        if inline {
            glyphs::text(&outcome.inline).into_owned()
        } else {
            outcome.plain
        }
    );
    if outcome.ok {
        Ok(())
    } else {
        Err(CkError::RenderedExit { exit_code: 1 })
    }
}

fn module_ancestor(
    mut pid: u32,
    processes: &std::collections::HashMap<String, LiveProcess>,
    mut parent: impl FnMut(u32) -> Option<u32>,
) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    seen.insert(pid);
    for _ in 0..64 {
        if pid <= 1 {
            return None;
        }
        pid = parent(pid)?;
        if pid <= 1 || !seen.insert(pid) {
            return None;
        }
        // A tool shell may belong to a different module than the action target.
        if let Some((module, _)) = processes.iter().find(|(_, process)| process.pid == pid) {
            return Some(module.clone());
        }
    }
    None
}

struct CliAction<'a> {
    path: PathBuf,
    client: tokio::sync::Mutex<&'a mut CkClient>,
    module: String,
    gauges: std::sync::Mutex<Option<Vec<String>>>,
    inline: bool,
    /// A line with the progress may be on the screen.
    shows_progress: bool,
    restart: bool,
    drain_display: std::sync::Mutex<DrainDisplay>,
    offers_restart_now: std::sync::Mutex<Option<bool>>,
}

impl CliAction<'_> {
    async fn end_drain(&self) -> Result<bool, CkError> {
        let mut client = CkClient::connect(discover_connection_file(Some(&self.path))?).await?;
        let result = client
            .rpc_value_with_timeout(
                SupervisorDrainNowRequest::new(&self.module),
                CONTROL_RESPONSE_TIMEOUT,
            )
            .await?;
        let result: SupervisorDrainNowReply = serde_json::from_value(result)?;
        Ok(result.module_id == self.module && result.ended)
    }

    async fn observe_drain(
        &self,
        client: &mut CkClient,
        row: Option<&subc_control::SupervisorEntry>,
    ) {
        let Some(drain) = row.and_then(|row| row.drain.as_ref()) else {
            let mut display = self.drain_display.lock().unwrap();
            if let Some(row) =
                row.filter(|row| row.state == "draining" && row.accepting_drain == Some(true))
            {
                if let Some(line) = display.observe_legacy(&self.module, row.drain_timeout_ms) {
                    println!("{line}");
                }
            } else {
                display.end();
            }
            return;
        };
        let can_offer_key =
            self.drain_display.lock().unwrap().can_offer_key() && !ck_terminal_confirm::is_asking();
        let mut offered = *self.offers_restart_now.lock().unwrap();
        if offered.is_none() && can_offer_key {
            offered = Some(
                client
                    .rpc_value(ClientControlRequest::ServerDescribe {})
                    .await
                    .is_ok_and(|description| shows_restart_now(&description)),
            );
            *self.offers_restart_now.lock().unwrap() = offered;
        }
        let line = self.drain_display.lock().unwrap().observe(
            std::time::Instant::now(),
            &self.module,
            drain,
            can_offer_key && offered == Some(true),
        );
        if let Some(line) = line {
            println!("{line}");
        }
    }
}

impl ActionSource for CliAction<'_> {
    type Error = CkError;

    fn read(&self) -> Pin<Box<dyn Future<Output = Result<Reading, CkError>> + Send + '_>> {
        Box::pin(async move {
            let mut client = self.client.lock().await;
            let gauges = self.gauges.lock().unwrap().clone();
            let gauges = if let Some(gauges) = gauges {
                gauges
            } else {
                let gauges = actions::busy_gauges(&client.catalog_list().await?, &self.module);
                *self.gauges.lock().unwrap() = Some(gauges.clone());
                gauges
            };
            let mut state = State::empty("This computer");
            // Cached health has no pid. Bracket it with the process census and
            // reject a check older than the process whose gauges it would name.
            let before = spawns(&mut client).await?;
            let roster = client
                .rpc_value(ClientControlRequest::SupervisorList {})
                .await?;
            if let ClientControlResponse::SupervisorList { modules, .. } =
                serde_json::from_value(roster)?
            {
                if self.restart {
                    self.observe_drain(
                        &mut client,
                        modules.iter().find(|row| row.module_id == self.module),
                    )
                    .await;
                }
                state.record_roster(modules, Timestamp::system_now());
            }
            let health = client
                .rpc_value(ClientControlRequest::SupervisorHealth {})
                .await?;
            if let ClientControlResponse::SupervisorHealth { modules, .. } =
                serde_json::from_value(health)?
            {
                state.health.set(modules, Timestamp::system_now());
            }
            let after = spawns(&mut client).await?;
            let stable = before.get(&self.module) == after.get(&self.module)
                && before.get(&self.module).is_some_and(|p| {
                    state
                        .health_of(&self.module)
                        .and_then(|h| h.last_probe_ms)
                        .is_some_and(|ms| ms as i64 >= p.spawned_at.unix_millis())
                });
            state.processes = after;
            let busy = if stable {
                actions::busy_count(&gauges, state.metrics_of(&self.module))
            } else {
                None
            };
            let budget_ms = state
                .roster
                .value
                .iter()
                .flatten()
                .find(|e| e.module_id == self.module)
                .and_then(|e| e.drain_timeout_ms)
                .unwrap_or(30_000);
            Ok(Reading {
                state,
                busy,
                busy_declared: !gauges.is_empty(),
                budget_ms,
            })
        })
    }

    fn send(
        &self,
        kind: ActionKind,
        module: &str,
        drain_timeout_ms: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, CkError>> + Send + '_>> {
        let module = module.to_string();
        Box::pin(async move {
            let resolved = discover_connection_file(Some(&self.path))?;
            let mut client = CkClient::connect(resolved).await?;
            let request = match kind {
                ActionKind::Restart => ClientControlRequest::SupervisorRestart {
                    module_id: module.clone(),
                    drain_timeout_ms,
                },
                ActionKind::Stop | ActionKind::Start => {
                    ClientControlRequest::SupervisorSetEnabled {
                        module_id: module.clone(),
                        enabled: kind == ActionKind::Start,
                    }
                }
            };
            let timeout = if kind == ActionKind::Restart {
                CONTROL_RESPONSE_TIMEOUT
            } else {
                module_drain_response_timeout(&mut client, &module).await?
            };
            if self.shows_progress && ck_terminal_confirm::asks_here_first() {
                // The question then begins on a line of its own.
                print!("\r\x1b[2K");
                let _ = io::stdout().flush();
            }
            let ack = client
                .mutating_rpc_value(
                    request,
                    timeout,
                    format!("ck module {} {module}", kind.verb()),
                    format!("ck module status {module}"),
                )
                .await;
            let ack = if kind == ActionKind::Restart {
                ck_module_restart::explained(&mut client, &module, ack).await?
            } else {
                ack?
            };
            let applied = ack
                .get("applied")
                .and_then(Value::as_bool)
                .ok_or_else(|| CkError::Message(format!("unexpected action ack: {ack}")))?;
            if !self.inline {
                print_ack_with_state(&mut client, &module, ack, kind.verb(), false.into()).await?;
                if kind == ActionKind::Restart {
                    println!("restart initiated; verify: ck module status {module}");
                }
            }
            Ok(applied)
        })
    }
}

async fn spawns(
    client: &mut CkClient,
) -> Result<std::collections::HashMap<String, LiveProcess>, CkError> {
    let reply = client
        .rpc_value(ClientControlRequest::SupervisorSpawnSnapshot {})
        .await?;
    match serde_json::from_value(reply)? {
        ClientControlResponse::SupervisorSpawnSnapshot { snapshot } => Ok(snapshot
            .live
            .into_iter()
            .map(|p| {
                (
                    p.module_id,
                    LiveProcess {
                        pid: p.pid,
                        generation: p.spawn_generation,
                        spawned_at: Timestamp::from_unix_millis(p.spawned_at_ms as i64),
                    },
                )
            })
            .collect()),
        other => Err(CkError::Message(format!(
            "unexpected spawn snapshot: {other:?}"
        ))),
    }
}

#[cfg(test)]
mod ancestry_tests {
    use super::*;

    fn process_at(pid: u32) -> std::collections::HashMap<String, LiveProcess> {
        std::collections::HashMap::from([(
            "tool".into(),
            LiveProcess {
                pid,
                generation: 1,
                spawned_at: Timestamp::from_unix_millis(1000),
            },
        )])
    }

    #[test]
    fn a_root_or_current_pid_is_not_a_module_ancestor() {
        for pid in [0, 1, 10] {
            assert_eq!(module_ancestor(10, &process_at(pid), |_| Some(pid)), None);
        }
    }

    #[test]
    fn the_64th_ancestor_matches_but_the_65th_does_not() {
        assert_eq!(
            module_ancestor(10, &process_at(74), |pid| Some(pid + 1)),
            Some("tool".into())
        );
        assert_eq!(
            module_ancestor(10, &process_at(75), |pid| Some(pid + 1)),
            None
        );
    }

    #[test]
    fn a_cycle_is_not_inside_a_module() {
        let mut steps = 0;
        assert_eq!(
            module_ancestor(10, &Default::default(), |pid| {
                steps += 1;
                Some(if pid == 10 { 20 } else { 10 })
            }),
            None
        );
        assert_eq!(steps, 2);
    }

    #[test]
    fn ancestry_stops_at_roots_missing_parents_and_64_steps() {
        for root in [0, 1] {
            let mut steps = 0;
            assert_eq!(
                module_ancestor(10, &Default::default(), |_| {
                    steps += 1;
                    Some(root)
                }),
                None
            );
            assert_eq!(steps, 1);
            assert_eq!(
                module_ancestor(root, &Default::default(), |_| panic!("root has no parent")),
                None
            );
        }
        assert_eq!(module_ancestor(10, &Default::default(), |_| None), None);
        let mut steps = 0;
        assert_eq!(
            module_ancestor(10, &Default::default(), |pid| {
                steps += 1;
                Some(pid + 1)
            }),
            None
        );
        assert_eq!(steps, 64);
    }
}
