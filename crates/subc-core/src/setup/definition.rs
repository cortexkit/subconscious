//! Semantic service-definition comparisons and conservative legacy ownership.
use std::collections::BTreeMap;

use roxmltree::{Document, Node, ParsingOptions};
use serde_json::{json, Value};

use super::runtime::RuntimePlatform;

pub(super) fn canonical(platform: RuntimePlatform, text: &str) -> Result<String, String> {
    canonical_with_mode(platform, text, false)
}

pub(super) fn canonical_registered_windows(text: &str) -> Result<String, String> {
    canonical_with_mode(RuntimePlatform::Windows, text, true)
}

pub(super) fn same_semantics(platform: RuntimePlatform, recorded: &str, current: &str) -> bool {
    let (Ok(mut recorded), Ok(current)) = (
        serde_json::from_str::<Value>(recorded),
        serde_json::from_str::<Value>(current),
    ) else {
        return false;
    };
    if platform == RuntimePlatform::Windows {
        // Older records sorted unordered children using the build's JSON key order.
        sort_unordered_task_children(&mut recorded);
    }
    recorded == current
}

/// Compare an owned definition with this release's desired definition. The
/// macOS app association is presentation metadata, so an older definition that
/// omits it is current: setup must not restart a working service just to add it.
pub(super) fn same_desired_semantics(
    platform: RuntimePlatform,
    current: &str,
    desired: &str,
) -> bool {
    let (Ok(current), Ok(mut desired)) = (
        serde_json::from_str::<Value>(current),
        serde_json::from_str::<Value>(desired),
    ) else {
        return false;
    };
    if current == desired {
        return true;
    }
    if platform != RuntimePlatform::Macos
        || current.get("AssociatedBundleIdentifiers").is_some()
        || desired.get("AssociatedBundleIdentifiers") != Some(&json!(["io.cortexkit.menu"]))
    {
        return false;
    }
    desired
        .as_object_mut()
        .expect("a definition with an app association is a dictionary")
        .remove("AssociatedBundleIdentifiers");
    current == desired
}

/// Compare registered behavior, not registration metadata. Identity aliases must
/// be resolved by Windows before being supplied here; arbitrary SIDs are not aliases.
pub(super) fn windows_task_difference(
    expected: &str,
    installed: &str,
    principal_aliases: &[&str],
) -> Result<Option<String>, String> {
    fn project(node: &Value, path: &str, aliases: &[&str], fields: &mut BTreeMap<String, Value>) {
        let name = node["name"].as_str().unwrap_or_default();
        if name == "RegistrationInfo" {
            return;
        }
        let mut text = node["text"].clone();
        if name == "UserId"
            && aliases.iter().any(|alias| {
                text.as_str()
                    .is_some_and(|value| value.eq_ignore_ascii_case(alias))
            })
        {
            text = json!("current-user");
        }
        let mut attributes = node["attributes"].clone();
        if name == "Task" {
            attributes.as_object_mut().unwrap().remove(":version");
        }
        fields.insert(path.into(), json!({"text":text,"attributes":attributes}));
        let children = node["children"].as_array().unwrap();
        // An omitted principal is filled with the registering account. This is
        // not a wildcard: an explicit different account remains a difference.
        if name == "Principal" && !children.iter().any(|child| child["name"] == "UserId") {
            fields.insert(
                format!("{path}.UserId[0]"),
                json!({"text":"current-user","attributes":{}}),
            );
        }
        let mut counts = BTreeMap::<&str, usize>::new();
        for child in children {
            let name = child["name"].as_str().unwrap();
            let index = counts.entry(name).or_default();
            project(child, &format!("{path}.{name}[{index}]"), aliases, fields);
            *index += 1;
        }
    }
    let projection = |text: &str| -> Result<BTreeMap<String, Value>, String> {
        let tree: Value = serde_json::from_str(&canonical_registered_windows(text)?)
            .map_err(|error| error.to_string())?;
        let mut fields = BTreeMap::new();
        project(&tree, "Task", principal_aliases, &mut fields);
        Ok(fields)
    };
    let expected = projection(expected)?;
    let installed = projection(installed)?;
    Ok(expected
        .keys()
        .chain(installed.keys())
        .find(|key| expected.get(*key) != installed.get(*key))
        .cloned())
}

fn canonical_with_mode(
    platform: RuntimePlatform,
    text: &str,
    registered: bool,
) -> Result<String, String> {
    let value = match platform {
        RuntimePlatform::Linux => unit(text)?,
        RuntimePlatform::Macos | RuntimePlatform::Windows => {
            let document = Document::parse_with_options(
                text,
                ParsingOptions {
                    allow_dtd: true,
                    ..ParsingOptions::default()
                },
            )
            .map_err(|e| format!("invalid service XML: {e}"))?;
            if platform == RuntimePlatform::Macos {
                let root = document.root_element();
                if !root.has_tag_name("plist") {
                    return Err("expected plist".into());
                }
                plist(
                    root.children()
                        .find(Node::is_element)
                        .ok_or("empty plist")?,
                )?
            } else {
                let mut value = task(document.root_element(), registered)?;
                sort_unordered_task_children(&mut value);
                value
            }
        }
    };
    Ok(subc_jsonc::to_string_pretty_sorted(&value))
}

fn plist(node: Node<'_, '_>) -> Result<Value, String> {
    Ok(match node.tag_name().name() {
        "dict" => {
            let mut children = node.children().filter(Node::is_element);
            let mut values = BTreeMap::new();
            while let Some(key) = children.next() {
                let value = children.next().ok_or("odd plist dictionary")?;
                if !key.has_tag_name("key") {
                    return Err("expected plist key".into());
                }
                let key = key.text().unwrap_or_default();
                if values.insert(key, plist(value)?).is_some() {
                    return Err("duplicate plist key".into());
                }
            }
            json!(values)
        }
        "array" => Value::Array(
            node.children()
                .filter(Node::is_element)
                .map(plist)
                .collect::<Result<_, _>>()?,
        ),
        "true" => json!(true),
        "false" => json!(false),
        "integer" => json!(node
            .text()
            .unwrap_or_default()
            .trim()
            .parse::<i64>()
            .map_err(|e| e.to_string())?),
        "string" => json!(node.text().unwrap_or_default()),
        other => return Err(format!("unsupported plist value {other}")),
    })
}

fn task(node: Node<'_, '_>, registered: bool) -> Result<Value, String> {
    let name = node.tag_name().name();
    let mut attributes = BTreeMap::new();
    for attr in node.attributes() {
        attributes.insert(
            format!("{}:{}", attr.namespace().unwrap_or_default(), attr.name()),
            attr.value(),
        );
    }
    let mut children = Vec::new();
    for child in node.children().filter(Node::is_element) {
        // Task Scheduler exports optional schema defaults and registration metadata
        // that were not in the submitted XML. Ignore only these known defaults;
        // non-default values remain visible as user modifications.
        let child_name = child.tag_name().name();
        let value = child.text().unwrap_or_default().trim();
        let default = match (name, child_name) {
            ("RegistrationInfo", "Date" | "Author") => true,
            // Login start is mutable service state, not a local edit to the
            // release's task definition. Keep checking the logon trigger itself.
            ("Settings", "Enabled") if registered => matches!(value, "true" | "false"),
            ("Settings", "AllowHardTerminate" | "AllowStartOnDemand" | "Enabled") => {
                value == "true"
            }
            ("Settings", "Hidden" | "RunOnlyIfIdle") => value == "false",
            ("Settings", "DisallowStartOnRemoteAppSession" | "Volatile") => value == "false",
            ("Settings", "DisallowStartIfOnBatteries" | "StopIfGoingOnBatteries") => {
                value == "true"
            }
            ("Settings", "StartWhenAvailable" | "RunOnlyIfNetworkAvailable" | "WakeToRun") => {
                value == "false"
            }
            ("Settings", "ExecutionTimeLimit") => value == "PT72H",
            ("Settings", "MultipleInstancesPolicy") => value == "IgnoreNew",
            ("Settings", "Priority") => value == "7",
            ("IdleSettings", "Duration") => value == "PT10M",
            ("IdleSettings", "WaitTimeout") => value == "PT1H",
            ("IdleSettings", "StopOnIdleEnd") => value == "true",
            ("IdleSettings", "RestartOnIdle") => value == "false",
            ("Settings", "DeleteExpiredTaskAfter") => value.is_empty(),
            ("Principal", "RunLevel") if registered => value == "LeastPrivilege",
            ("LogonTrigger", "Enabled") if registered => value == "true",
            ("LogonTrigger", "StartBoundary" | "EndBoundary") => value.is_empty(),
            _ => false,
        };
        if !default {
            let parsed = task(child, registered)?;
            if matches!(child_name, "Settings" | "IdleSettings")
                && parsed["children"].as_array().is_some_and(Vec::is_empty)
            {
                continue;
            }
            children.push(parsed);
        }
    }
    // Task Scheduler saves a missing UseUnifiedSchedulingEngine as true for
    // version-1.4 tasks. Default it only when comparing registered task values;
    // the separate inventory ownership check compares the file without this
    // default. An explicit false must still differ from an explicit true.
    if registered && name == "Task" && node.attribute("version") == Some("1.4") {
        let namespace = node.tag_name().namespace().unwrap_or_default();
        let index = match children
            .iter()
            .position(|child| child["name"] == "Settings")
        {
            Some(index) => index,
            None => {
                children.push(json!({"name":"Settings", "namespace":namespace, "attributes":{}, "text":"", "children":[]}));
                children.len() - 1
            }
        };
        let settings = children[index]["children"]
            .as_array_mut()
            .expect("task children are arrays");
        if !settings
            .iter()
            .any(|child| child["name"] == "UseUnifiedSchedulingEngine")
        {
            settings.push(json!({"name":"UseUnifiedSchedulingEngine", "namespace":namespace, "attributes":{}, "text":"true", "children":[]}));
        }
    }
    let mut text = if children.is_empty() {
        node.text().unwrap_or_default().trim().to_string()
    } else {
        String::new()
    };
    if name == "UserId" {
        text.make_ascii_lowercase();
    }
    Ok(
        json!({"name": name, "namespace": node.tag_name().namespace().unwrap_or_default(),
        "attributes": attributes, "text": text, "children": children}),
    )
}

fn sort_unordered_task_children(node: &mut Value) {
    // These containers allow children in any order. Keep the order of sequences such as actions.
    let unordered = matches!(
        node["name"].as_str(),
        Some("Task" | "Settings" | "RestartOnFailure" | "RegistrationInfo" | "Principal")
    );
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        for child in children.iter_mut() {
            sort_unordered_task_children(child);
        }
        if unordered {
            children.sort_by_cached_key(subc_jsonc::to_string_pretty_sorted);
        }
    }
}

fn unit(text: &str) -> Result<Value, String> {
    let mut section = String::new();
    let mut values: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
        } else {
            let (key, value) = line.split_once('=').ok_or("invalid systemd directive")?;
            values
                .entry(section.clone())
                .or_default()
                .entry(key.trim().to_string())
                .or_default()
                .push(value.trim().to_string());
        }
    }
    Ok(json!(values))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_windows_definition_has_sorted_object_keys() {
        assert_eq!(
            canonical(RuntimePlatform::Windows, "<Task/>").unwrap(),
            r#"{
  "attributes": {},
  "children": [],
  "name": "Task",
  "namespace": "",
  "text": ""
}"#
        );
    }

    #[test]
    fn legacy_task_registration_materialization_preserves_behavior() {
        let source = include_str!("fixtures/legacy-task.xml");
        let exported = include_str!("fixtures/legacy-task-export.xml");
        let aliases = [r"FIXTURE\fixture", "S-1-5-21-1-2-3-1001"];
        assert_eq!(
            windows_task_difference(source, exported, &aliases).unwrap(),
            None
        );
        let account = exported.replace("S-1-5-21-1-2-3-1001", r"fixture\FIXTURE");
        assert_eq!(
            windows_task_difference(source, &account, &aliases).unwrap(),
            None
        );
        let changed = exported.replace("ck-subc.exe", "other.exe");
        assert!(windows_task_difference(source, &changed, &aliases)
            .unwrap()
            .unwrap()
            .ends_with("Command[0]"));
        for (from, to, field) in [
            ("S-1-5-21-1-2-3-1001", "S-1-5-21-1-2-3-1002", "UserId"),
            ("InteractiveToken", "Password", "LogonType"),
            ("<LogonType>", "<RunLevel>HighestAvailable</RunLevel><LogonType>", "RunLevel"),
            ("<Exec>", "<Exec><Arguments>--other</Arguments>", "Arguments"),
            ("<Exec>", "<Exec><WorkingDirectory>C:\\other</WorkingDirectory>", "WorkingDirectory"),
            ("<Enabled>true", "<Enabled>false", "Enabled"),
            ("<Settings>", "<Settings><RestartOnFailure><Interval>PT1M</Interval><Count>1</Count></RestartOnFailure>", "RestartOnFailure"),
            ("<StopIfGoingOnBatteries>true", "<StopIfGoingOnBatteries>false", "StopIfGoingOnBatteries"),
        ] {
            assert!(windows_task_difference(source, &exported.replace(from, to), &aliases).unwrap().unwrap().contains(field), "{field}");
        }
    }

    #[test]
    fn same_desired_semantics_allows_only_an_omitted_macos_app_association() {
        let old = canonical(
            RuntimePlatform::Macos,
            "<plist><dict><key>Label</key><string>cortexkit.subc</string></dict></plist>",
        )
        .unwrap();
        let new = canonical(
            RuntimePlatform::Macos,
            "<plist><dict><key>Label</key><string>cortexkit.subc</string><key>AssociatedBundleIdentifiers</key><array><string>io.cortexkit.menu</string></array></dict></plist>",
        )
        .unwrap();
        assert!(same_desired_semantics(RuntimePlatform::Macos, &old, &new));
        assert!(same_desired_semantics(RuntimePlatform::Macos, &new, &new));
        for foreign in [
            "<plist><dict><key>Label</key><string>cortexkit.subc</string><key>AssociatedBundleIdentifiers</key><array><string>com.example.other</string></array></dict></plist>",
            "<plist><dict><key>Label</key><string>cortexkit.subc</string><key>AssociatedBundleIdentifiers</key><array><string>io.cortexkit.menu</string><string>com.example.other</string></array></dict></plist>",
            "<plist><dict><key>Label</key><string>other.label</string></dict></plist>",
        ] {
            let foreign = canonical(RuntimePlatform::Macos, foreign).unwrap();
            assert!(!same_desired_semantics(
                RuntimePlatform::Macos,
                &foreign,
                &new
            ));
        }
    }

    #[test]
    fn plist_comparison_sorts_keys_but_preserves_types_and_array_order() {
        let a = "<plist><dict><key>a</key><integer>10</integer><key>b</key><array><string>x&amp;y</string><false/></array></dict></plist>";
        let b = "<plist>\n<dict><key>b</key><array><string>x&#38;y</string><false /></array><key>a</key><integer>010</integer></dict></plist>";
        let parse = |text: &str| canonical(RuntimePlatform::Macos, text).unwrap();
        assert_eq!(parse(a), parse(b));
        assert_ne!(
            parse(a),
            parse(&a.replace("<integer>10</integer>", "<string>10</string>"))
        );
        assert_ne!(
            parse(a),
            parse(&a.replace(
                "<string>x&amp;y</string><false/>",
                "<false/><string>x&amp;y</string>"
            ))
        );
    }

    #[test]
    fn task_export_defaults_do_not_hide_nondefault_edits() {
        let submitted = "<Task><RegistrationInfo><URI>x</URI></RegistrationInfo><Settings><RestartOnFailure><Interval>PT1M</Interval><Count>255</Count></RestartOnFailure></Settings></Task>";
        let exported = "<Task><Settings><AllowHardTerminate>true</AllowHardTerminate><Priority>7</Priority><IdleSettings><Duration>PT10M</Duration><WaitTimeout>PT1H</WaitTimeout><StopOnIdleEnd>true</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings><RestartOnFailure><Count>255</Count><Interval>PT1M</Interval></RestartOnFailure></Settings><RegistrationInfo><Author>someone</Author><URI>x</URI><Date>2026-01-01</Date></RegistrationInfo></Task>";
        let parse = |text: &str| canonical(RuntimePlatform::Windows, text).unwrap();
        assert_eq!(parse(submitted), parse(exported));
        assert_ne!(
            parse(submitted),
            parse(&exported.replace("<Priority>7</Priority>", "<Priority>8</Priority>"))
        );
        assert_ne!(
            parse(submitted),
            parse(&exported.replace("<Count>255</Count>", "<Count>1</Count>"))
        );
    }

    #[test]
    fn registered_task_defaults_do_not_relax_file_ownership_or_explicit_values() {
        let source = r#"<Task version="1.4"><Principals><Principal id="Author"><RunLevel>LeastPrivilege</RunLevel></Principal></Principals><Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers><Actions><Exec><Command>C:\Users\RUNNER~1\cortexkit\bin\ck-subc.exe</Command></Exec></Actions></Task>"#;
        let exported = source.replace("<RunLevel>LeastPrivilege</RunLevel>", "").replace("<Enabled>true</Enabled>", "").replace("<Actions>", "<Settings><UseUnifiedSchedulingEngine>true</UseUnifiedSchedulingEngine></Settings><Actions>");
        assert_eq!(
            canonical_registered_windows(source).unwrap(),
            canonical_registered_windows(&exported).unwrap()
        );
        assert_ne!(
            canonical(RuntimePlatform::Windows, source).unwrap(),
            canonical(RuntimePlatform::Windows, &exported).unwrap()
        );
        for changed in [
            exported.replace(
                "<UseUnifiedSchedulingEngine>true",
                "<UseUnifiedSchedulingEngine>false",
            ),
            exported.replace(
                "<Principal id=\"Author\">",
                "<Principal id=\"Author\"><RunLevel>Highest</RunLevel>",
            ),
            exported.replace("<LogonTrigger>", "<LogonTrigger><Enabled>false</Enabled>"),
            exported.replace(r"cortexkit\bin", r"cortexkit/bin"),
            exported.replace("RUNNER~1", "runneradmin"),
        ] {
            assert_ne!(
                canonical_registered_windows(source).unwrap(),
                canonical_registered_windows(&changed).unwrap(),
                "explicit policy/path edits must remain visible: {changed}"
            );
        }
    }

    #[test]
    fn unit_comparison_preserves_repeated_directives_and_real_value_changes() {
        let parse = |text: &str| canonical(RuntimePlatform::Linux, text).unwrap();
        let a = "[Service]\nRestart=on-failure\nEnvironment=a\nEnvironment=b\n";
        let b = "# comment\n[Service]\nEnvironment = a\nEnvironment = b\nRestart = on-failure\n";
        assert_eq!(parse(a), parse(b));
        assert_ne!(
            parse(a),
            parse(&a.replace(
                "Environment=a\nEnvironment=b",
                "Environment=b\nEnvironment=a"
            ))
        );
        assert_ne!(parse(a), parse(&a.replace("on-failure", "always")));
    }
}
