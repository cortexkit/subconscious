//! Turning settings protection on with as many modules as a full CortexKit
//! has. Whatever happens on the way, nobody may be left without a running
//! CortexKit: every module comes up again, also after a power cut.

use super::*;

/// All modules together, with those of the other tests.
const ALL: usize = 25;
/// Their processes don't run what the approval says, so it replaces them.
const REPLACED: [&str; 4] = ["many-01", "many-05", "many-09", "many-13"];
/// It takes no settings while the file for it exists.
const DEAF: &str = "many-07";
/// How long the replaced modules may be away.
const SECONDS_AWAY: Duration = Duration::from_secs(30);

fn many() -> Vec<String> {
    (0..ALL - MODULES.len())
        .map(|n| format!("many-{n:02}"))
        .collect()
}

fn all() -> Vec<String> {
    let mut all: Vec<_> = MODULES.iter().map(|(id, ..)| (*id).to_owned()).collect();
    all.extend(many());
    all
}

impl Rig {
    /// A computer with 25 modules that all run, without protection.
    async fn with_many_modules() -> Self {
        let rig = Self::new(&Extra::default());
        rig.make_standard();
        let mut program = stripped(env!("CARGO_BIN_EXE_updates-module-fixture"));
        let release = json!({"name": "many", "version": "1.0.0", "settings": "old"});
        program.extend_from_slice(format!("\n#updates-module {release}\n").as_bytes());
        let path = rig.root.join("many-modules");
        executable(&path, &program);
        rig.edit_settings(|modules| {
            for id in many() {
                modules.insert(
                    id,
                    json!({"program": path, "registration_channel": true, "reserved": true}),
                );
            }
        });
        rig.start().await;
        rig.wait_all(LIMIT).await;
        rig.edit_settings(|modules| {
            for id in REPLACED {
                modules[id]["args"] = json!(["--not-in-the-running-process"]);
            }
        });
        rig
    }

    async fn wait_all(&self, limit: Duration) {
        self.wait_for(&all(), limit).await;
    }

    async fn wait_for(&self, modules: &[String], limit: Duration) {
        let deadline = Instant::now() + limit;
        for module in modules {
            while self.call(module, b"who").await.is_err() {
                assert!(
                    Instant::now() < deadline,
                    "{module} isn't back: {}",
                    self.row(module)
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    fn deaf_file(&self) -> PathBuf {
        self.root
            .join("config/cortexkit")
            .join(format!("{DEAF}.deaf"))
    }

    /// A request on a connection of its own. `None` when the service is away.
    async fn ask(&self, role: &str, request: Value) -> Option<Value> {
        ask(&self.connection(), role, request).await
    }

    async fn wait_cutover_ended(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        loop {
            let status = self.ask("client", json!({"op": "config.status"})).await;
            let status = status.map_or(Value::Null, |mut status| status["status"].take());
            if status["state"] == "stamped" && !status["warnings"].to_string().contains("cutover") {
                return;
            }
            assert!(Instant::now() < deadline, "the cutover goes on: {status}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn whole_log(&self) -> String {
        let mut names: Vec<_> = fs::read_dir(self.data().join("run/logs"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("subc."))
            })
            .collect();
        names.sort();
        names
            .iter()
            .map(|path| fs::read_to_string(path).unwrap_or_default())
            .collect()
    }

    /// As a power cut ends the service.
    fn cut_power(&self) {
        let pid = fs::read_to_string(self.root.join("systemd/pid")).unwrap();
        let status = Command::new("/bin/kill")
            .args(["-KILL", pid.trim()])
            .status()
            .unwrap();
        assert!(status.success());
        // While the killed process is still ending, the service manager takes it for a
        // running one and starts nothing.
        loop {
            let state = Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .unwrap()
                .stdout;
            if state.trim_ascii().is_empty() || state.starts_with(b"Z") {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

async fn ask(connection: &Path, role: &str, request: Value) -> Option<Value> {
    let published = read_with_local_endpoint(connection).ok()?;
    let Some(LocalEndpoint::Unix { path }) = published.local_endpoint else {
        return None;
    };
    let mut stream = UnixStream::connect(path).await.ok()?;
    authenticate_client_with_role(&mut stream, &published.info, LIMIT, role)
        .await
        .ok()?;
    let mut last = None;
    let mut request = Some(request);
    while let Some(next) = request.take() {
        let frame = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            1,
            next.to_string().into_bytes(),
        )
        .unwrap();
        write_frame(&mut stream, &frame).await.ok()?;
        let reply = tokio::time::timeout(LIMIT * 2, read_frame(&mut stream))
            .await
            .ok()?
            .ok()??;
        let reply: Value = serde_json::from_slice(&reply.body).ok()?;
        // The review and its approval must come from one connection.
        if let Some(digest) = reply["view"]["digest"].as_str() {
            request = Some(json!({"op": "config.apply", "digest": digest}));
        }
        last = Some(reply);
    }
    last
}

fn cpu_ms(pid: u64) -> u64 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<_> = stat
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .collect();
    fields[11..13]
        .iter()
        .map(|ticks| ticks.parse::<u64>().unwrap() * 10)
        .sum()
}

/// The part of a core that the service needs in a minute of peace.
async fn idle(rig: &Rig, title: &str) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    let pid = rig.pid_of_service();
    let (before, started) = (cpu_ms(pid), Instant::now());
    tokio::time::sleep(Duration::from_secs(60)).await;
    println!(
        "[idle, {title}: {:.2} % of a core]",
        (cpu_ms(pid) - before) as f64 / started.elapsed().as_secs_f64() / 10.0
    );
}

/// Several programs ask the service all the time while protection goes on.
/// Every module that the approval replaces is back within seconds, and nothing
/// waits for the person at any moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn many_modules_come_back_when_protection_goes_on_under_load() {
    let rig = Rig::with_many_modules().await;
    idle(&rig, "protection off").await;
    let mut load = tokio::task::JoinSet::new();
    for worker in 0..6 {
        let connection = rig.connection();
        load.spawn(async move {
            let mut most_waiting = 0;
            loop {
                let request = match worker % 3 {
                    0 => json!({"op": "config.status"}),
                    1 => json!({"op": "supervisor.list"}),
                    _ => json!({"op": "config.settings"}),
                };
                if let Some(reply) = ask(&connection, "client", request).await {
                    most_waiting = reply["status"]["pending_proposals"]
                        .as_u64()
                        .filter(|_| reply["status"]["state"] == "stamped")
                        .map_or(most_waiting, |count| most_waiting.max(count));
                }
                if most_waiting > 0 {
                    return most_waiting;
                }
            }
        });
    }
    let before: BTreeMap<_, _> = REPLACED.map(|id| (id, rig.pid(id))).into();
    let started = Instant::now();
    let reply = rig
        .ask("desktop-app", json!({"op": "config.stamp"}))
        .await
        .unwrap();
    assert_eq!(reply["generation"], 1, "{reply}");
    println!(
        "[the approval took {:.1} s]",
        started.elapsed().as_secs_f64()
    );
    rig.wait_all(SECONDS_AWAY).await;
    rig.wait_cutover_ended(SECONDS_AWAY).await;
    println!("[all serve after {:.1} s]", started.elapsed().as_secs_f64());
    for id in REPLACED {
        assert_ne!(rig.pid(id), before[id], "{id} was replaced");
    }
    assert!(
        load.try_join_next().is_none(),
        "something waited for the person"
    );
    load.shutdown().await;
    idle(&rig, "protection on").await;
}

/// One module doesn't take its settings when protection goes on. It is named,
/// everything else goes on, and the service starts from the store again. The
/// module then gets its settings anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn many_modules_go_on_when_one_takes_no_settings() {
    let rig = Rig::with_many_modules().await;
    fs::write(rig.deaf_file(), "").unwrap();
    let reply = rig
        .ask("desktop-app", json!({"op": "config.stamp"}))
        .await
        .unwrap();
    assert_eq!(reply["generation"], 1, "{reply}");
    let others: Vec<_> = all().into_iter().filter(|id| id != DEAF).collect();
    rig.wait_for(&others, SECONDS_AWAY).await;
    rig.wait_cutover_ended(LIMIT).await;
    step("its time is over");
    let deadline = Instant::now() + LIMIT;
    while !rig
        .whole_log()
        .lines()
        .any(|line| line.contains("didn't take its approved settings") && line.contains(DEAF))
    {
        assert!(Instant::now() < deadline, "nobody names {DEAF}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    rig.wait_for(&others, SECONDS_AWAY).await;
    // The service writes that down right after it has named the module.
    let deadline = Instant::now() + LIMIT;
    loop {
        let store = fs::read(rig.data().join("config-store/approved.json")).unwrap();
        let store: Value = serde_json::from_slice(&store).unwrap();
        let noted = &store["body"]["generations"]["1"]["generation"]["never_redeliver"];
        if *noted == json!([DEAF]) {
            break;
        }
        assert!(Instant::now() < deadline, "written down: {noted}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    step("the computer starts again, and the module still takes nothing");
    rig.cut_power();
    rig.start_service();
    rig.wait_service().await;
    rig.wait_for(&others, LIMIT).await;
    step("it takes them now");
    fs::remove_file(rig.deaf_file()).unwrap();
    let (exit, text) = rig.ck(&["module", "restart", DEAF]);
    assert_eq!(exit, 0, "{text}");
    rig.wait_all(LIMIT).await;
    let deadline = Instant::now() + LIMIT;
    while rig
        .call(DEAF, b"who")
        .await
        .map_or(true, |who| who["settings"].is_null())
    {
        assert!(Instant::now() < deadline, "{DEAF} never got its settings");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The computer loses power at each step between the approval and the end of
/// the cutover. The next start brings up every module.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn many_modules_start_after_a_power_cut_at_each_step() {
    const RECONCILED: &[&str] = &["approved daemon entry reconciled"];
    // Each approval has a higher number than the one before it.
    const DELIVERED: &[&str] = &["result=delivered generation=", "status=pending"];
    const STOPPED: &[&str] = &["the approval replaces the running process"];
    let rig = Rig::with_many_modules().await;
    let times = |parts: &[&str]| {
        rig.whole_log()
            .lines()
            .filter(|line| parts.iter().all(|part| line.contains(part)))
            .count()
    };
    for (title, line, count) in [
        ("the approval is written", &[][..], 0),
        ("the first settings are delivered", DELIVERED, 1),
        ("the first module is through", RECONCILED, 1),
        ("the first process is stopped", STOPPED, 1),
        ("most settings are delivered", DELIVERED, 12),
        ("most modules are through", RECONCILED, 20),
        ("every module is through", RECONCILED, ALL),
    ] {
        step(title);
        let seen = times(line);
        let revision = |rig: &Rig| {
            fs::read(rig.data().join("config-store/approved.json"))
                .ok()
                .and_then(|store| serde_json::from_slice::<Value>(&store).ok())
                .map_or(Value::Null, |store| store["body"]["stamped"].clone())
        };
        let connection = rig.connection();
        let approval = tokio::spawn(async move {
            ask(&connection, "desktop-app", json!({"op": "config.stamp"})).await
        });
        let deadline = Instant::now() + LIMIT;
        while revision(&rig) != json!(true) || times(line) < seen + count {
            assert!(
                Instant::now() < deadline,
                "{title} never happened; {} times {line:?}",
                times(line) - seen
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        rig.cut_power();
        let _ = approval.await;
        rig.start_service();
        rig.wait_service().await;
        rig.wait_all(LIMIT).await;
        rig.wait_cutover_ended(SECONDS_AWAY).await;
        assert_eq!(rig.protection(), true, "{title}");
        // Off again, for the next step. A process that runs something else than
        // its entry says is replaced again.
        let reply = rig
            .ask("desktop-app", json!({"op": "config.unstamp"}))
            .await;
        assert!(reply.is_some_and(|reply| reply["generation"].is_u64()));
        rig.wait_all(LIMIT).await;
        rig.edit_settings(|modules| {
            for id in REPLACED {
                modules[id]["args"] = json!([format!("--after-step-{count}-{}", title.len())]);
            }
        });
    }
}
