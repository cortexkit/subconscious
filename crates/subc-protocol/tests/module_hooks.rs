use serde_json::{json, Value};
use subc_protocol::hooks::{
    HookEntry, ModuleHooks, MAX_HOOK_ENTRIES, MAX_HOOK_NAME_BYTES, MAX_HOOK_TOOLS, PHASE_MUTATE,
    UNAVAILABLE_PASS, UNAVAILABLE_REFUSE,
};
use subc_protocol::manifest::ModuleManifest;

fn reason(hooks: Value) -> String {
    let read = ModuleHooks::from_value(hooks);
    read.entries().unwrap_err().reason().to_owned()
}

fn samples() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/module_hooks_shapes.json"
    );
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// Old module, new service: nothing appears that the module didn't say.
#[test]
fn a_manifest_without_hooks_keeps_its_bytes() {
    let bytes =
        br#"{"module_id":"chat-notes","module_version":"1.0.0","protocol_ver":2,"provides":[]}"#;
    let decoded: ModuleManifest = serde_json::from_slice(bytes).unwrap();
    assert_eq!(decoded.hooks, None);
    assert_eq!(serde_json::to_vec(&decoded).unwrap(), bytes);
}

/// The samples are shared with the TypeScript client's tests. They hold names
/// and members that this version doesn't know.
#[test]
fn readable_samples_are_kept_as_declared() {
    let samples = samples();
    let readable = samples["readable"].as_array().unwrap();
    assert!(readable.len() > 3);
    for hooks in readable {
        let read: ModuleHooks = serde_json::from_value(hooks.clone()).unwrap();
        assert_eq!(
            read.entries().unwrap().len(),
            hooks.as_array().unwrap().len()
        );
        assert_eq!(&serde_json::to_value(&read).unwrap(), hooks);
    }
}

/// A malformed list doesn't fail the manifest, isn't shortened or dropped, and
/// stays malformed with its reason when it is stored and read again.
#[test]
fn malformed_samples_keep_the_manifest_and_their_reason() {
    let samples = samples();
    let malformed = samples["malformed"].as_array().unwrap();
    assert!(malformed.len() > 20);
    for sample in malformed {
        let mut wire =
            serde_json::to_value(ModuleManifest::builder("chat-notes", "1.0.0").build()).unwrap();
        wire["hooks"] = sample["hooks"].clone();
        let manifest: ModuleManifest = serde_json::from_value(wire).unwrap();
        let hooks = manifest.hooks.as_ref().expect("never as if undeclared");
        assert_eq!(hooks.entries().unwrap_err().reason(), sample["reason"]);
        let stored = serde_json::to_value(&manifest).unwrap();
        assert_eq!(stored["hooks"], json!({"malformed": sample["reason"]}));
        let again: ModuleManifest = serde_json::from_value(stored).unwrap();
        assert_eq!(again, manifest);
    }
}

#[test]
fn a_marker_that_a_module_sends_is_short_plain_text() {
    let longest = "x".repeat(256);
    assert_eq!(reason(json!({ "malformed": longest.clone() })), longest);
    for text in ["x".repeat(257), "\u{202e}gnp".into(), "a\tb".into()] {
        assert_eq!(reason(json!({ "malformed": text })), "hooks must be a list");
    }
}

#[test]
fn the_bounds_hold_exactly() {
    assert_eq!(
        (MAX_HOOK_ENTRIES, MAX_HOOK_TOOLS, MAX_HOOK_NAME_BYTES),
        (32, 256, 128)
    );
    let names = |count: usize| (0..count).map(|n| format!("t{n}")).collect::<Vec<_>>();
    let entry = |tools: Vec<String>| json!({"hook":"pre_tool","phase":"validate","tools":tools});
    let list = |count: usize| {
        Value::Array(
            names(count)
                .into_iter()
                .map(|name| entry(vec![name]))
                .collect(),
        )
    };
    assert!(ModuleHooks::from_value(list(32)).entries().is_ok());
    assert_eq!(reason(list(33)), "hooks has 33 entries, more than 32");
    assert!(ModuleHooks::from_value(json!([entry(names(256))]))
        .entries()
        .is_ok());
    assert_eq!(
        reason(json!([entry(names(257))])),
        "hooks[0].tools has 257 names, more than 256"
    );
    // The bound counts bytes, and it holds for every name in an entry.
    let (fits, too_long) = ("ü".repeat(64), "ü".repeat(64) + "x");
    for member in ["hook", "phase", "ops", "tools", "on_unavailable"] {
        let with = |name: &str| {
            let mut entry = json!({"hook":"later"});
            entry[member] = match member {
                "ops" | "tools" => json!([name]),
                _ => json!(name),
            };
            json!([entry])
        };
        assert!(ModuleHooks::from_value(with(&fits)).entries().is_ok());
        assert_eq!(
            reason(with(&too_long)),
            format!("hooks[0].{member} has a name of 129 bytes, more than 128")
        );
    }
}

#[test]
fn the_constructors_refuse_a_wrong_shape() {
    let reads = HookEntry::pre_user(&[]).unwrap();
    assert_eq!(reads.ops(), Some(&[][..]));
    assert!(reads.clone().with_tools(&["bash"]).is_err());
    assert!(HookEntry::post_assistant(&["append"])
        .unwrap()
        .with_tools(&["bash"])
        .is_err());
    assert!(HookEntry::post_assistant(&[])
        .unwrap()
        .with_on_unavailable(UNAVAILABLE_REFUSE)
        .is_err());
    assert!(HookEntry::pre_user(&[""]).is_err());
    assert!(HookEntry::post_tool(&["replace_structured"]).is_err());
    let text_only = HookEntry::post_tool(&["replace"]).unwrap();
    let with_data = HookEntry::post_tool_reading_structured(&["replace_structured"]).unwrap();
    assert!(!text_only.reads_structured() && with_data.reads_structured());
    assert!(HookEntry::pre_tool("").is_err());
    let call = HookEntry::pre_tool(PHASE_MUTATE).unwrap();
    assert_eq!(
        (call.phase(), call.ops(), call.tools()),
        (Some("mutate"), None, None)
    );
    assert!(call.clone().with_tools(&[]).is_err());
    assert!(call.clone().with_tools(&["x"; MAX_HOOK_TOOLS + 1]).is_err());
    assert_eq!(
        ModuleHooks::new(vec![call.clone(), reads, call])
            .unwrap_err()
            .reason(),
        "hooks[2] is the same as hooks[0]"
    );
    let many = (0..=MAX_HOOK_ENTRIES)
        .map(|n| {
            HookEntry::pre_tool(PHASE_MUTATE)?
                .with_tools(&[&n.to_string()])?
                .with_on_unavailable(UNAVAILABLE_PASS)
        })
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(ModuleHooks::new(many[1..].to_vec()).is_ok());
    assert!(ModuleHooks::new(many).is_err());
}
