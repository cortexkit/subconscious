use super::*;

use std::sync::{Arc, Mutex};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::process::Command;

const TEST_CHILD: &str = "CK_TEST_UNSTAMPED_ORIGIN_CHILD";

fn eligible_for_origin(
    module: &str,
    script: bool,
    program: Option<&CapturedProgram>,
    command: &Command,
) -> bool {
    #[cfg(windows)]
    let environment = subc_os::windows_spawn::Environment::from_entries(
        std::env::vars_os(),
        command.as_std().get_envs(),
    )
    .unwrap();
    #[cfg(windows)]
    let names = loader_variables(&environment);
    #[cfg(not(windows))]
    let names = loader_variables(command);
    super::eligible_for_origin(module, script, program, names)
}

pub(crate) fn release_test_sandbox(test: &str) -> Option<PathBuf> {
    release_test_sandbox_with_env(test, &[])
}

fn release_test_sandbox_with_env(test: &str, env: &[(&str, &str)]) -> Option<PathBuf> {
    current_target()?;
    if let Some(root) = std::env::var_os(TEST_CHILD) {
        return Some(root.into());
    }
    let root = ScratchDir::new("unstamped-release-index");
    let key = STANDARD.encode(signing_key().verifying_key().to_bytes());
    // Isolate both the test verifier key and the inherited loader environment.
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    for (name, _) in std::env::vars_os().filter(|(name, _)| loader_name(name)) {
        child.env_remove(name);
    }
    let test = test.strip_prefix("subc_daemon::").unwrap();
    let output = child
        .args(["--exact", test, "--include-ignored", "--nocapture"])
        .env(TEST_CHILD, &*root)
        .env("CK_TEST_RELEASE_INDEX_PUBKEY", key)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("LOCALAPPDATA", root.join("windows-data"))
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child did not pass {test}: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    print!("{stdout}");
    None
}

pub(crate) fn watch_evidence_reads(hook: impl Fn(&Path) + Send + Sync + 'static) {
    assert!(EVIDENCE_READ_HOOK
        .lock()
        .unwrap()
        .replace(Arc::new(hook))
        .is_none());
}

pub(crate) fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[17; 32])
}

pub(crate) fn write_generation(
    root: &Path,
    components: &Value,
    signed: bool,
) -> (PathBuf, [u8; 32]) {
    let index = serde_json::to_vec(&json!({
        "schema": 1,
        "channel": "alpha",
        "generated_at_ms": 1,
        "components": components,
    }))
    .unwrap();
    let signature = if signed {
        STANDARD.encode(signing_key().sign(&index).to_bytes())
    } else {
        STANDARD.encode([0; 64])
    };
    let generation = kept::stage_generation(root, &index, &signature).unwrap();
    (generation, kept::pair_digest(&index, signature.as_bytes()))
}

pub(crate) fn publish(root: &Path, components: &Value, signed: bool) -> (PathBuf, [u8; 32]) {
    let (generation, digest) = write_generation(root, components, signed);
    let pointer = kept::current_path(root);
    if std::fs::symlink_metadata(&pointer).is_ok() {
        std::fs::remove_file(&pointer).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&generation, pointer).unwrap();
    #[cfg(windows)]
    std::fs::write(pointer, generation.to_str().unwrap()).unwrap();
    (generation, digest)
}

pub(crate) fn component(version: Value, binary: &str, digest: &str) -> Value {
    json!({
        "release": "v1",
        "version": version,
        "assets": {
            (current_target().unwrap()): {
                (binary): {
                    "url": "https://example.invalid/module",
                    "sha256": digest,
                    "executable_sha256": digest
                }
            }
        }
    })
}

fn program(root: &Path, name: &str) -> (CapturedProgram, String) {
    let name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.into()
    };
    let path = root.join(name);
    let bytes = b"program bytes";
    std::fs::write(&path, bytes).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let identity = subc_os::retained_file_identity(&file).unwrap();
    (
        CapturedProgram::read(&path, &path, &file, identity).unwrap(),
        format!("{:x}", Sha256::digest(bytes)),
    )
}

#[test]
fn release_derivation_current_match_uses_target_filename_and_executable_hash() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::release_derivation_current_match_uses_target_filename_and_executable_hash"
    )) else {
        return;
    };
    let (program, digest) = program(&sandbox, "ck-widget");
    let root = sandbox.join("index");
    let target = current_target().unwrap();
    let matching = component(json!("1.10.0"), "ck-widget", &digest);
    let (generation, pair_sha256) = publish(&root, &json!({ "widget": matching }), true);
    let evidence = derive_release(&root, &program).expect("signed exact match");
    assert_eq!(evidence.matched.component, "widget");
    assert_eq!(evidence.matched.binary, "ck-widget");
    assert_eq!(evidence.matched.version, Some(Version::new(1, 10, 0)));
    assert_eq!(evidence.current_generation, generation);
    assert_eq!(evidence.current_pair_sha256, pair_sha256);

    let mut without_digest = matching.clone();
    without_digest["assets"][target]["ck-widget"]
        .as_object_mut()
        .unwrap()
        .remove("executable_sha256");
    let mut wrong_target = matching.clone();
    wrong_target["assets"] = json!({ "other-target": wrong_target["assets"][target] });
    for (name, entry) in [
        ("digest-absent", without_digest),
        (
            "wrong-hash",
            component(json!("1.10.0"), "ck-widget", "wrong"),
        ),
        (
            "wrong-name",
            component(json!("1.10.0"), "ck-widget-alias", &digest),
        ),
        ("wrong-target", wrong_target),
    ] {
        let root = sandbox.join(name);
        publish(&root, &json!({ "widget": entry }), true);
        assert_eq!(derive_release(&root, &program), None, "{name}");
    }
    assert_eq!(
        derive_release(&sandbox.join("no-kept-index"), &program),
        None
    );
}

#[test]
fn release_derivation_invalid_or_ambiguous_current_never_opens_history() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::release_derivation_invalid_or_ambiguous_current_never_opens_history"
    )) else {
        return;
    };
    let (program, digest) = program(&sandbox, "ck-widget");
    let matching = component(json!("1.0.0"), "ck-widget", &digest);
    let opened = Arc::new(Mutex::new(Vec::new()));
    let seen = opened.clone();
    watch_evidence_reads(move |path| seen.lock().unwrap().push(path.to_owned()));
    let mut null_floor = matching.clone();
    null_floor["min_version"] = Value::Null;
    for (name, components, signed) in [
        ("bad-signature", json!({ "widget": matching }), false),
        ("null-floor", json!({ "widget": null_floor }), true),
        (
            "ambiguous-current",
            json!({ "widget": matching, "other": matching }),
            true,
        ),
    ] {
        let root = sandbox.join(name);
        write_generation(&root, &json!({ "widget": matching }), true);
        publish(&root, &components, signed);
        opened.lock().unwrap().clear();
        assert_eq!(derive_release(&root, &program), None, "{name}");
        assert_eq!(
            *opened.lock().unwrap(),
            [kept::current_path(&root)],
            "{name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn release_derivation_transient_current_failure_never_opens_history() {
    use std::os::unix::fs::PermissionsExt;

    // Root can read the pair even when its permissions deny ordinary users.
    if rustix::process::geteuid().is_root() {
        return;
    }
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::release_derivation_transient_current_failure_never_opens_history"
    )) else {
        return;
    };
    let (program, digest) = program(&sandbox, "ck-widget");
    let root = sandbox.join("index");
    let matching = component(json!("1.0.0"), "ck-widget", &digest);
    write_generation(&root, &json!({"widget": matching}), true);
    let (generation, _) = publish(&root, &json!({"widget": matching}), true);
    let signature = root.join(generation).join("index.json.sig");
    let permissions = std::fs::metadata(&signature).unwrap().permissions();
    std::fs::set_permissions(&signature, std::fs::Permissions::from_mode(0o000)).unwrap();
    let opened = Arc::new(Mutex::new(Vec::new()));
    let seen = opened.clone();
    watch_evidence_reads(move |path| seen.lock().unwrap().push(path.to_owned()));
    let derived = derive_release(&root, &program);
    let paths = opened.lock().unwrap().clone();
    let (_, current) = read_current(&root);
    std::fs::set_permissions(signature, permissions).unwrap();

    assert!(
        matches!(current, Err(ReadError::Transient(error)) if error.kind() == std::io::ErrorKind::PermissionDenied)
    );
    assert_eq!(derived, None);
    assert_eq!(paths, [kept::current_path(&root)]);
}

#[test]
fn release_derivation_history_requires_agreement_and_skips_failed_pairs() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::release_derivation_history_requires_agreement_and_skips_failed_pairs"
    )) else {
        return;
    };
    let (program, digest) = program(&sandbox, "ck-widget");
    let matching = component(json!("1.0.0"), "ck-widget", &digest);
    let current = component(json!("2.0.0"), "ck-widget", "different");
    for (name, candidate, signed, accepted) in [
        ("same", json!({ "widget": matching }), true, true),
        (
            "unsigned-conflict",
            json!({ "other": matching }),
            false,
            true,
        ),
        (
            "different-component",
            json!({ "other": matching }),
            true,
            false,
        ),
        (
            "different-version",
            json!({ "widget": component(json!("1.1.0"), "ck-widget", &digest) }),
            true,
            false,
        ),
        (
            "ambiguous-history",
            json!({ "widget": matching, "other": matching }),
            true,
            false,
        ),
        (
            "train-only-history",
            json!({ "widget": component(Value::Null, "ck-widget", &digest) }),
            true,
            false,
        ),
    ] {
        let root = sandbox.join(name);
        write_generation(&root, &json!({ "widget": matching }), true);
        write_generation(&root, &candidate, signed);
        let (generation, digest) = publish(&root, &json!({ "widget": current }), true);
        let found = derive_release(&root, &program);
        assert_eq!(found.is_some(), accepted, "{name}");
        if let Some(found) = found {
            assert_eq!(found.current_generation, generation);
            assert_eq!(found.current_pair_sha256, digest);
            assert_eq!(found.matched.version, Some(Version::new(1, 0, 0)));
        }
    }

    let root = sandbox.join("no-verified-history");
    let (invalid, _) = write_generation(&root, &json!({ "widget": matching }), true);
    std::fs::rename(root.join(invalid), root.join("not-a-generation")).unwrap();
    let (unsigned, _) = write_generation(&root, &json!({ "widget": matching }), false);
    publish(&root, &json!({ "widget": current }), true);
    let read = Arc::new(Mutex::new(Vec::new()));
    let seen = read.clone();
    watch_evidence_reads(move |path| seen.lock().unwrap().push(path.to_owned()));
    assert_eq!(derive_release(&root, &program), None);
    assert_eq!(
        *read.lock().unwrap(),
        [kept::current_path(&root), root.join(unsigned)]
    );
}

/// Our lists give some components no version. Then nothing says which of two
/// files is newer, but the one that the newest list names can't be old.
#[test]
fn a_program_without_a_version_is_a_release_while_the_newest_list_names_it() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::a_program_without_a_version_is_a_release_while_the_newest_list_names_it"
    )) else {
        return;
    };
    let (program, digest) = program(&sandbox, "ck-widget");
    let matcher = ReleaseMatcher::for_program(&program).unwrap();
    let root = sandbox.join("index");
    let without_version = component(Value::Null, "ck-widget", &digest);
    publish(&root, &json!({ "widget": without_version }), true);
    let evidence = derive_release(&root, &program).unwrap();
    assert_eq!(evidence.matched.version, None);
    assert_eq!(evidence.matched.name(), "widget");
    let still = |components: Value| {
        publish(&root, &components, true);
        let current = read_current(&root).1.unwrap();
        matcher.still_qualifies(&current.index, &evidence.matched)
    };
    assert!(still(json!({ "widget": without_version })));
    let mut below_floor = component(json!("1.0.0"), "ck-widget", &digest);
    assert!(
        still(json!({ "widget": below_floor })),
        "the list began to give it a version"
    );
    below_floor["min_version"] = json!("1.1.0");
    assert!(!still(json!({ "widget": below_floor })));
    assert!(!still(json!({ "other": without_version })));
    assert!(!still(
        json!({ "widget": component(Value::Null, "ck-widget", "different") })
    ));
    // Only an older list names the file now.
    assert_eq!(derive_release(&root, &program), None);
}

#[test]
fn release_derivation_rejects_withheld_history_above_current_version() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::release_derivation_rejects_withheld_history_above_current_version"
    )) else {
        return;
    };
    let (program, digest) = program(&sandbox, "ck-widget");
    let root = sandbox.join("withheld");
    write_generation(
        &root,
        &json!({ "widget": component(json!("2.0.0"), "ck-widget", &digest) }),
        true,
    );
    publish(
        &root,
        &json!({ "widget": component(json!("1.9.0"), "ck-widget", "different") }),
        true,
    );
    assert_eq!(
        derive_release(&root, &program),
        None,
        "withheld release must not qualify through history"
    );
}

#[test]
fn release_derivation_checks_versions_by_semver_precedence() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::release_derivation_checks_versions_by_semver_precedence"
    )) else {
        return;
    };
    let (program, digest) = program(&sandbox, "ck-widget");
    for (name, version, listed, floor, accepted) in [
        (
            "at-floor",
            json!("1.0.0"),
            json!("1.0.0"),
            Some("1.0.0"),
            true,
        ),
        (
            "numeric",
            json!("1.10.0"),
            json!("1.11.0"),
            Some("1.9.0"),
            true,
        ),
        (
            "prerelease",
            json!("1.0.0-rc.1"),
            json!("1.0.0"),
            Some("1.0.0"),
            false,
        ),
        (
            "build-metadata",
            json!("1.0.0+z"),
            json!("1.0.0+a"),
            Some("1.0.0+zz"),
            true,
        ),
        (
            "malformed-floor",
            json!("1.0.0"),
            json!("1.1.0"),
            Some("latest"),
            false,
        ),
        ("malformed-match", json!("v1"), json!("1.1.0"), None, false),
        ("malformed-listed", json!("1.0.0"), json!("v1"), None, false),
        ("train-match", Value::Null, json!("1.1.0"), None, false),
        ("train-listed", json!("1.0.0"), Value::Null, None, false),
    ] {
        let root = sandbox.join(name);
        let mut current = component(listed, "ck-widget", "different");
        if let Some(floor) = floor {
            current["min_version"] = json!(floor);
        }
        write_generation(
            &root,
            &json!({ "widget": component(version, "ck-widget", &digest) }),
            true,
        );
        publish(&root, &json!({ "widget": current }), true);
        assert_eq!(
            derive_release(&root, &program).is_some(),
            accepted,
            "{name}"
        );
    }

    let root = sandbox.join("missing-component");
    write_generation(
        &root,
        &json!({ "widget": component(json!("1.0.0"), "ck-widget", &digest) }),
        true,
    );
    publish(&root, &json!({}), true);
    assert_eq!(derive_release(&root, &program), None);
}

#[test]
fn release_derivation_excludes_code_hosts_and_script_registrations() {
    let root = ScratchDir::new("unstamped-code-hosts");
    let (mut program, _) = program(&root, "ck-widget");
    let mut command = Command::new(&program.path);
    for (name, _) in std::env::vars_os().filter(|(name, _)| loader_name(name)) {
        command.env_remove(name);
    }
    assert!(eligible_for_origin(
        "widget",
        false,
        Some(&program),
        &command
    ));
    assert!(!eligible_for_origin(
        "widget",
        true,
        Some(&program),
        &command
    ));
    assert!(!eligible_for_origin("widget", false, None, &command));
    for name in [
        "ck-script-runner-bun",
        "ck-script-runner-python",
        "ck-subc-mcp",
    ] {
        let filename = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.into()
        };
        program.resolved.set_file_name(&filename);
        assert!(
            !eligible_for_origin("widget", false, Some(&program), &command),
            "{filename}"
        );
        program
            .resolved
            .set_file_name(filename.to_ascii_uppercase());
        assert_eq!(
            eligible_for_origin("widget", false, Some(&program), &command),
            !cfg!(any(windows, target_os = "macos")),
            "uppercase {filename}"
        );
    }
}

#[test]
fn release_derivation_loader_check_uses_effective_names_and_warns_once() {
    let Some(sandbox) = release_test_sandbox_with_env(
        concat!(
            module_path!(),
            "::release_derivation_loader_check_uses_effective_names_and_warns_once"
        ),
        &[("LD_AUDIT", "")],
    ) else {
        return;
    };
    let (program, _) = program(&sandbox, "ck-widget");
    let mut command = Command::new(&program.path);
    assert!(
        !eligible_for_origin("widget", false, Some(&program), &command),
        "empty inherited loader variable"
    );
    command.env_remove("LD_AUDIT");
    assert!(
        eligible_for_origin("widget", false, Some(&program), &command),
        "removed loader variable"
    );
    #[cfg(windows)]
    {
        command.env("ld_audit", "replacement");
        assert!(
            !eligible_for_origin("widget", false, Some(&program), &command),
            "replacing an inherited Windows key preserves its uppercase spelling"
        );
        command.env_remove("ld_audit");
        assert!(eligible_for_origin(
            "widget",
            false,
            Some(&program),
            &command
        ));
    }
    command.env("LD_PRELOAD", "");
    command.env("LD_LIBRARY_PATH", "secret-library-path");
    command.env("DYLD_FUTURE_LOADER_VARIABLE", "secret-dyld-path");
    command.env("dyld_lowercase", "lowercase-is-not-a-loader");

    let events = crate::test_logs::capture("subc_daemon::program_origin::unstamped", || {
        assert!(!eligible_for_origin(
            "widget",
            false,
            Some(&program),
            &command
        ));
    });
    assert_eq!(events.len(), 1);
    let (level, fields) = &events[0];
    assert_eq!(*level, tracing::Level::WARN);
    assert_eq!(
        fields["variables"],
        r#"{"DYLD_FUTURE_LOADER_VARIABLE", "LD_LIBRARY_PATH", "LD_PRELOAD"}"#
    );
    assert!(!fields.values().any(|value| value.contains("secret")));
}
