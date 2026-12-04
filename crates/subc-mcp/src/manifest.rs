//! The supervised gateway's HELLO manifest and its static `--manifest` output.

use subc_protocol::manifest::{ConsumerRole, ModuleManifest};

/// Builds the module manifest the gateway serves on its supervision connection.
pub(crate) fn supervision_manifest(module_id: String) -> ModuleManifest {
    ModuleManifest::builder(module_id, env!("CARGO_PKG_VERSION"))
        .display_name(Some("MCP Gateway".to_string()))
        .expect("MCP gateway display name is valid")
        .module_name(Some("ck-subc-mcp".into()))
        .expect("MCP gateway module name is valid")
        .icon("plug")
        .expect("MCP gateway icon name is valid")
        .provenance(Some(
            subc_protocol::manifest::build_provenance(
                option_env!("CK_BUILD_REV"),
                option_env!("CK_BUILD_LOCK_DIGEST"),
                None,
            )
            .expect("build provenance must be canonical"),
        ))
        .consumes(vec![ConsumerRole::ToolClient { of: Vec::new() }])
        .build()
}

/// Serializes a manifest for `--manifest`, marking no runtime-computed fields.
pub(crate) fn manifest_json(manifest: ModuleManifest) -> serde_json::Value {
    let mut value = serde_json::to_value(manifest).expect("module manifests serialize");
    value
        .as_object_mut()
        .expect("serialized module manifest is an object")
        .insert(
            "runtime_computed".to_string(),
            serde_json::Value::Array(Vec::new()),
        );
    value
}

/// Prints the static manifest for offline assembly tooling.
pub(crate) fn print_manifest(manifest: ModuleManifest) {
    println!(
        "{}",
        serde_json::to_string(&manifest_json(manifest)).expect("module manifest JSON serializes")
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MANIFEST_MODULE_ID;

    #[test]
    fn supervision_manifest_declares_mcp_gateway_display_name_and_icon() {
        let manifest = supervision_manifest("subc-mcp".to_string());
        assert_eq!(manifest.display_name.as_deref(), Some("MCP Gateway"));
        assert_eq!(manifest.icon.as_deref(), Some("plug"));
    }

    #[test]
    fn manifest_output_keeps_provenance_in_the_static_manifest_object() {
        let mut manifest = supervision_manifest(MANIFEST_MODULE_ID.to_string());
        manifest.provenance = Some(
            subc_protocol::manifest::ManifestProvenance::new()
                .with_build_git_sha(Some("0123456789abcdef0123456789abcdef01234567".to_string()))
                .with_wire_crate_version(Some("0.13.0".to_string())),
        );

        let value = manifest_json(manifest);
        assert_eq!(
            value["provenance"],
            serde_json::json!({
                "build_git_sha": "0123456789abcdef0123456789abcdef01234567",
                "wire_crate_version": "0.13.0"
            })
        );
        assert_eq!(value["runtime_computed"], serde_json::json!([]));
    }
}
