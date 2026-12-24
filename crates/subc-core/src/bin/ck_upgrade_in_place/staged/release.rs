//! The connection over which `ck upgrade` and its undo replace the running
//! service by a published release. It runs the same steps as
//! `ck daemon upgrade --in-place --staged-sha256`, inside this process. That
//! command serves a script instead, which it talks to over stdin and stdout.

use std::path::PathBuf;

use subc_core::setup::in_place::InPlaceService;

/// `None` where a service can't be replaced while it runs.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(in super::super::super) fn service(_: Option<PathBuf>) -> Option<Box<dyn InPlaceService>> {
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(in super::super::super) fn service(path: Option<PathBuf>) -> Option<Box<dyn InPlaceService>> {
    unix::Service::new(path?).map(|service| Box::new(service) as Box<dyn InPlaceService>)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use std::{future::Future, path::PathBuf, time::Duration};

    use subc_control::{
        upgrade_in_place::{UPGRADE_FAILED, UPGRADE_NOT_PREPARED},
        DaemonPrepareUpgradeRequest,
    };
    use subc_core::setup::in_place::{HandOver, InPlaceService, Refused, RunningService};
    use tokio::time;

    use super::super::{
        driver,
        prepare::{self, Failure, Prepared},
        reconcile::{Completion, Sent},
        results::{CONNECTION_FILE_CHANGED, CONNECTION_LOST},
        serving::{Installation, Serving},
        Options,
    };

    /// A service that has just started answers before it has hashed its own
    /// program.
    const IDENTITY_TRIES: u32 = 25;
    const IDENTITY_INTERVAL: Duration = Duration::from_millis(200);

    pub(super) struct Service {
        path: PathBuf,
        /// The connection belongs to it. `None` only while this is dropped.
        runtime: Option<tokio::runtime::Runtime>,
        prepared: Option<Prepared>,
        /// The service that approved, to tell it from its successor.
        installation: Option<Installation>,
        sent: Option<Sent>,
    }

    impl Drop for Service {
        fn drop(&mut self) {
            self.prepared = None;
            if let Some(runtime) = self.runtime.take() {
                runtime.shutdown_background();
            }
        }
    }

    /// The setup engine is synchronous and may itself run on a Tokio thread,
    /// where a second runtime can't block.
    fn block<T: Send>(
        runtime: &tokio::runtime::Runtime,
        future: impl Future<Output = T> + Send,
    ) -> T {
        std::thread::scope(|scope| {
            scope
                .spawn(|| runtime.block_on(future))
                .join()
                .expect("in-place upgrade thread")
        })
    }

    fn refused(code: &str, reason: Option<String>) -> Refused {
        Refused {
            code: code.into(),
            reason,
        }
    }

    impl Service {
        pub(super) fn new(path: PathBuf) -> Option<Self> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            Some(Self {
                path,
                runtime: Some(runtime),
                prepared: None,
                installation: None,
                sent: None,
            })
        }

        /// What serves now, for a hand-over whose own evidence is missing.
        async fn serving(installation: Option<&Installation>) -> Serving {
            match installation {
                Some(installation) => installation.serving().await,
                None => Serving::Unknown,
            }
        }

        async fn outcome(completion: Completion, installation: Option<&Installation>) -> HandOver {
            match completion {
                Completion::Upgraded => HandOver::Replaced,
                Completion::HealthFailed(_) => HandOver::ModuleHeld,
                Completion::Rejected { code, detail } => HandOver::StillOld(refused(&code, detail)),
                Completion::HandoverFailed(stage) => {
                    if Self::serving(installation).await == Serving::Candidate {
                        HandOver::StartedAnew
                    } else {
                        HandOver::StillOld(refused(UPGRADE_FAILED, Some(stage)))
                    }
                }
                Completion::Unknown(_) => Self::outcome_by_program(installation).await,
            }
        }

        /// The program that answers proves the outcome too, except while the
        /// old one does: it serves until the moment of the hand-over.
        async fn outcome_by_program(installation: Option<&Installation>) -> HandOver {
            match Self::serving(installation).await {
                Serving::Candidate => HandOver::StartedAnew,
                Serving::Other => HandOver::StillOld(refused("another_service_answers", None)),
                Serving::Original | Serving::Unknown => HandOver::Unknown,
            }
        }

        /// The commit wasn't sent, for example because the approval expired.
        async fn not_sent(reason: &'static str, installation: Option<&Installation>) -> HandOver {
            let not_prepared = || HandOver::StillOld(refused(UPGRADE_NOT_PREPARED, None));
            if !matches!(reason, CONNECTION_LOST | CONNECTION_FILE_CHANGED) {
                return not_prepared();
            }
            match Self::serving(installation).await {
                Serving::Original => not_prepared(),
                Serving::Candidate => HandOver::StartedAnew,
                Serving::Other => HandOver::StillOld(refused("another_service_answers", None)),
                Serving::Unknown => HandOver::Unknown,
            }
        }
    }

    impl InPlaceService for Service {
        fn running(&mut self) -> Option<RunningService> {
            let path = self.path.clone();
            let ask = async move {
                for _ in 0..IDENTITY_TRIES {
                    let (description, identity) = prepare::describe(path.clone()).await.ok()?;
                    let takes_releases = prepare::takes_releases(&description);
                    if let Some(identity) = identity {
                        return Some(RunningService {
                            executable: identity.executable,
                            core_version: identity.core_version,
                            executable_sha256: identity.executable_sha256,
                            takes_releases,
                            replaced_sha256: description["counters"]["replaced_executable_sha256"]
                                .as_str()
                                .map(str::to_owned),
                        });
                    }
                    if !takes_releases {
                        return None;
                    }
                    time::sleep(IDENTITY_INTERVAL).await;
                }
                None
            };
            block(self.runtime.as_ref()?, ask)
        }

        fn prepare(&mut self, executable_sha256: &str) -> Result<(), Refused> {
            self.prepared = None;
            self.sent = None;
            let request = DaemonPrepareUpgradeRequest::new(executable_sha256)
                .map_err(|_| refused("invalid_staged_upgrade_digest", None))?
                .as_release();
            let options = Options {
                path: self.path.clone(),
                request,
            };
            let runtime = self.runtime.as_ref().expect("live runtime");
            let installation = &mut self.installation;
            let prepared = block(
                runtime,
                prepare::prepare(options, installation, std::future::pending()),
            );
            match prepared {
                Ok(prepared) => {
                    self.prepared = Some(prepared);
                    Ok(())
                }
                Err(Failure::Refused { code, detail }) => Err(refused(&code, detail)),
                Err(Failure::Unknown(reason)) => Err(refused(reason, None)),
            }
        }

        fn commit(&mut self) -> HandOver {
            let Some(mut prepared) = self.prepared.take() else {
                return HandOver::StillOld(refused(UPGRADE_NOT_PREPARED, None));
            };
            let runtime = self.runtime.as_ref().expect("live runtime");
            let installation = self.installation.as_ref();
            let (outcome, sent) = block(runtime, async move {
                match driver::commit(&mut prepared).await {
                    Err(reason) => (Self::not_sent(reason, installation).await, None),
                    Ok((corr, called_at_ms)) => {
                        match Sent::after_dispatch(prepared, corr, called_at_ms).await {
                            Err(completion) => {
                                (Self::outcome(completion, installation).await, None)
                            }
                            Ok(sent) => {
                                let completion = sent.poll().await;
                                (Self::outcome(completion, installation).await, Some(sent))
                            }
                        }
                    }
                }
            });
            self.sent = sent;
            outcome
        }

        fn look_again(&mut self) -> HandOver {
            let runtime = self.runtime.as_ref().expect("live runtime");
            let installation = self.installation.as_ref();
            let sent = self.sent.as_ref();
            block(runtime, async move {
                match sent {
                    Some(sent) => Self::outcome(sent.poll().await, installation).await,
                    None => {
                        time::sleep(IDENTITY_INTERVAL).await;
                        Self::outcome_by_program(installation).await
                    }
                }
            })
        }
    }
}
