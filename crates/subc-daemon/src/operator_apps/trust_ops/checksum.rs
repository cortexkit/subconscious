use std::path::Path;

use subc_control::{AppUntrustSelectorRequest, ChecksumAppBuild};

use super::*;
use crate::operator_apps::checksum_builds::{self, RemoveError};

impl ControlHandler {
    pub(in crate::control) async fn handle_app_trust_ops(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        op: &str,
    ) -> Result<Vec<Frame>, RouterError> {
        if !self.app_trust_owner(ctx.connection_id) {
            return Ok(vec![control_error_frame(
                &frame,
                "caller_not_authorized",
                DENIED,
            )?]);
        }
        let store = self.operator_app_policy.checksum_builds.clone();
        let response = match op {
            ops::APP_TRUST => match decode::<AppTrustRequest>(&frame, op) {
                Ok(request) => return self.handle_checksum_trust(ctx, frame, request).await,
                Err(error) => refusal(&frame, error),
            },
            ops::APP_TRUSTED => match decode::<AppTrustedRequest>(&frame, op) {
                Ok(request) => {
                    let handler = self.clone();
                    // A launch check reads and hashes executables; bound how
                    // many run at once. Waiting holds no daemon lock.
                    let permit = if request.launch_check {
                        store.launch_checks.clone().acquire_owned().await.ok()
                    } else {
                        None
                    };
                    reply(
                        &frame,
                        ops::APP_TRUSTED,
                        keychain_work(move || {
                            let entries = store.candidates().map_err(Refusal::store)?;
                            let mut response = AppTrustedReply::checksums(
                                entries
                                    .into_iter()
                                    .map(|candidate| candidate.record)
                                    .collect(),
                            );
                            if request.launch_check {
                                response.launch_check = Some(handler.app_launch_check());
                            }
                            drop(permit);
                            Ok(response)
                        })
                        .await,
                    )
                }
                Err(error) => refusal(&frame, error),
            },
            ops::APP_UNTRUST => match decode::<AppUntrustSelectorRequest>(&frame, op) {
                Ok(request) => reply(
                    &frame,
                    ops::APP_UNTRUST,
                    self.untrust_checksum_build(request.selector).await,
                ),
                Err(error) => refusal(&frame, error),
            },
            _ => unreachable!("the caller only dispatches trusted-build operations"),
        }?;
        Ok(vec![response])
    }

    /// Withdraw a test-build approval and end what it granted. The launch
    /// lock orders this against `app.open`: a launch that already selected
    /// the build finishes and is then closed here, and a later launch no
    /// longer sees the build. The approval is withdrawn in memory before the
    /// list is saved, so a failed save is reported but the revocation stands
    /// until the daemon restarts.
    async fn untrust_checksum_build(&self, selector: String) -> Result<AppUntrustReply, Refusal> {
        let _launch = self.app_open_launch_lock.lock().await;
        let store = self.operator_app_policy.checksum_builds.clone();
        let removed = keychain_work(move || Ok(store.remove(&selector))).await?;
        if matches!(removed, Ok(true) | Err(RemoveError::NotSaved)) {
            self.close_untrusted_launch_connections();
        }
        removed.map(AppUntrustReply::new).map_err(|error| match error {
            RemoveError::Store(message) => Refusal::store(message),
            RemoveError::NotSaved => Refusal::store(
                "The build is untrusted for now, but the trusted-build list could not be saved, so the build is trusted again after the service restarts unless a later change to the list is saved.",
            ),
            RemoveError::Ambiguous => Refusal::new(
                "app_untrust_ambiguous",
                "The digest prefix matches several builds; use more hex characters.",
            ),
            RemoveError::Invalid => Refusal::new(
                "invalid_control_body",
                "Use an absolute executable path or a SHA-256 digest prefix.",
            ),
        })
    }

    async fn handle_checksum_trust(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        request: AppTrustRequest,
    ) -> Result<Vec<Frame>, RouterError> {
        let store = self.operator_app_policy.checksum_builds.clone();
        let Ok(_approval) = store.approval.try_lock() else {
            return Ok(vec![control_error_frame(
                &frame,
                "app_trust_busy",
                "Another build is being reviewed; try again after that approval ends.",
            )?]);
        };
        let read_store = store.clone();
        let checked = keychain_work(move || {
            let (entry, size, build_time) = checksum_candidate(request.path)?;
            let known = read_store.review(&entry).map_err(Refusal::store)?;
            Ok((entry, size, build_time, known))
        })
        .await;
        let (entry, size, build_time, known) = match checked {
            Ok(value) => value,
            Err(error) => return Ok(vec![refusal(&frame, error)?]),
        };
        if let Some(known) = known {
            return Ok(vec![reply(
                &frame,
                ops::APP_TRUST,
                Ok(AppTrustReply::checksums(known)),
            )?]);
        }
        let capture = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&ctx.connection_id)
            .cloned();
        let caller =
            CallerIdentity::from_lookup_result(capture.and_then(|capture| capture.local_caller()));
        let prompt = Question::new(self.question_details(), |details| {
            checksum_prompt(&entry, size, build_time, &caller, home_folders(), details)
        });
        let key = DeclineKey::for_caller(&caller, ctx.connection_id);
        let outcome = self
            .forwarding
            .operator_confirms()
            .approve_app_trust(ctx, &frame, prompt, caller.description(), key)
            .await;
        if outcome.code != "confirmed" {
            return Ok(vec![outcome.frame(&frame)]);
        }
        if !self.app_trust_owner(ctx.connection_id) {
            return Ok(vec![control_error_frame(
                &frame,
                "caller_not_authorized",
                DENIED,
            )?]);
        }
        // The review pins the bytes opened before the prompt. A replacement
        // at the same path will not match the stored digest at launch.
        let commit = store.clone();
        let result = keychain_work(move || {
            commit
                .add(entry)
                .map(AppTrustReply::checksums)
                .map_err(Refusal::store)
        })
        .await;
        Ok(vec![reply(&frame, ops::APP_TRUST, result)?])
    }
}

fn checksum_candidate(path: String) -> Result<(ChecksumAppBuild, u64, Option<u64>), Refusal> {
    let executable = Path::new(&path);
    checksum_builds::eligible_path(executable)
        .map_err(|reason| Refusal::new("app_build_ineligible", reason))?;
    let unreadable = |error: std::io::Error| {
        Refusal::new(
            "app_build_ineligible",
            format!("Could not read the app executable: {error}"),
        )
    };
    #[cfg(windows)]
    let capture =
        subc_os::ExecutableCapture::open_local_immutable(executable).map_err(unreadable)?;
    #[cfg(windows)]
    let file = capture.file();
    #[cfg(target_os = "linux")]
    let file = &checksum_builds::open_image(executable).map_err(unreadable)?;
    let size = file.metadata().map_err(unreadable)?.len();
    let digest = checksum_builds::hash_image(file).map_err(unreadable)?;
    #[cfg(windows)]
    let (version, build_time) = capture
        .file_version()
        .map_or((None, None), |(version, time)| (Some(version), time));
    #[cfg(target_os = "linux")]
    let (version, build_time) = (None, None); // ELF has no standard app-version or build-date field.
    Ok((
        ChecksumAppBuild::new(digest, path, version, 0),
        size,
        build_time,
    ))
}

fn checksum_prompt(
    entry: &ChecksumAppBuild,
    size: u64,
    build_time: Option<u64>,
    caller: &CallerIdentity,
    homes: &[std::path::PathBuf],
    details: bool,
) -> String {
    let homes: &[std::path::PathBuf] = if details { &[] } else { homes };
    let requester = prompt_requester(caller, homes);
    let checksum = if details {
        format!("\nSHA-256: {}", &entry.sha256[..16])
    } else {
        String::new()
    };
    let build_time = build_time.map_or_else(
        || "unknown".into(),
        |seconds| format!("{seconds} seconds since 1970-01-01 UTC"),
    );
    format!("Trust an Alfonso Desktop development build.\nApp: {}\nRequested by: {requester}\nSize: {size} bytes\nVersion: {}\nBuild time: {build_time}{checksum}\nOnly approve a build you just built or installed",
        prompt_path(Path::new(&entry.path), homes), entry.version.as_deref().unwrap_or("unknown"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::peer_identity::RouteOperatorApp;
    use crate::operator_apps::checksum_builds::ChecksumBuilds;
    use subc_os::local_peer::{CapturedPeer, ObservedPeer, PeerObservation, PeerUser};

    const DIGEST_PREFIX: &str = "4242";

    /// A handler whose saved store approves one test build, and a live
    /// launch entry for this test process started under that approval.
    struct LaunchedTestBuild {
        handler: ControlHandler,
        app: &'static str,
        _scratch: cortexkit_test_support::ScratchDir,
    }

    impl LaunchedTestBuild {
        fn new() -> Self {
            let scratch = cortexkit_test_support::ScratchDir::new("checksum-untrust");
            let store = ChecksumBuilds::new(Some(scratch.join("app-trust/trusted-builds.json")));
            let executable = scratch.join("alfonso-desktop");
            store
                .add(ChecksumAppBuild::new(
                    "42".repeat(32),
                    executable.to_str().unwrap().into(),
                    None,
                    0,
                ))
                .unwrap();
            let mut handler = ControlHandler::default();
            handler.operator_app_policy.checksum_builds = std::sync::Arc::new(store);
            let app = handler.operator_app_policy.app_id().unwrap();
            let approval = handler
                .operator_app_policy
                .checksum_builds
                .candidates()
                .unwrap()
                .remove(0);
            let process = subc_os::Process::open(std::process::id())
                .unwrap()
                .expect("the test process is alive");
            handler
                .launch_table
                .publish_test_build(app, std::process::id(), process, approval);
            Self {
                handler,
                app,
                _scratch: scratch,
            }
        }

        fn connect(&self, id: u64, pid: u32) -> ConnectionId {
            #[cfg(windows)]
            let user = PeerUser::Sid("S-1-5-21-1".into());
            #[cfg(target_os = "linux")]
            let user = PeerUser::Uid(subc_os::effective_uid());
            let connection = ConnectionId::new(id);
            self.handler.record_captured_peer(
                connection,
                CapturedPeer::from(ObservedPeer::Observed(PeerObservation {
                    user,
                    pid,
                    exe: None,
                    signing_id: None,
                })),
            );
            connection
        }

        fn route_candidate(&self) -> RouteOperatorApp {
            let launch = self.handler.launch_table.live_entry(self.app).unwrap();
            let app = subc_protocol::peer::OperatorApp::new(self.app, launch.pid);
            #[cfg(windows)]
            let stamp = crate::operator_apps::OperatorAppStamp::launch_stamp(app, launch);
            #[cfg(target_os = "linux")]
            let stamp = crate::operator_apps::OperatorAppStamp::linux_launch_stamp(app, launch);
            assert!(stamp.test_launch);
            RouteOperatorApp::verified_for_test(stamp)
        }
    }

    #[tokio::test]
    async fn checksum_untrust_closes_connections_from_the_revoked_launch() {
        // A route already bound with operator_app ends with its connection,
        // so untrust must close the launched process's connections, as on
        // macOS. A connection from another process stays open.
        let launched = LaunchedTestBuild::new();
        let own = launched.connect(1, std::process::id());
        let other = launched.connect(2, std::process::id().wrapping_add(1));
        let mut own_closed = launched.handler.forwarding.register_connection_close(own);
        let mut other_closed = launched.handler.forwarding.register_connection_close(other);

        let reply = launched
            .handler
            .untrust_checksum_build(DIGEST_PREFIX.into())
            .await
            .unwrap();
        assert_eq!(serde_json::to_value(reply).unwrap()["removed"], true);
        assert!(own_closed
            .try_recv()
            .unwrap()
            .to_string()
            .starts_with("app_untrusted:"));
        assert!(matches!(
            other_closed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(!launched
            .handler
            .operator_apps
            .lock()
            .unwrap()
            .contains_key(&own));
    }

    #[tokio::test]
    async fn checksum_untrust_between_verification_and_attachment_drops_the_stamp() {
        // The bind verified the stamp, then untrust ran before the route
        // attached it: the attachment check must see the withdrawn approval.
        let launched = LaunchedTestBuild::new();
        assert!(launched
            .route_candidate()
            .into_current_stamp(&launched.handler.launch_table)
            .is_some());
        let verified = launched.route_candidate();
        launched
            .handler
            .untrust_checksum_build(DIGEST_PREFIX.into())
            .await
            .unwrap();
        assert!(verified
            .into_current_stamp(&launched.handler.launch_table)
            .is_none());
    }

    #[tokio::test]
    async fn checksum_untrust_waits_for_an_app_open_in_flight() {
        // app.open holds the launch lock from selecting a test build until it
        // publishes the launch. Untrust must not slip in between: it waits,
        // and then revokes the launch that finished.
        let launched = LaunchedTestBuild::new();
        let approval = launched
            .handler
            .operator_app_policy
            .checksum_builds
            .candidates()
            .unwrap()
            .remove(0)
            .approval;
        let launch = launched
            .handler
            .app_open_launch_lock
            .clone()
            .lock_owned()
            .await;
        let handler = launched.handler.clone();
        let mut untrust =
            tokio::spawn(async move { handler.untrust_checksum_build(DIGEST_PREFIX.into()).await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut untrust)
                .await
                .is_err(),
            "untrust finished while a launch was in flight"
        );
        assert!(approval.is_current());
        drop(launch);
        untrust.await.unwrap().unwrap();
        assert!(!approval.is_current());
    }

    #[tokio::test]
    async fn checksum_launch_checks_run_at_most_two_at_a_time() {
        // Each launch check reads and hashes an executable, so at most two
        // run at once: with two checks running, a third waits for a slot.
        let launched = LaunchedTestBuild::new();
        let handler = launched.handler.clone();
        let connection = ConnectionId::new(9);
        handler.record_local_connection(connection);
        #[cfg(target_os = "linux")]
        let owner = subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid());
        #[cfg(windows)]
        let owner = subc_protocol::peer::ObservedPeer::observed_sid(
            subc_os::named_pipe::current_user_sid_string().unwrap(),
        );
        handler
            .observed_peers
            .lock()
            .unwrap()
            .insert(connection, owner);
        let slots = handler
            .operator_app_policy
            .checksum_builds
            .launch_checks
            .clone();
        assert_eq!(slots.available_permits(), 2);
        let first = slots.clone().acquire_owned().await.unwrap();
        let _second = slots.clone().acquire_owned().await.unwrap();
        let mut check = tokio::spawn(async move {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let ctx = RouteCtx {
                connection_id: connection,
                egress: crate::FrameSink::new(tx),
            };
            let body = serde_json::to_vec(&AppTrustedRequest::new().with_launch_check()).unwrap();
            let frame = Frame::build(
                subc_protocol::FrameType::Request,
                crate::control::control_flags(),
                0,
                0,
                1,
                body,
            )
            .unwrap();
            handler
                .handle_app_trust_ops(&ctx, frame, ops::APP_TRUSTED)
                .await
                .unwrap()
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut check)
                .await
                .is_err(),
            "a third launch check ran while two were running"
        );
        drop(first);
        let replies = check.await.unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&replies[0].body).unwrap();
        assert!(reply.get("launch_check").is_some(), "{reply}");
    }

    #[test]
    fn checksum_trust_accepts_and_ignores_macos_expected_cdhash() {
        let request: AppTrustRequest = serde_json::from_value(serde_json::json!({
            "op":"app.trust",
            "path":"/build/alfonso-desktop",
            "expected_cdhash":"not a macOS code hash"
        }))
        .unwrap();
        assert_eq!(request.path, "/build/alfonso-desktop");
        assert_eq!(
            request.expected_cdhash.as_deref(),
            Some("not a macOS code hash")
        );
        let refusal = checksum_candidate(request.path).unwrap_err();
        assert_eq!(refusal.code, "app_build_ineligible");
    }

    #[test]
    fn checksum_trust_prompt_names_opened_path_caller_and_size() {
        let caller = CallerIdentity::from_lookup_result(Some(subc_os::socket_peer::SocketPeer {
            pid: 7,
            executable: "/bin/ck".into(),
        }));
        let entry = ChecksumAppBuild::new(
            "0123456789abcdef".repeat(4),
            "/build/Alfonso\nSize: fake".into(),
            None,
            0,
        );
        assert_eq!(
            checksum_prompt(&entry, 456, None, &caller, &["/build".into()], false),
            format!(
                "Trust an Alfonso Desktop development build.\n\
                 App: ~{}Alfonso\\nSize: fake\n\
                 Requested by: ck (/bin/ck)\n\
                 Size: 456 bytes\nVersion: unknown\nBuild time: unknown\n\
                 Only approve a build you just built or installed",
                std::path::MAIN_SEPARATOR
            )
        );
        assert_eq!(
            checksum_prompt(&entry, 456, None, &caller, &["/build".into()], true),
            concat!(
                "Trust an Alfonso Desktop development build.\n",
                "App: /build/Alfonso\\nSize: fake\n",
                "Requested by: ck (/bin/ck)\n",
                "Size: 456 bytes\nVersion: unknown\nBuild time: unknown\n",
                "SHA-256: 0123456789abcdef\nOnly approve a build you just built or installed"
            )
        );
    }
}
