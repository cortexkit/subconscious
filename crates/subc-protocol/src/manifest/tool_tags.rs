use std::collections::HashSet;

use serde_json::Value;

use super::{ModuleManifest, ProviderRole};

const MAX_TAGS_PER_TOOL: usize = 16;
type CheckedTags<'a> = Result<Vec<&'a str>, &'static str>;

pub(super) fn entries<'a>(
    manifest: &'a ModuleManifest,
    raw: Option<&'a Value>,
) -> impl Iterator<Item = (&'a str, CheckedTags<'a>)> + 'a {
    let raw = raw.and_then(Value::as_object);
    let tool_names: HashSet<_> = manifest
        .provides
        .iter()
        .filter_map(|role| match role {
            ProviderRole::ToolProvider { tools, .. } if raw.is_some() => Some(tools),
            _ => None,
        })
        .flatten()
        .map(|tool| tool.name.as_str())
        .collect();
    raw.into_iter().flatten().map(move |(name, value)| {
        let tags = if tool_names.contains(name.as_str()) {
            check_entry(value)
        } else {
            Err("tool is not declared in the manifest")
        };
        (name.as_str(), tags)
    })
}

fn check_entry(value: &Value) -> CheckedTags<'_> {
    let tags = value.as_array().ok_or("expected an array of strings")?;
    if tags.len() > MAX_TAGS_PER_TOOL {
        return Err("more than 16 tags");
    }
    let mut seen = HashSet::new();
    tags.iter()
        .map(|tag| {
            let tag = tag.as_str().ok_or("expected an array of strings")?;
            check_capability_tag(tag)?;
            if !seen.insert(tag) {
                return Err("duplicate tag");
            }
            Ok(tag)
        })
        .collect()
}

// Keep the defined tags and grammar in agreement with `check_capability_tag`
// in cortexkit-role-tool-provider so the same tag works in either declaration.
const DEFINED_CAPABILITY_TAGS: &[&str] = &[
    "shell.exec/v1",
    "code.read/v1",
    "code.edit/v1",
    "code.search/v1",
    "code.files/v1",
    "code.outline/v1",
    "code.callgraph/v1",
    "code.diagnostics/v1",
    "browser.use/v1",
    "computer.use/v1",
    "ability.use/v1",
    "git.history/v1",
    "web.search/v1",
    "github.read/v1",
    "code.search.public/v1",
    "tool.view/v1",
    "llm.classify/v1",
    "llm.extract/v1",
    "llm.complete/v1",
    "call.yield/v1",
    "output.read/v1",
];

fn is_namespace(namespace: &str) -> bool {
    namespace.split('-').all(|word| {
        !word.is_empty()
            && word
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

fn is_tag_name(text: &str) -> bool {
    let Some((name, version)) = text.rsplit_once("/v") else {
        return false;
    };
    !version.is_empty()
        && !version.starts_with('0')
        && version.bytes().all(|b| b.is_ascii_digit())
        && name.split('.').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

fn check_capability_tag(tag: &str) -> Result<(), &'static str> {
    match tag.split_once(':') {
        Some(("", _)) => Err("empty tag namespace"),
        Some((namespace, _)) if !is_namespace(namespace) => Err("malformed tag namespace"),
        Some((_, name)) if !is_tag_name(name) => Err("malformed tag name or version"),
        Some(_) => Ok(()),
        None if tag.starts_with("host_group.") && is_tag_name(tag) => Ok(()),
        None if DEFINED_CAPABILITY_TAGS.contains(&tag) => Ok(()),
        None => Err("undefined unprefixed tag"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn capability_tag_grammar_matches_the_tool_provider_role() {
        for tag in DEFINED_CAPABILITY_TAGS {
            assert!(is_tag_name(tag), "{tag}");
            assert_eq!(check_capability_tag(tag), Ok(()), "{tag}");
        }
        for tag in [
            "acme:code.callgraph/v1",
            "aft:safety/v1",
            "aft:code.ast_grep/v1",
            "aft:git.conflicts/v1",
            "magic-context:context.reduce/v1",
            "fake:effect/v1",
            "acme:code.callgraph/v12",
            "host_group.files/v1",
            "host_group.commands/v1",
            "host_group.search/v1",
            "host_group.future/v2",
            "acme:host_group.files/v1",
        ] {
            assert_eq!(check_capability_tag(tag), Ok(()), "{tag}");
        }
        for tag in [
            "code.refactor/v1",
            "context.reduce/v1",
            "host_group./v1",
            "host_group/v1",
            "host_group.future/v0",
        ] {
            assert_eq!(
                check_capability_tag(tag),
                Err("undefined unprefixed tag"),
                "{tag}"
            );
        }
        assert_eq!(
            check_capability_tag(":code.read/v1"),
            Err("empty tag namespace")
        );
        for tag in [
            "Acme:code.read/v1",
            "ac_me:code.read/v1",
            "acme-:code.read/v1",
        ] {
            assert_eq!(
                check_capability_tag(tag),
                Err("malformed tag namespace"),
                "{tag}"
            );
        }
        for tag in [
            "acme:",
            "acme:code.read",
            "acme:code.read/v",
            "acme:code.read/v0",
            "acme:code.read/v01",
            "acme:Code.read/v1",
            "acme:code..read/v1",
            "acme:code.read/v1/extra",
        ] {
            assert_eq!(
                check_capability_tag(tag),
                Err("malformed tag name or version"),
                "{tag}"
            );
        }
    }

    #[test]
    fn tool_tags_drop_only_the_invalid_entries() {
        let names = [
            "good",
            "over_limit",
            "duplicate",
            "bad_tag",
            "bad_shape",
            "mixed_shape",
            "limit",
        ];
        let tools: Vec<_> = names
            .into_iter()
            .map(|name| {
                json!({
                    "name": name, "execution_mode": "pure", "schema": {"type": "object"}
                })
            })
            .collect();
        let limit: Vec<_> = (1..=16)
            .map(|version| format!("sample:other/v{version}"))
            .collect();
        let mut wire = json!({
            "module_id": "sample", "module_version": "1", "protocol_ver": 2,
            "provides": [{"role": "tool_provider", "tools": tools, "identity_scope": [],
                          "concurrency": "serial", "emits_push": false, "sub_supervises": false}],
            "tool_tags": {
                "good": ["code.read/v1", "sample:stands_in.read/v1"],
                "limit": limit,
                "over_limit": (1..=17).map(|v| format!("sample:other/v{v}")).collect::<Vec<_>>(),
                "duplicate": ["code.read/v1", "code.read/v1"],
                "bad_tag": ["code.read/v1", "sample:other/v0"],
                "bad_shape": {"tag": "code.read/v1"},
                "mixed_shape": ["code.read/v1", false],
                "not_declared": ["code.read/v1"]
            }
        });
        let manifest: ModuleManifest = serde_json::from_value(wire.clone()).unwrap();
        let expected =
            json!({"good": ["code.read/v1", "sample:stands_in.read/v1"], "limit": limit});
        assert_eq!(serde_json::to_value(&manifest.tool_tags).unwrap(), expected);
        let built = ModuleManifest::builder("sample", "1")
            .provides(manifest.provides.clone())
            .tool_tags(serde_json::from_value(expected).unwrap())
            .build();
        assert_eq!(built, manifest);
        assert_eq!(
            serde_json::from_str::<ModuleManifest>(&serde_json::to_string(&built).unwrap())
                .unwrap(),
            built
        );

        wire["tool_tags"] = json!(7);
        let manifest: ModuleManifest = serde_json::from_value(wire).unwrap();
        assert!(manifest.tool_tags.is_empty());
        assert_eq!(manifest.provides, built.provides);
    }

    #[test]
    fn legacy_manifest_bytes_and_unknown_top_level_keys_are_unchanged() {
        let old = r#"{"module_id":"legacy","module_version":"1","protocol_ver":2,"provides":[]}"#;
        let manifest: ModuleManifest = serde_json::from_str(old).unwrap();
        assert_eq!(serde_json::to_string(&manifest).unwrap(), old);
        let mut wire: Value = serde_json::from_str(old).unwrap();
        wire["future_manifest_field"] = json!({"arbitrary": 7});
        wire["tool_tags"] = json!({});
        assert_eq!(
            serde_json::from_value::<ModuleManifest>(wire).unwrap(),
            manifest
        );
    }
}
