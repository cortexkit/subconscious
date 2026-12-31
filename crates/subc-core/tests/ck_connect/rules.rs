use std::os::unix::fs::PermissionsExt;

use super::{fs, json, json_reply, Path, Rig, Value, BEFORE};

const PROJECT_FILE: &str = "pj-0000000000000101";
const PERSON_PROJECT: &str = "pj-0000000000000102";
const GUIDANCE: &str = "Keep this profile's guidance.";
const LEGACY_KEY: &str = "synthetic-search-key-for-connect-tests";

const VAULT: &str = r#"#!/bin/sh
set -eu
case "$1" in
  list)
    [ "$#" = 2 ] && [ "$2" = --json ] || exit 3
    if [ -f "$HOME/vault-id" ]; then
      printf '{"v":1,"credentials":[{"id":"%s"}]}\n' "$(/bin/cat "$HOME/vault-id")"
    else
      printf '{"v":1,"credentials":[]}\n'
    fi
    ;;
  put)
    [ "$#" = 6 ] && [ "$2" = --id ] && [ "$4" = --payload-file ] &&
      [ "$5" = - ] && [ "$6" = --this-computer-only ] || exit 3
    [ "$(/bin/cat)" = 'synthetic-search-key-for-connect-tests' ] || exit 4
    printf '%s\n' "$3" >> "$HOME/vault-puts"
    if [ ! -f "$HOME/vault-id" ]; then
      printf '%s\n' "$3" > "$HOME/vault-id"
      if [ -f "$HOME/stop-after-first-put" ]; then
        # Stop just this fixture's caller, after the vault accepted its key.
        kill -KILL "$PPID"
      fi
    fi
    ;;
  *) exit 5 ;;
esac
"#;

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}

fn read_jsonc(path: &Path) -> Value {
    let text =
        fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&subc_jsonc::jsonc_to_json(&text).unwrap()).unwrap()
}

fn rig_with_settings(before: Value, ready: Value, modules: &[&str]) -> Rig {
    let rig = Rig::start("", "");
    let root = rig.root.path();
    write_json(&root.join("settings-before.json"), &before);
    write_json(&root.join("settings-ready.json"), &ready);
    write_json(&root.join("settings-modules.json"), &json!(modules));
    rig
}

pub(super) fn fixture_modules(root: &Path) -> Option<Vec<String>> {
    let contents = fs::read(root.join("settings-modules.json")).ok()?;
    Some(serde_json::from_slice(&contents).unwrap())
}

pub(super) fn fixture_report(root: &Path, ready: bool) -> Value {
    let name = if ready {
        "settings-ready.json"
    } else {
        "settings-before.json"
    };
    match fs::read(root.join(name)) {
        Ok(contents) => serde_json::from_slice(&contents).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({"report":null}),
        Err(error) => panic!("{name}: {error}"),
    }
}

fn base_report() -> Value {
    json!({"report":{"settings":{},"choices":{"apps":[],"projects":[]},"nightly":[]}})
}

#[test]
fn cpu_only_connect_downloads_just_the_embedding_and_uses_local_search() {
    let mut report = base_report();
    report["report"]["lost"] = json!(["local_embedding"]);
    let rig = rig_with_settings(
        report.clone(),
        report,
        &["aft", "magic-context", "striatum"],
    );
    let root = rig.root.path();
    write_json(
        &root.join("pi/settings.json"),
        &json!({"packages":["npm:@cortexkit/pi-magic-context", "npm:@cortexkit/aft-pi"]}),
    );
    write_json(
        &root.join("cortexkit/aft.jsonc"),
        &json!({"semantic":{"backend":"fastembed", "model":"small", "batch_size":32}}),
    );
    write_json(
        &root.join("processor-catalog.json"),
        &json!({"models":[{
            "id":"bekko-embedding-a25m", "default_for_task":"embed", "task":"embed",
            "download_bytes":170_000_000, "install_state":"not_installed",
            "backends":[{"backend":"cpu", "runnable":true}]
        }]}),
    );

    let output = rig.ck(&["pi", "--yes"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(root.join("processor-download")).unwrap(),
        "bekko-embedding-a25m"
    );
    let aft = read_jsonc(&root.join("cortexkit/aft.jsonc"));
    assert_eq!(aft["semantic"], json!({"batch_size":32}));
    let context = read_jsonc(&root.join("cortexkit/magic-context.module.jsonc"));
    assert_eq!(context, json!({}));
}

#[test]
fn yes_imports_the_persons_project_models_but_not_project_file_models() {
    let before = base_report();
    let mut ready = before.clone();
    let row = |id, source, model| {
        json!({
            "app":"pi", "project_id":id, "set_by":source,
            "choices":[{"consumer":"magic-context.summary","order":[{"model":model}]}],
        })
    };
    ready["report"]["choices"]["projects"] = json!([
        row(PROJECT_FILE, "project_file", "example/from-project-file"),
        row(PERSON_PROJECT, "person", "example/chosen-by-person"),
    ]);
    ready["projects"] = json!([
        {"project_id":PROJECT_FILE,"folders":["/synthetic/shared-project"]},
        {"project_id":PERSON_PROJECT,"folders":["/synthetic/personal-project"]},
    ]);
    let rig = rig_with_settings(before, ready, &["striatum", "magic-context"]);
    let routing = rig.root.path().join("cortexkit/striatum.jsonc");
    let refused = rig.ck(&["pi"]);
    assert_eq!(json_reply(&refused)["code"], "connect_requires_yes");
    assert!(!routing.exists());

    let out = rig.ck(&["pi", "--yes"]);
    assert!(out.status.success(), "{out:?}");
    let config = read_jsonc(&routing);
    assert_eq!(config["personal_models"][0]["profile_id"], "pi-profile");
    assert_eq!(
        config["personal_models"][0]["projects"],
        json!([{
            "project_id":PERSON_PROJECT,
            "choices":[{"consumer":"magic-context.summary","order":[{"model":"example/chosen-by-person"}]}],
        }]),
        "an unattended move cannot accept choices made in a project file"
    );
    assert_eq!(
        json_reply(&out)["projects_left"],
        json!(["/synthetic/shared-project"])
    );
}

#[test]
fn a_profile_keeps_its_own_guidance_when_other_settings_are_migrated() {
    let mut report = base_report();
    report["report"]["plugin"] =
        json!({"guidance":"The old plugin's guidance.","background_extensions":true});
    let rig = rig_with_settings(
        report.clone(),
        report,
        &["striatum", "magic-context", "thalamus-harness"],
    );
    let harness = rig.root.path().join("cortexkit/thalamus-harness.jsonc");
    write_json(
        &harness,
        &json!({"personal_apps":{"pi-profile":{"guidance":GUIDANCE}}}),
    );
    let out = rig.ck(&["pi", "--yes"]);
    assert!(out.status.success(), "{out:?}");
    let doc = read_jsonc(&harness);
    assert_eq!(
        doc["personal_apps"]["pi-profile"]["background_extensions"],
        true
    );
    assert_eq!(
        doc["personal_apps"]["pi-profile"]["guidance"], GUIDANCE,
        "the migration replaced the profile's own guidance"
    );
}

#[test]
fn a_late_reply_stays_on_the_retired_socket() {
    let rig = Rig::start("app_move.look_again", "late_reply");
    let out = rig.ck(&["pi", "--yes"]);
    // Whether the look was taken is unknown, so the way back has to ask anew.
    assert!(!out.status.success(), "{out:?}");
    assert!(
        rig.root.path().join("late-reply-sent").exists(),
        "the late reply never came into play"
    );
    assert!(
        !rig.root.path().join("reused-expired-socket").exists(),
        "the next request reused a socket with an outstanding reply"
    );
}

fn rig_with_legacy_key(stop_in_put: bool) -> Rig {
    let mut report = base_report();
    report["report"]["settings"] = json!({"embedding":{"backend":"openai_compatible"}});
    report["report"]["keys"] = json!(["embedding"]);
    let mut rig = rig_with_settings(report.clone(), report, &["striatum", "magic-context"]);
    let root = rig.root.path();
    let original = root.join("cortexkit/magic-context.jsonc");
    write_json(
        &original,
        &json!({"embedding":{"backend":"openai_compatible","api_key":LEGACY_KEY}}),
    );
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let ck = bin.join("ck-under-test");
    if fs::hard_link(&rig.ck_program, &ck).is_err() {
        fs::copy(&rig.ck_program, &ck).unwrap();
    }
    rig.ck_program = ck;
    let vault = bin.join("ck-auth");
    fs::write(&vault, VAULT).unwrap();
    fs::set_permissions(&vault, fs::Permissions::from_mode(0o700)).unwrap();
    if stop_in_put {
        fs::write(root.join("stop-after-first-put"), b"").unwrap();
    }
    rig
}

#[test]
fn resuming_after_a_crash_inside_put_reuses_the_committed_vault_id() {
    use std::os::unix::process::ExitStatusExt;

    let rig = rig_with_legacy_key(true);
    let root = rig.root.path();
    let interrupted = rig.ck(&["pi", "--yes"]);
    assert_eq!(interrupted.status.signal(), Some(9), "{interrupted:?}");
    assert_eq!(rig.settings(), BEFORE);
    let id = fs::read_to_string(root.join("vault-id"))
        .expect("the vault accepted the key before the crash");
    assert!(id.starts_with("apikey:code-search-"));
    let first_move = rig.journal()["active"]["id"].clone();
    let resumed = rig.ck(&["pi", "--yes"]);
    assert!(resumed.status.success(), "{resumed:?}");
    assert_eq!(rig.journal()["completed"][0]["id"], first_move);
    assert_eq!(
        fs::read_to_string(root.join("vault-puts")).unwrap(),
        id,
        "the second connect must adopt the key the interrupted put already committed"
    );
    let alternate = read_jsonc(&root.join("cortexkit/magic-context.module.jsonc"));
    assert_eq!(
        alternate["embedding"]["api_key"],
        json!({"vault":id.trim_end()})
    );
}

#[test]
fn the_result_names_the_old_context_file_that_still_holds_the_key() {
    for json in [true, false] {
        let rig = rig_with_legacy_key(false);
        let root = rig.root.path();
        let original = root.join("cortexkit/magic-context.jsonc");
        let old_contents = fs::read(&original).unwrap();
        let output = rig.ck_with_output(&["pi", "--yes"], json);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fs::read(&original).unwrap(), old_contents);
        let id = fs::read_to_string(root.join("vault-id")).unwrap();
        let alternate = read_jsonc(&root.join("cortexkit/magic-context.module.jsonc"));
        assert_eq!(
            alternate["embedding"]["api_key"],
            json!({"vault":id.trim_end()})
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stdout.contains(LEGACY_KEY) && !stderr.contains(LEGACY_KEY));
        if json {
            assert_eq!(
                json_reply(&output)["key_left_in"],
                json!(original),
                "the result did not name the legacy file retaining the key"
            );
        } else {
            assert!(
                stderr.contains(&format!(
                    "It also still stands in {}, where the old plugin kept it.",
                    original.display()
                )),
                "{stderr}"
            );
        }
    }
}
