//! `ck` on a computer whose CortexKit was copied, with the real service and
//! stand-ins for the vault and account programs. The vault records what it was
//! asked and whether any module had run by then.

use super::*;

use machine_copy::{fingerprint, mark_copy, record, sorted, HERE, MACHINE};
use subc_client_rs::MachineState;

const MODULE: &str = "plain-exitless";
const WORDS: &str = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty more of the words";
const COPIED: &str =
    "This CortexKit was copied from another computer. Say which one counts: ck machine";
const REPLACED: &str =
    "Another computer took this one's place. Say what should happen here: ck machine";
const SIGN_IN: &str =
    "One step is left before CortexKit runs here: sign in with ck account login --pair";

pub(super) fn configure(root: &Path, replaced: bool) -> Value {
    let data = root.join("data/cortexkit");
    fs::create_dir_all(data.join("claustrum")).unwrap();
    fs::create_dir_all(data.join("bin")).unwrap();
    fs::write(data.join("machine-id"), MACHINE).unwrap();
    if replaced {
        let body = json!({"v": 1, "system": fingerprint(HERE), "counts_since_ms": 1_000,
            "replaced": {"at_ms": 2_000, "same_key": true}});
        fs::write(record(root), body.to_string()).unwrap();
    } else {
        mark_copy(root);
    }
    fs::write(data.join("claustrum/store.db"), "store").unwrap();
    let at = root.display();
    let started = format!("[ -e '{at}/{MODULE}.started' ] && echo 'a module ran' >> '{at}/asked'");
    script(
        root,
        "ck-claustrum",
        &format!(
            r#"echo "$*" >> '{at}/asked'
{started}
if [ -e '{at}/unsure' ]; then exit 1; fi
if [ -e '{at}/locked' ]; then echo '{{"opens":false,"reason":"key_store_unavailable","ways":[]}}'; exit; fi
if [ -e '{at}/opens' ]; then echo '{{"opens":true}}'; else
echo '{{"opens":false,"reason":"key_missing","ways":["recovery_key"]}}'; fi"#
        ),
    );
    script(
        root,
        "ck-auth",
        &format!(
            r#"echo "$*" >> '{at}/asked'
if [ "$1" = --ck-domain ]; then echo 'Credential Vault'; exit; fi
if [ "$*" = status ]; then echo 'Vault is reachable'; exit; fi
{started}
[ "$(cat)" = '{WORDS}' ] || exit 13
touch '{at}/opens'"#
        ),
    );
    script(
        root,
        "ck-account",
        r#"if [ "$1" = --ck-domain ]; then echo 'CortexKit Account'; else echo "Account command: $*"; fi"#,
    );
    json!({MODULE: {
        "program": "/bin/sh", "protocol": "none", "enabled": true,
        "registration_channel": false, "reserved": false,
        "args": ["-c", "echo $$ >> \"$1\"; exec sleep 300", "sh",
            root.join(format!("{MODULE}.started"))],
    }})
}

/// Another process writes it, so that no writable descriptor of this one keeps the
/// program from being started.
fn script(root: &Path, name: &str, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let draft = root.join(name);
    fs::write(&draft, format!("#!/bin/sh\n{text}\n")).unwrap();
    let program = root.join("data/cortexkit/bin").join(name);
    let copied = std::process::Command::new("cp")
        .args([&draft, &program])
        .status();
    assert!(copied.unwrap().success());
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
}

struct Said {
    code: i32,
    out: String,
    err: String,
}

impl Rig {
    async fn held(replaced: bool) -> Self {
        Self::start_with(UpgradeFixture::HeldComputer { replaced }).await
    }

    async fn say(&self, args: &str, input: &str) -> Said {
        let mut child = isolated(common::ckdev_ck(), self.root.path())
            .args(args.split(' ').filter(|arg| !arg.is_empty()))
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // One that refuses early closes its input.
        let _ = stdin.write_all(input.as_bytes()).await;
        drop(stdin);
        let output = timeout(Duration::from_secs(100), child.wait_with_output())
            .await
            .unwrap_or_else(|_| panic!("ck {args} doesn't end"))
            .unwrap();
        Said {
            code: output.status.code().unwrap(),
            out: String::from_utf8(output.stdout).unwrap(),
            err: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// What the vault's programs were asked since the last look.
    fn asked(&self) -> Vec<String> {
        let path = self.root.join("asked");
        let asked = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(path);
        asked.lines().map(str::to_owned).collect()
    }

    async fn state(&self) -> MachineState {
        let local = self.machine_local().await;
        local.machine_status().await.unwrap().state
    }

    async fn module_has_started(&self) {
        timeout(WAIT, async {
            while self.starts(MODULE).is_empty() {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the module didn't start: {}", self.all_logs()));
    }

    fn never_started(&self) {
        assert_eq!(self.starts(MODULE), Vec::<String>::new());
    }
}

fn answer(id: u64, way: Value, secret: &str) -> String {
    json!({"type": "answer", "id": id, "way": way, "secret": secret}).to_string() + "\n"
}

const CHECK: &str = "copied --check --json";
const RECOVER: &str = "recover --words-stdin";

#[tokio::test]
async fn a_copied_computers_module_starts_only_after_the_answer() {
    let rig = Rig::held(false).await;
    // The first question is answered with no.
    let said = rig.say("machine replaces-old", "").await;
    assert_eq!(said.code, 1, "{}", said.err);
    assert!(said.err.contains("You said no"), "{}", said.err);
    assert_eq!(rig.asked(), Vec::<String>::new());

    // Nobody can give the recovery key here, so the choice waits.
    let said = rig.say("machine replaces-old", "").await;
    assert_eq!(said.code, 1, "{}", said.err);
    assert!(said.err.contains("in a terminal"), "{}", said.err);
    assert_eq!(rig.asked(), [CHECK]);
    let said = rig.say("machine", "").await;
    assert!(
        said.out.contains("Go on:         ck machine replaces-old"),
        "{}",
        said.out
    );
    assert_eq!(rig.state().await, MachineState::Copied);
    rig.never_started();

    fs::write(rig.root.join("opens"), "").unwrap();
    let said = rig.say("machine replaces-old", "").await;
    assert_eq!(said.code, 0, "{}\n{}", said.out, said.err);
    assert!(
        said.out
            .contains("This computer counts now.\n\nStack started."),
        "{}",
        said.out
    );
    assert!(!said.out.contains("sign in again"), "{}", said.out);
    assert_eq!(rig.asked(), [CHECK], "no module ran before the keys opened");
    rig.module_has_started().await;
    let said = rig.say("machine", "").await;
    assert!(
        said.out
            .starts_with("This computer counts. Your account hears it as soon as"),
        "{}",
        said.out
    );
}

#[tokio::test]
async fn use_again_repeats_the_sign_in_instruction_without_verifying_again() {
    let rig = Rig::held(true).await;
    let said = rig.say("machine use-again", "").await;
    assert!(said.err.contains("You said no"), "{}", said.err);
    fs::write(rig.root.join("opens"), "").unwrap();
    let said = rig.say("machine use-again", "").await;
    assert_eq!(said.code, 0, "{}\n{}", said.out, said.err);
    let done = said
        .out
        .split_once("This computer is ready for your sign-in.\n\n")
        .unwrap()
        .1;
    assert!(
        said.out
            .ends_with("One step is left: sign in with ck account login --pair. Until then nothing else runs here, and your other computer goes on.\n"),
        "{}",
        said.out
    );
    assert_eq!(rig.asked(), [CHECK]);
    assert!(rig.state().await.needs_sign_in());
    let operator_events = rig.root.join("operator-events");
    let verified = fs::read(&operator_events).unwrap();
    let again = rig.say("machine use-again", "").await;
    assert_eq!(again.code, 0, "{}", again.err);
    assert_eq!(
        again.out,
        format!("This computer is ready for your sign-in.\n\n{done}")
    );
    assert_eq!(fs::read(operator_events).unwrap(), verified);
    assert_eq!(rig.asked(), Vec::<String>::new());
    for (args, answer) in [
        ("account login --pair", "Account command: login --pair"),
        ("auth status", "Vault is reachable"),
    ] {
        let command = rig.say(args, "").await;
        assert_eq!(command.code, 0, "ck {args}: {}", command.err);
        assert_eq!(command.out.trim(), answer);
    }
    rig.never_started();
}

#[tokio::test]
async fn commands_explain_why_the_computer_needs_sign_in() {
    let rig = Rig::held(true).await;
    rig.say("machine use-again", "").await;
    fs::write(rig.root.join("opens"), "").unwrap();
    let said = rig.say("machine use-again", "").await;
    assert_eq!(said.code, 0, "{}", said.err);
    assert!(rig.state().await.needs_sign_in());
    for args in ["upgrade --undo", "setup --yes", "restore --list"] {
        let said = rig.say(args, "").await;
        assert_ne!(said.code, 0, "ck {args}");
        assert_eq!(
            said.err.lines().next(),
            Some(SIGN_IN),
            "ck {args}: {}",
            said.err
        );
    }
    for args in [
        "upgrade --check",
        "stack status --quick",
        "doctor",
        "health",
        "module list",
    ] {
        let said = rig.say(args, "").await;
        assert_eq!(
            said.out.lines().next(),
            Some(SIGN_IN),
            "ck {args}: {}",
            said.out
        );
    }
    rig.never_started();
}

#[tokio::test]
async fn a_choice_can_be_taken_back_and_keep_both_changes_nothing_yet() {
    let rig = Rig::held(false).await;
    rig.say("machine replaces-old", "").await;
    rig.say("machine replaces-old", "").await;
    let local = rig.machine_local().await;
    assert!(local.machine_status().await.unwrap().pending.is_some());
    let said = rig.say("machine undecide", "").await;
    assert_eq!(said.code, 0, "{}", said.err);
    assert!(
        said.out.starts_with("Your choice is taken back."),
        "{}",
        said.out
    );
    assert!(local.machine_status().await.unwrap().pending.is_none());
    let said = rig.say("machine undecide", "").await;
    assert_eq!(said.code, 0, "{}", said.err);
    assert!(
        said.out.starts_with("There was no choice to take back."),
        "{}",
        said.out
    );

    let before = fs::read(record(rig.root.path())).unwrap();
    let said = rig.say("machine keep-both", "").await;
    assert_eq!(said.code, 1);
    assert!(
        said.err.starts_with("This CortexKit can't do that yet."),
        "{}",
        said.err
    );
    assert_eq!(fs::read(record(rig.root.path())).unwrap(), before);
    rig.never_started();
}

/// The vault's own command can't say it: it only finds no vault that answers.
#[tokio::test]
async fn a_person_reads_first_that_nothing_runs_here_also_before_another_programs_words() {
    for (replaced, line) in [(false, COPIED), (true, REPLACED)] {
        let rig = Rig::held(replaced).await;
        let said = rig.say("auth status", "").await;
        assert_eq!(said.out.trim(), "Vault is reachable");
        assert_eq!(said.err, "", "a script gets the command's own words only");

        let mut command = isolated(common::ckdev_ck(), rig.root.path());
        command.args(["auth", "status"]);
        let screen =
            tokio::task::spawn_blocking(move || common::terminal::screen(command.as_std()))
                .await
                .unwrap();
        let text = screen.screen().contents();
        assert!(text.starts_with(line), "{text}");
        assert!(text.trim_end().ends_with("Vault is reachable"), "{text}");
    }
}

#[tokio::test]
async fn every_command_says_first_that_nothing_runs_here() {
    for (replaced, line) in [(false, COPIED), (true, REPLACED)] {
        let rig = Rig::held(replaced).await;
        for args in [
            "",
            "module list",
            "health",
            "doctor",
            "stack status --quick",
            "upgrade --check",
        ] {
            let said = rig.say(args, "").await;
            assert_eq!(
                said.out.lines().next(),
                Some(line),
                "ck {args}: {}",
                said.out
            );
        }
        // They fail, or refuse before they change anything.
        for args in [
            "module start plain-exitless",
            "setup --yes",
            "upgrade --undo",
            "restore --list",
        ] {
            let said = rig.say(args, "").await;
            assert_ne!(said.code, 0, "ck {args}");
            assert_eq!(
                said.err.lines().next(),
                Some(line),
                "ck {args}: {}",
                said.err
            );
        }
        let said = rig.say("setup --stream --with aft", "").await;
        assert!(said.out.contains(line), "{}", said.out);
        let said = rig.say("doctor", "").await;
        assert_eq!(
            said.out.matches("Run: ck machine").count(),
            1,
            "{}",
            said.out
        );
        assert!(!said.out.contains(MODULE), "{}", said.out);
        let said = rig.say("doctor --json", "").await;
        let report: Value = serde_json::from_str(&said.out).unwrap();
        let code = if replaced {
            "replaced_computer"
        } else {
            "copied_computer"
        };
        let row = report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == format!("service.{code}"))
            .unwrap();
        assert_eq!(
            row["causes"],
            json!([{"code": code, "group": "other", "module": "subc"}])
        );
        rig.never_started();
    }
}

#[tokio::test]
async fn adopt_leaves_no_hold_at_the_next_start() {
    const NEW: &str = "fedcba9876543210fedcba9876543211";
    let mut rig = Rig::held(false).await;
    // Not while the running service asks which computer counts.
    for args in ["machine adopt", "machine adopt --force"] {
        let said = rig.say(&format!("{args} {NEW}"), "").await;
        assert_ne!(said.code, 0);
        assert_eq!(said.err.lines().next(), Some(COPIED), "{}", said.err);
    }
    let id = rig.root.join("data/cortexkit/machine-id");
    assert_eq!(fs::read_to_string(&id).unwrap().trim(), MACHINE);

    // A computer that counts, with the fingerprint that belongs to its old id.
    // `machine adopt` runs without the service, so it reads the real computer.
    let real = subc_os::system_id::current().ok().flatten();
    let here = real.as_ref().map_or(HERE, |id| id.as_str());
    fs::remove_file(record(rig.root.path())).unwrap();
    rig.restart_machine(here).await;
    assert_eq!(rig.state().await, MachineState::Ok);
    rig.module_has_started().await;
    rig.process.kill().await.unwrap();
    fs::remove_file(&rig.connection).unwrap();
    fs::remove_file(rig.root.join(format!("{MODULE}.started"))).unwrap();

    let said = rig.say(&format!("machine adopt {NEW}"), "").await;
    assert_eq!(said.code, 0, "{}", said.err);
    assert!(
        said.out.contains("If this CortexKit was copied from another computer, start it and run ck machine instead."),
        "{}",
        said.out
    );
    rig.restart_machine(here).await;
    let status = rig.machine_local().await.machine_status().await.unwrap();
    assert_eq!((status.state, &*status.machine_id), (MachineState::Ok, NEW));
    rig.module_has_started().await;
}

/// The samples of `vectors/ck-machine-v1`, from the real command.
#[tokio::test]
async fn ck_machine_samples_come_from_the_command() {
    const STREAM: &str = "machine replaces-old --json --stream --from copied";
    let mut samples = Samples::default();
    let rig = Rig::held(false).await;
    let said = rig.say("--json machine", "").await;
    samples.add("status-copied", said);
    let said = rig
        .say(
            "machine use-again --json --stream --from replaced --replaced-at 7",
            "",
        )
        .await;
    samples.add("out-of-date", said);
    let said = rig.say(STREAM, "").await;
    samples.add("not-verified", said);

    // The person has no recovery key.
    let said = rig.say(STREAM, &answer(1, Value::Null, "")).await;
    samples.add("no-key", said);
    fs::write(rig.root.join("unsure"), "").unwrap();
    let said = rig.say(STREAM, "").await;
    samples.add("cannot-tell", said);
    fs::remove_file(rig.root.join("unsure")).unwrap();
    fs::write(rig.root.join("locked"), "").unwrap();
    let said = rig.say(STREAM, "").await;
    samples.add("store-locked", said);
    fs::remove_file(rig.root.join("locked")).unwrap();
    rig.asked();
    rig.never_started();

    let wrong = WORDS.replace("twelve", "eleven");
    let input = [
        answer(1, json!("recovery_key"), &wrong),
        answer(2, json!("recovery_key"), WORDS),
    ];
    let said = rig.say(STREAM, &input.concat()).await;
    assert!(!said.out.contains("eleven") && !said.err.contains("eleven"));
    assert_eq!(rig.asked(), [CHECK, RECOVER, RECOVER, CHECK]);
    samples.add("recovery-key", said);
    let said = rig.say("--json machine", "").await;
    samples.add("status-counts", said);

    let rig = Rig::held(true).await;
    let said = rig.say("--json machine", "").await;
    samples.add("status-replaced", said);
    fs::write(rig.root.join("opens"), "").unwrap();
    // The first answer to "Verify it's you" is a no.
    rig.say("machine use-again", "").await;
    let said = rig
        .say(
            "machine use-again --json --stream --from replaced --replaced-at 2000",
            "",
        )
        .await;
    samples.add("use-again", said);
    samples.add("status-needs-sign-in", rig.say("--json machine", "").await);
    samples.add(
        "use-again-resumed",
        rig.say("machine use-again --json --stream", "").await,
    );
    samples.check();
}

#[derive(Default)]
struct Samples(std::collections::BTreeMap<String, String>);

impl Samples {
    fn add(&mut self, name: &str, said: Said) {
        assert_eq!(said.err, "", "{name}");
        if let Ok(mut status) = serde_json::from_str::<Value>(&said.out) {
            assert_eq!(said.code, 0);
            settle_times(&mut status);
            self.0
                .insert(format!("{name}.json"), format!("{:#}\n", sorted(status)));
            return;
        }
        let mut lines: Vec<Value> = said
            .out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // Which modules a look finds depends on time. The last look doesn't.
        let last = lines.iter().rposition(|line| line["type"] == "progress");
        let mut index = 0;
        lines.retain(|line| {
            index += 1;
            line["type"] != "progress" || Some(index - 1) == last
        });
        let mut text = String::new();
        for (index, line) in lines.iter_mut().enumerate() {
            line["seq"] = json!(index + 1);
            if line["version"].is_string() {
                line["version"] = json!("0.25.53");
            }
            settle_times(line);
            text += &format!("{}\n", sorted(line.clone()));
        }
        assert_eq!(lines.last().unwrap()["exit_code"], said.code, "{text}");
        self.0.insert(format!("{name}.jsonl"), text);
    }

    fn check(self) {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-machine-v1");
        for (name, text) in self.0 {
            let path = folder.join(&name);
            if std::env::var_os("UPDATE_GOLDEN").is_some() {
                fs::create_dir_all(&folder).unwrap();
                fs::write(path, text).unwrap();
            } else {
                let saved = fs::read_to_string(path).unwrap_or_default();
                assert_eq!(text, saved, "{name}");
            }
        }
    }
}

fn settle_times(value: &mut Value) {
    const NOW: u64 = 1_798_391_000_000;
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                let time = matches!(&**name, "at_ms" | "counts_since_ms" | "counts_again_ms");
                match value.as_u64() {
                    // The fixture's own times stay.
                    Some(at) if time && at > 2_000 => *value = json!(NOW),
                    _ => settle_times(value),
                }
            }
        }
        Value::Array(rows) => rows.iter_mut().for_each(settle_times),
        _ => {}
    }
}
