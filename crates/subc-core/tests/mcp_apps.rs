use cortexkit_test_support::ScratchDir;
use std::fs;
#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use subc_core::mcp_apps::app_dir;
use subc_core::mcp_apps::{
    app_groups_disabled, change,
    groups::{self, Group},
    ChangeError,
};

const CLAUDE_FILE: &str = "{\n  // keep this comment\n  \"permissions\": {\n    \"deny\": [\n      \"Edit\" // already here\n    ]\n  },\n  \"other\": true\n}\n";

#[tokio::test]
async fn mcp_replace_and_give_back_keep_comments_and_the_original_deny() {
    let root = ScratchDir::new("mcp-app-replace");
    let path = root.join("settings.json");
    let receipts = root.join("receipts");
    let claude = groups::for_harness("claude-code").unwrap();
    let files = [Group::Files].into();
    fs::write(&path, CLAUDE_FILE).unwrap();

    change(claude, &path, &receipts, &files, true, || async {
        assert_eq!(fs::read_to_string(&path).unwrap(), CLAUDE_FILE);
        Ok::<_, ()>(())
    })
    .await
    .unwrap();
    assert_eq!(app_groups_disabled(claude, &path).unwrap(), files);
    let stored = fs::read_to_string(&path).unwrap();
    assert!(stored.contains("// keep this comment"));
    assert!(stored.contains("\"Edit\", // already here"));

    change(claude, &path, &receipts, &files, false, || async {
        assert!(app_groups_disabled(claude, &path).unwrap().is_empty());
        Ok::<_, ()>(())
    })
    .await
    .unwrap();
    let stored = fs::read_to_string(&path).unwrap();
    assert!(stored.contains("\"Edit\" // already here"));
    assert!(stored.contains("\"other\": true"));
    assert!(!stored.contains("\"NotebookEdit\""));
}

#[tokio::test]
async fn mcp_failed_second_half_does_not_overwrite_an_app_edit_and_can_be_retried() {
    let root = ScratchDir::new("mcp-app-conflict");
    let path = root.join("settings.json");
    let receipts = root.join("receipts");
    let claude = groups::for_harness("claude-code").unwrap();
    let files = [Group::Files].into();
    fs::write(&path, CLAUDE_FILE).unwrap();
    let edited = "{\"other\": 42}";
    let outcome = change(claude, &path, &receipts, &files, true, || async {
        fs::write(&path, edited).unwrap();
        Ok::<_, ()>(())
    })
    .await;
    assert!(matches!(outcome, Err(ChangeError::AppAfterSettings(_))));
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    change(claude, &path, &receipts, &files, true, || async {
        Ok::<_, ()>(())
    })
    .await
    .unwrap();
    assert_eq!(app_groups_disabled(claude, &path).unwrap(), files);
}

#[tokio::test]
async fn mcp_settings_failure_preserves_the_app_file_on_replace_and_restores_tools_on_give_back() {
    let root = ScratchDir::new("mcp-approval");
    let path = root.join("settings.json");
    let receipts = root.join("receipts");
    let claude = groups::for_harness("claude-code").unwrap();
    let files = [Group::Files].into();
    let failed = change(claude, &path, &receipts, &files, true, || async {
        Err("declined")
    })
    .await;
    assert!(matches!(failed, Err(ChangeError::Settings("declined"))));
    assert!(!path.exists());

    change(claude, &path, &receipts, &files, true, || async {
        Ok::<_, ()>(())
    })
    .await
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let failed = change(claude, &path, &receipts, &files, false, || async {
        Err("declined")
    })
    .await;
    assert!(matches!(
        failed,
        Err(ChangeError::SettingsAfterApp("declined"))
    ));
    assert!(app_groups_disabled(claude, &path).unwrap().is_empty());
    change(claude, &path, &receipts, &files, false, || async {
        Ok::<_, ()>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn mcp_app_parse_failure_precedes_changes_to_cortexkit_settings() {
    let root = ScratchDir::new("mcp-app-invalid");
    let path = root.join("settings.json");
    let bad = "{\"permissions\":{\"deny\":true}}";
    fs::write(&path, bad).unwrap();
    let result = change(
        groups::for_harness("claude-code").unwrap(),
        &path,
        &root.join("receipts"),
        &[Group::Files].into(),
        true,
        || async {
            panic!("the service should not be asked to change settings");
            #[allow(unreachable_code)]
            Ok::<_, ()>(())
        },
    )
    .await;
    assert!(matches!(result, Err(ChangeError::App(_))));
    assert_eq!(fs::read_to_string(&path).unwrap(), bad);
}

#[tokio::test]
async fn mcp_codex_round_trip_keeps_toml_comments_and_a_persons_shell_choice() {
    let root = ScratchDir::new("mcp-codex-toml");
    let path = root.join("config.toml");
    let receipts = root.join("receipts");
    let codex = groups::for_harness("codex").unwrap();
    let groups = [Group::Commands, Group::Search].into();
    for (before, after) in [("true", "false"), ("false", "false")] {
        let content = |value| {
            format!("# personal settings\n[features]\n  shell_tool  = {value} # keep\n\n[other]\nkey = 42\n")
        };
        fs::write(&path, content(before)).unwrap();
        change(codex, &path, &receipts, &groups, true, || async {
            Ok::<_, ()>(())
        })
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), content(after));
        change(codex, &path, &receipts, &groups, false, || async {
            Ok::<_, ()>(())
        })
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), content(before));
    }
}

#[cfg(windows)]
#[test]
fn mcp_windows_paths_respect_the_app_directory_overrides() {
    let home = Path::new(r"C:\Users\Me");
    assert_eq!(
        app_dir("claude-code", home, |_| None).unwrap(),
        home.join(".claude")
    );
    let path = PathBuf::from(r"C:\Other folder\Codex");
    assert_eq!(
        app_dir("codex", home, |name| (name == "CODEX_HOME")
            .then(|| path.clone().into_os_string()))
        .unwrap(),
        path
    );
}
