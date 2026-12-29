use super::*;

const NEW: &str = "\"/home/sam/Projekt Größe/bridge\"";
const AFT: &str = "@cortexkit/aft-opencode";

fn both() -> Parts {
    Parts {
        aft: true,
        magic_context: true,
        ..Parts::default()
    }
}

fn switch(text: &str, app: App) -> Switch {
    plan_switch(Some(text.as_bytes()), app, NEW, &both()).unwrap()
}

fn rollback_text(text: &str, record: &Record) -> String {
    match plan_back(Some(text.as_bytes()), record).unwrap().action {
        BackAction::Write(text) => text,
        BackAction::Unchanged => text.to_owned(),
        BackAction::Delete => panic!("expected a text rollback"),
    }
}

#[test]
fn settings_round_trip_and_expected_switch_table() {
    let rows = [
        (App::OpenCode, r#"{"plugin":["@cortexkit/aft-opencode"],"nested":{"plugins":["@cortexkit/aft-opencode"]},"plugins":["@cortexkit/aft-opencode@latest"]}"#,
            r#"{"plugin":["@cortexkit/aft-opencode"],"nested":{"plugins":["@cortexkit/aft-opencode"]},"plugins":["/home/sam/Projekt Größe/bridge"]}"#),
        (App::OpenCode, r#"{"plugins":[["npm:@cortexkit/aft-opencode@0.12.3",{}],"x","-opencode.tool.shell","-opencode.tool.patch"],"compaction":{"auto":false}}"#,
            r#"{"plugins":["/home/sam/Projekt Größe/bridge","x"],"compaction":{"auto":false}}"#),
        (App::Pi, r#"{"packages":[{"source":"npm:@cortexkit/aft-pi@next","extensions":["größer"]},"npm:@example/feature","npm:@cortexkit/aft-pi@0.2.0"]}"#,
            r#"{"packages":["/home/sam/Projekt Größe/bridge","npm:@example/feature"]}"#),
        (App::Pi, r#"{"packages":["file:///home/sam/Projekt%20Gr%C3%B6%C3%9Fe/%40cortexkit/pi-magic-context/",{"source":"C:\\sam\\@cortexkit\\aft-pi"},"./plugins/@example/other",],}"#,
            r#"{"packages":["/home/sam/Projekt Größe/bridge","./plugins/@example/other",],}"#),
        (App::OpenCode, "\u{feff}{\r\n\t// top\r\n\t\"plugins\": [\r\n\t\t\"keep\", // stays\r\n\t\t// separate\r\n\t\t{\"package\": \"../node_modules/@cortexkit/opencode-magic-context\", \"options\": {\"name\": \"Größe\"}}, // travels\r\n\t\t\"@cortexkit/aft-opencode\",\r\n\t],\r\n}\r\n",
            "\u{feff}{\r\n\t// top\r\n\t\"plugins\": [\r\n\t\t\"keep\", // stays\r\n\t\t// separate\r\n\t\t\"/home/sam/Projekt Größe/bridge\",\r\n\t],\r\n}\r\n"),
        (App::OpenCode, r#"{"plugins":[ ]}"#, r#"{"plugins":[ "/home/sam/Projekt Größe/bridge"]}"#),
        (App::OpenCode, "{}", r#"{"plugins": ["/home/sam/Projekt Größe/bridge"]}"#),
        (App::Pi, "", r#"{"packages": ["/home/sam/Projekt Größe/bridge"]}"#),
        (App::Pi, "\u{feff}// Größe", "\u{feff}// Größe\n{\"packages\": [\"/home/sam/Projekt Größe/bridge\"]}"),
        (App::Pi, "{\r\n\t\"theme\": \"hell\",\r\n}\r\n", "{\r\n\t\"theme\": \"hell\",\r\n\t\"packages\": [\"/home/sam/Projekt Größe/bridge\"],\r\n}\r\n"),
    ];
    for (app, before, expected) in rows {
        let switched = switch(before, app);
        assert_eq!(switched.text, expected, "switch for {before:?}");
        assert_eq!(rollback_text(&switched.text, &switched.record), before);
    }
}

#[test]
fn switch_and_back_preserve_generated_files() {
    for newline in ["\n", "\r\n"] {
        for indent in ["\t", "  "] {
            for trailing in ["", ","] {
                for flags in 0..64 {
                    let entries: Vec<_> = (0..6)
                        .map(|i| {
                            if flags & (1 << i) == 0 {
                                format!("\"keep-{i}-Größe\"")
                            } else {
                                format!("\"{AFT}@v{i}\"")
                            }
                        })
                        .collect();
                    let mut before = format!("\u{feff}{{{newline}{indent}\"plugins\": [{newline}");
                    for (i, entry) in entries.iter().enumerate() {
                        let comma = if i + 1 == entries.len() {
                            trailing
                        } else {
                            ","
                        };
                        before.push_str(&format!("{indent}{indent}// own line {i}{newline}{indent}{indent}{entry}{comma} // trailing {i}{newline}"));
                    }
                    before.push_str(&format!("{indent}]{newline}}}{newline}"));
                    let switched = switch(&before, App::OpenCode);
                    let values = Settings::read(Some(switched.text.as_bytes()), App::OpenCode)
                        .unwrap()
                        .entries;
                    assert_eq!(values.len(), 7 - (flags as u32).count_ones() as usize);
                    assert_eq!(rollback_text(&switched.text, &switched.record), before);
                }
            }
        }
    }
}

#[test]
fn rollback_restores_inline_comments_without_moving_standalone_comments() {
    let before = "{\n  \"plugins\": [\n    \"left\",\n    // separate\n    \"@cortexkit/aft-opencode\" /* Grün */, // inline\n    \"right\"\n  ]\n}\n";
    let switched = switch(before, App::OpenCode);
    assert!(!switched.text.contains("// inline"));
    assert!(!switched.text.contains("/* Grün */"));
    assert!(switched.text.contains("    // separate\n"));
    let edited = switched.text.replacen('{', "{\n  \"theme\": \"hell\",", 1);
    let back = rollback_text(&edited, &switched.record);
    assert!(back.contains("\"theme\": \"hell\""));
    assert!(back.contains(
        "    // separate\n    \"@cortexkit/aft-opencode\" /* Grün */, // inline\n    \"right\""
    ));
}

#[test]
fn switch_never_matches_similar_or_unknown_entries() {
    let before = r#"{"plugins":["@cortexkit/aft-opencode-extra","npm:@cortexkit/aft-opencode-extra@latest","file:///home/sam/@cortexkit/aft-opencode-extra","https://site.invalid/@cortexkit/aft-opencode",{"other":"@cortexkit/aft-opencode"},[false,"@cortexkit/aft-opencode"],{"source":"@cortexkit/aft-opencode","package":"other"},"@cortexkit/aft-opencode"]}"#;
    let switched = switch(before, App::OpenCode);
    assert_eq!(
        switched.text,
        r#"{"plugins":["@cortexkit/aft-opencode-extra","npm:@cortexkit/aft-opencode-extra@latest","file:///home/sam/@cortexkit/aft-opencode-extra","https://site.invalid/@cortexkit/aft-opencode",{"other":"@cortexkit/aft-opencode"},[false,"@cortexkit/aft-opencode"],{"source":"@cortexkit/aft-opencode","package":"other"},"/home/sam/Projekt Größe/bridge"]}"#
    );
}

#[test]
fn rollback_does_not_duplicate_a_package_already_present_or_already_restored() {
    let before = r#"{"plugins":["left","@cortexkit/aft-opencode@1","@cortexkit/aft-opencode@2","@cortexkit/opencode-magic-context@1","@cortexkit/opencode-magic-context@2","right"]}"#;
    let switched = switch(before, App::OpenCode);
    let edited = switched.text.replace(
        "\"right\"",
        "\"right\",{\"package\":\"npm:@cortexkit/aft-opencode@next\",\"options\":{\"keep\":true}}",
    );
    let back = plan_back(Some(edited.as_bytes()), &switched.record).unwrap();
    let BackAction::Write(text) = back.action else {
        panic!("expected a merge")
    };
    assert_eq!(
        text,
        r#"{"plugins":["left","@cortexkit/opencode-magic-context@1","right",{"package":"npm:@cortexkit/aft-opencode@next","options":{"keep":true}}]}"#
    );
    assert_eq!(
        back.left_alone,
        [
            LeftAlone {
                name: AFT,
                reason: LeftAloneReason::AlreadyPresent
            },
            LeftAlone {
                name: "@cortexkit/opencode-magic-context",
                reason: LeftAloneReason::AlreadyRestored
            },
        ]
    );
    assert_eq!(rollback_text(&switched.text, &switched.record), before);
}

#[test]
fn rollback_uses_old_neighbours_then_old_index_then_end() {
    let before = r#"{"packages":["alpha","beta","npm:@cortexkit/aft-pi@latest","gamma","delta"]}"#;
    let switched = switch(before, App::Pi);
    let rows = [
        (r#"{"packages":["new","alpha","beta","gamma","delta"]}"#, 3),
        (r#"{"packages":["gamma","foo","baz"]}"#, 0),
        (r#"{"packages":["foo","bar","baz"]}"#, 2),
        (r#"{"packages":["foo"]}"#, 1),
        (r#"{"theme":"Größe"}"#, 0),
    ];
    for (edited, index) in rows {
        let text = rollback_text(edited, &switched.record);
        let entries = Settings::read(Some(text.as_bytes()), App::Pi)
            .unwrap()
            .entries;
        assert_eq!(entries[index], "npm:@cortexkit/aft-pi@latest", "{edited}");
    }
}

#[test]
fn rollback_removes_changed_new_source_and_reports_its_text() {
    let switched = switch(r#"{"packages":["npm:@cortexkit/aft-pi"]}"#, App::Pi);
    let modified = r#"{"source":"file:///home/sam/Projekt%20Gr%C3%B6%C3%9Fe/bridge","skills":["Größe"]} /* added */"#;
    let edited = switched.text.replace(NEW, modified);
    let back = plan_back(Some(edited.as_bytes()), &switched.record).unwrap();
    let BackAction::Write(text) = back.action else {
        panic!("expected a merge")
    };
    assert_eq!(text, r#"{"packages":["npm:@cortexkit/aft-pi"]}"#);
    assert_eq!(back.changed_new_entries.len(), 1);
    assert_eq!(
        back.changed_new_entries[0].name,
        "/home/sam/Projekt Größe/bridge"
    );
    assert_eq!(back.changed_new_entries[0].text, modified);
}

#[test]
fn switch_keeps_an_existing_new_entry_and_its_options() {
    let before = r#"{"plugins":["@cortexkit/aft-opencode",{"package":"/home/sam/Projekt Größe/bridge","options":{"keep":true}}]}"#;
    let switched = switch(before, App::OpenCode);
    assert!(switched.record.new_entry_was_present);
    assert_eq!(
        switched.text,
        r#"{"plugins":[{"package":"/home/sam/Projekt Größe/bridge","options":{"keep":true}}]}"#
    );
    assert_eq!(rollback_text(&switched.text, &switched.record), before);
}

#[test]
fn switch_leaves_markers_for_disabled_aft_tools_or_aft_not_selected() {
    let before = r#"{"plugins":["-opencode.tool.shell","-opencode.tool.patch","@cortexkit/aft-opencode","@cortexkit/opencode-magic-context"]}"#;
    for (parts, expected) in [
        (
            Parts {
                aft: true,
                bash_off: true,
                ..Parts::default()
            },
            r#"{"plugins":["-opencode.tool.shell","/home/sam/Projekt Größe/bridge","@cortexkit/opencode-magic-context"]}"#,
        ),
        (
            Parts {
                aft: true,
                apply_patch_off: true,
                ..Parts::default()
            },
            r#"{"plugins":["/home/sam/Projekt Größe/bridge","-opencode.tool.patch","@cortexkit/opencode-magic-context"]}"#,
        ),
        (
            Parts {
                magic_context: true,
                ..Parts::default()
            },
            r#"{"plugins":["-opencode.tool.shell","-opencode.tool.patch","@cortexkit/aft-opencode","/home/sam/Projekt Größe/bridge"]}"#,
        ),
    ] {
        assert_eq!(
            plan_switch(Some(before.as_bytes()), App::OpenCode, NEW, &parts)
                .unwrap()
                .text,
            expected
        );
    }
}

#[test]
fn wrong_settings_are_refused_with_distinct_codes() {
    let large = vec![b' '; MAX_FILE + 1];
    for (bytes, code) in [
        (b"{\"secret\":".as_slice(), Refusal::InvalidJsonc),
        (b"[]", Refusal::NotObject),
        (b"{\"plugins\":{}}", Refusal::NotArray),
        (
            br#"{"plugins":[],"pl\u0075gins":[]}"#,
            Refusal::DuplicateMember,
        ),
        (b"\xff", Refusal::NotUtf8),
        (&large, Refusal::TooLarge),
    ] {
        let refused = plan_switch(Some(bytes), App::OpenCode, NEW, &both());
        assert_eq!(refused.err(), Some(code));
    }
}

#[test]
fn settings_paths_obey_overrides_and_file_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("sam");
    let xdg = dir.path().join("Projekt Größe");
    let default = home.join(".config/opencode/opencode.jsonc");
    assert_eq!(settings_file(App::OpenCode, &home, |_| None), Ok(default));
    let env = |name: &str| (name == "XDG_CONFIG_HOME").then(|| xdg.clone().into_os_string());
    assert_eq!(
        settings_file(App::OpenCode, &home, env),
        Ok(xdg.join("opencode/opencode.jsonc"))
    );
    let env = |name: &str| match name {
        "OPENCODE_CONFIG_DIR" | "PI_CODING_AGENT_DIR" => Some(dir.path().as_os_str().to_owned()),
        "XDG_CONFIG_HOME" => Some(xdg.clone().into_os_string()),
        _ => None,
    };
    let json = dir.path().join("opencode.json");
    fs::write(&json, b"{}").unwrap();
    assert_eq!(settings_file(App::OpenCode, &home, env), Ok(json));
    let jsonc = dir.path().join("opencode.jsonc");
    fs::write(&jsonc, b"{}").unwrap();
    assert_eq!(settings_file(App::OpenCode, &home, env), Ok(jsonc));
    assert_eq!(
        settings_file(App::Pi, &home, env),
        Ok(dir.path().join("settings.json"))
    );
    assert_eq!(
        settings_file(App::Pi, &home, |_| None),
        Ok(home.join(".pi/agent/settings.json"))
    );
}

#[test]
fn rollback_deletes_only_an_unedited_file_created_by_switch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".pi/agent/settings.json");
    let switched = plan_switch(None, App::Pi, NEW, &both()).unwrap();
    apply(&path, None, &switched.text).unwrap();
    let back = plan_back(Some(switched.text.as_bytes()), &switched.record).unwrap();
    assert!(matches!(back.action, BackAction::Delete));
    let edited = switched.text.replacen('{', "{\"theme\":\"Größe\",", 1);
    fs::write(&path, &edited).unwrap();
    assert_eq!(
        apply_delete(&path, switched.text.as_bytes()),
        Err(Refusal::Changed)
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    assert_eq!(
        rollback_text(&edited, &switched.record),
        r#"{"theme":"Größe","packages": []}"#
    );
    fs::write(&path, &switched.text).unwrap();
    apply_delete(&path, switched.text.as_bytes()).unwrap();
    assert!(!path.exists());
}

#[test]
fn apply_refuses_to_overwrite_a_change_between_plan_and_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("opencode.jsonc");
    let original = "{}";
    let changed = r#"{"theme":"Größe"}"#;
    fs::write(&path, original).unwrap();
    let switched = switch(original, App::OpenCode);
    fs::write(&path, changed).unwrap();
    assert_eq!(
        apply(&path, Some(original.as_bytes()), &switched.text),
        Err(Refusal::Changed)
    );
    assert_eq!(apply(&path, None, &switched.text), Err(Refusal::Changed));
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);
}

#[test]
fn apply_refuses_nonregular_targets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    fs::create_dir(&path).unwrap();
    assert_eq!(
        apply(&path, Some(b"{}"), "{\"packages\": []}"),
        Err(Refusal::NotRegular)
    );
    assert_eq!(apply_delete(&path, b"{}"), Err(Refusal::NotRegular));
    assert!(path.is_dir());
}

#[cfg(unix)]
#[test]
fn apply_and_delete_refuse_to_go_through_a_link() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("opencode.jsonc");
    let actual = dir.path().join("real.jsonc");
    fs::write(&actual, b"{}").unwrap();
    symlink(&actual, &path).unwrap();
    assert_eq!(
        apply(&path, Some(b"{}"), "{\"plugins\": []}"),
        Err(Refusal::Symlink)
    );
    assert_eq!(apply_delete(&path, b"{}"), Err(Refusal::Symlink));
    assert!(fs::symlink_metadata(&path)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(actual).unwrap(), b"{}");
}

#[cfg(unix)]
#[test]
fn apply_keeps_the_existing_mode_and_publishes_the_new_bytes() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    fs::write(&path, b"{}").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let switched = switch("{}", App::Pi);
    apply(&path, Some(b"{}"), &switched.text).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), switched.text);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}
