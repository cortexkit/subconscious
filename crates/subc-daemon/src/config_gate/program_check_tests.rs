//! `config.program_check`, and the look at a program file before a restart.

use super::*;
use std::path::Path;
use subc_control::config::{ConfigNewProgram, ConfigProgramCheck, ConfigProgramVerdict};

impl Computer {
    /// A downloaded release that isn't installed yet.
    fn download(&self, release: &str) -> PathBuf {
        let file = self.rig.path.join(format!("downloaded-{release}"));
        std::fs::write(&file, self.program(release)).unwrap();
        file
    }

    fn installed(&self) -> PathBuf {
        self.rig.path.join(BINARY)
    }

    fn ask(&self, owner: &RuntimeOwner, file: &Path) -> ConfigProgramVerdict {
        let (stamped, mut verdicts) = owner
            .program_check(vec![ConfigProgramCheck {
                module_id: "a".into(),
                programs: vec![ConfigNewProgram::new(
                    self.installed().to_string_lossy(),
                    file.to_string_lossy(),
                )],
            }])
            .unwrap();
        assert!(stamped);
        assert_eq!(verdicts.len(), 1);
        verdicts.remove(0)
    }
}

/// The answer about a downloaded file is the one that its start gives, word
/// for word, and asking changes nothing.
#[test]
fn a_downloaded_program_gets_the_answer_that_its_start_gives() {
    let computer = computer!(a_downloaded_program_gets_the_answer_that_its_start_gives);
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    computer.install("1.1.0");
    let owner = computer.rig.owner("ask");
    computer.rig.stamp(&owner);
    computer.start(&owner).unwrap();
    let mut newest = computer.entry(json!("1.3.0"), "1.3.0");
    newest["min_version"] = json!("1.0.0");
    computer.keep_components(30, json!({"widget": newest}));

    let before = serde_json::to_value(body(&owner)).unwrap();
    let files = ["1.3.0", "self-built", "1.0.0", "1.1.0"].map(|name| computer.download(name));
    let answers = files.each_ref().map(|file| computer.ask(&owner, file));
    assert_eq!(serde_json::to_value(body(&owner)).unwrap(), before);
    assert!(answers[0].admitted && answers[0].stopped.is_none());
    assert!(answers[3].admitted, "it is the approved program");
    let code = |answer: &ConfigProgramVerdict| answer.stopped.clone().unwrap().code;
    assert_eq!(code(&answers[1]), codes::NEEDS_APPROVAL);
    assert_eq!(code(&answers[2]), codes::OLDER_VERSION);
    let missing = computer.ask(&owner, Path::new("/no/such/file"));
    assert_eq!(code(&missing), codes::NEEDS_APPROVAL);

    // The installed file has stayed what it was, so the module still starts.
    computer.start(&owner).unwrap();
    for (release, answer) in [("self-built", &answers[1]), ("1.0.0", &answers[2])] {
        computer.install(release);
        assert_eq!(computer.start(&owner).err(), answer.stopped);
    }
    computer.install("1.3.0");
    computer.start(&owner).unwrap();
}

#[test]
fn a_file_that_changes_after_the_answer_is_still_refused_at_the_start() {
    let computer = computer!(a_file_that_changes_after_the_answer_is_still_refused_at_the_start);
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("ask-then-change");
    computer.rig.stamp(&owner);
    assert!(computer.ask(&owner, &computer.download("1.1.0")).admitted);
    computer.install("something-else");
    computer.refused(&owner, codes::NEEDS_APPROVAL, "isn't a CortexKit release");
}

/// Files of other modules, and a second program that nobody named, are judged
/// as they are installed.
#[test]
fn a_check_looks_only_at_the_programs_of_its_module() {
    let computer = computer!(a_check_looks_only_at_the_programs_of_its_module);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("ask-others");
    computer.rig.stamp(&owner);
    let check = |module: &str, path: &Path| ConfigProgramCheck {
        module_id: module.into(),
        programs: vec![ConfigNewProgram::new(
            path.to_string_lossy(),
            computer.download("self-built").to_string_lossy(),
        )],
    };
    let (_, verdicts) = owner
        .program_check(vec![
            check("a", Path::new("/another/program")),
            check("unknown", &computer.installed()),
        ])
        .unwrap();
    assert!(verdicts[0].admitted);
    assert_eq!(
        verdicts[1].stopped.as_ref().unwrap().code,
        codes::SETTINGS_NOT_APPROVED
    );
    // The installed file was replaced without a restart.
    computer.install("self-built");
    let (_, verdicts) = owner
        .program_check(vec![check("a", Path::new("/another/program"))])
        .unwrap();
    assert_eq!(
        verdicts[0].stopped.as_ref().unwrap().code,
        codes::NEEDS_APPROVAL
    );
}

#[test]
fn a_restart_is_refused_before_anything_stops_when_the_file_was_replaced() {
    let computer = computer!(a_restart_is_refused_before_anything_stops_when_the_file_was_replaced);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("restart");
    computer.rig.stamp(&owner);
    computer.start(&owner).unwrap();
    // This is what the service asks before it hands a restart to the module's
    // supervisor, which stops the running process first.
    owner.checked_admission_hold(Some("a")).unwrap();
    computer.install("self-built");
    let refused = owner.checked_admission_hold(Some("a")).unwrap_err();
    assert_eq!(refused.code, "config_gated");
    assert!(refused.detail.contains("isn't a CortexKit release"));
    assert!(
        owner
            .published
            .read()
            .unwrap()
            .stopped_reason("a")
            .is_none(),
        "a module that runs isn't marked as refused by the question"
    );
    computer.keep(20, "1.1.0");
    computer.install("1.1.0");
    owner.checked_admission_hold(Some("a")).unwrap();
}

/// The review has only the release list, and nothing is downloaded yet.
#[test]
fn a_release_list_alone_tells_which_programs_would_be_refused() {
    let computer = computer!(a_release_list_alone_tells_which_programs_would_be_refused);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("review");
    computer.rig.stamp(&owner);
    owner.follow_program_files().unwrap();
    let installed = std::fs::canonicalize(computer.installed()).unwrap();
    let review = |made: u64, version: &str, change: &dyn Fn(&mut serde_json::Value)| {
        let mut components = json!({"widget": computer.entry(json!(version), version)});
        change(&mut components["widget"]);
        let list: cortexkit_release_index::ReleaseIndex = serde_json::from_value(json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": made, "components": components,
        }))
        .unwrap();
        let sha256 = list.components["widget"].assets[current_target().unwrap()][BINARY]
            .executable_sha256
            .clone();
        crate::config_gate::refused_by_list(&body(&owner), &computer.lists, &list, |path| {
            (path == installed).then(|| sha256.clone())
        })
        .pop()
        .map(|(module, reason)| {
            assert_eq!(module, "a");
            reason.code
        })
    };
    let nothing = |_: &mut serde_json::Value| {};
    assert_eq!(review(20, "1.1.0", &nothing), None);
    assert_eq!(review(20, "1.0.0", &nothing), None);
    assert_eq!(
        review(20, "0.9.0", &nothing).as_deref(),
        Some(codes::OLDER_VERSION)
    );
    assert_eq!(
        review(20, "1.1.0", &|widget| widget["min_version"] =
            json!("1.2.0"))
        .as_deref(),
        Some(codes::WITHDRAWN_VERSION)
    );
    assert_eq!(
        review(20, "1.1.0", &|widget| {
            widget["assets"][current_target().unwrap()][BINARY]["executable_sha256"] = json!(null);
        })
        .as_deref(),
        Some(codes::NEEDS_APPROVAL)
    );
}

/// Other systems would write other paths.
#[cfg(target_os = "linux")]
mod samples {
    use super::*;
    use crate::{ControlHandler, FrameSink, RouteCtx};
    use subc_protocol::{Flags, Frame, FrameType, Priority};

    const CLIENT: ConnectionId = ConnectionId::new(74);

    struct Service {
        handler: ControlHandler,
        ctx: RouteCtx,
        _rx: tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
    }

    impl Service {
        fn new(owner: Arc<RuntimeOwner>, own_user: bool) -> Self {
            let handler = ControlHandler::new(Arc::new(crate::Registry::default()))
                .with_config_runtime(owner);
            handler.record_observed_peer(
                CLIENT,
                subc_os::local_peer::ObservedPeer::Observed(subc_os::local_peer::PeerObservation {
                    user: subc_os::local_peer::PeerUser::Uid(subc_os::effective_uid()),
                    pid: std::process::id(),
                    exe: None,
                    signing_id: None,
                }),
            );
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            Self {
                handler,
                ctx: RouteCtx {
                    connection_id: if own_user {
                        CLIENT
                    } else {
                        ConnectionId::new(75)
                    },
                    egress: FrameSink::new(tx),
                },
                _rx: rx,
            }
        }

        async fn ask(&self, request: &serde_json::Value) -> serde_json::Value {
            let frame = Frame::build(
                FrameType::Request,
                Flags::new(false, Priority::Interactive, false),
                0,
                0,
                1,
                serde_json::to_vec(request).unwrap(),
            )
            .unwrap();
            let frames = Box::pin(self.handler.handle_control_frame(&self.ctx, frame))
                .await
                .unwrap();
            assert_eq!(frames.len(), 1);
            serde_json::from_slice(&frames[0].body).unwrap()
        }
    }

    /// The samples in `vectors/config-program-check-v1` come from the real handler.
    #[tokio::test]
    async fn program_check_samples_match_real_handler_bytes() {
        let computer = computer!(program_check_samples_match_real_handler_bytes);
        computer.keep(10, "1.0.0");
        computer.install("1.0.0");
        let owner = Arc::new(computer.rig.owner("samples"));
        let service = Service::new(owner.clone(), true);
        let installed = computer.installed();
        let request = |file: &Path| {
            json!({"op": "config.program_check", "modules": [
                {"module_id": "a", "programs": [{"path": installed, "file": file}]},
            ]})
        };
        let mut samples = BTreeMap::new();
        let mut record = |name: &str, request: serde_json::Value, reply: serde_json::Value| {
            samples.insert(
                format!("{name}.json"),
                json!({"request": request, "reply": reply}),
            );
        };
        let release = request(&computer.download("1.1.0"));
        let self_built = request(&computer.download("self-built"));
        record(
            "approval-off",
            self_built.clone(),
            service.ask(&self_built).await,
        );
        computer.rig.stamp(&owner);
        computer.keep(20, "1.1.0");
        let probe = json!({"op": "config.program_check", "modules": []});
        record("approval-on", probe.clone(), service.ask(&probe).await);
        record("admitted", release.clone(), service.ask(&release).await);
        record(
            "needs-approval",
            self_built.clone(),
            service.ask(&self_built).await,
        );
        let mut newest = computer.entry(json!("1.2.0"), "1.2.0");
        newest["min_version"] = json!("1.2.0");
        computer.keep_components(30, json!({"widget": newest}));
        record(
            "withdrawn-version",
            release.clone(),
            service.ask(&release).await,
        );
        let other_user = Service::new(owner.clone(), false);
        record(
            "other-user",
            release.clone(),
            other_user.ask(&release).await,
        );

        assert_eq!(samples["approval-off.json"]["reply"]["stamped"], false);
        assert_eq!(
            samples["other-user.json"]["reply"]["code"],
            "owner_required"
        );
        let home = computer.rig.path.to_str().unwrap().to_owned();
        write_samples(samples, &home);
    }

    fn write_samples(samples: BTreeMap<String, serde_json::Value>, home: &str) {
        let update = std::env::var_os("UPDATE_GOLDEN").is_some();
        // A copy of the samples to record in; see `vector_root` in
        // `stamp_vectors_tests.rs`.
        let root = update
            .then(|| std::env::var_os("CONFIG_VECTOR_ROOT"))
            .flatten()
            .map_or_else(
                || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors"),
                PathBuf::from,
            );
        let directory = root.join("config-program-check-v1");
        let mut sums = String::new();
        for (name, sample) in samples {
            let canonical = subc_config::canonical_json(&sample).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&canonical).unwrap();
            let text = serde_json::to_string_pretty(&value).unwrap() + "\n";
            let text = text.replace(home, "/home/example");
            if update {
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::write(directory.join(&name), &text).unwrap();
            }
            assert_eq!(
                std::fs::read_to_string(directory.join(&name)).unwrap_or_default(),
                text,
                "{name}; regenerate with UPDATE_GOLDEN=1"
            );
            sums.push_str(&format!("{:x}  {name}\n", sha2::Sha256::digest(&text)));
        }
        if update {
            std::fs::write(directory.join("SHA256SUMS"), &sums).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(directory.join("SHA256SUMS")).unwrap_or_default(),
            sums
        );
    }
}
