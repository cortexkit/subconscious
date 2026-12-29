//! The supervised gateway's HELLO manifest and its offline discovery probes.

use cortexkit_cli_output::{errln, outln, write_all};
use subc_protocol::manifest::{CapabilityDeclarations, ConsumerRole, ModuleManifest};

/// Discovery must work before mode parsing, logging, or any check that the
/// daemon started this program: assembly tooling and `ck` can invoke these
/// probes without a running daemon.
pub(super) fn print_offline_probe() -> bool {
    let first = std::env::args_os().nth(1);
    if first.as_deref() == Some(std::ffi::OsStr::new("--manifest")) {
        print_manifest(supervision_manifest(super::MANIFEST_MODULE_ID.to_string()));
    } else if first.as_deref() == Some(std::ffi::OsStr::new("--ck-domain")) {
        outln!("CortexKit MCP gateway");
    } else if std::env::args_os().any(|arg| arg == "--help" || arg == "-h") {
        outln!("{}", super::USAGE);
    } else if first.as_deref() == Some(std::ffi::OsStr::new("--version")) {
        outln!("ck-subc-mcp {}", env!("CARGO_PKG_VERSION"));
    } else {
        return false;
    }
    true
}

/// Builds the module manifest the gateway serves on its supervision connection.
pub(crate) fn supervision_manifest(module_id: String) -> ModuleManifest {
    ModuleManifest::builder(module_id, env!("CARGO_PKG_VERSION"))
        .display_name(Some("MCP Gateway".to_string()))
        .expect("MCP gateway display name is valid")
        .module_name(Some("ck-subc-mcp".into()))
        .expect("MCP gateway module name is valid")
        .icon("plug")
        .expect("MCP gateway icon name is valid")
        .hosts_third_party_code(false)
        .provenance(Some(
            subc_protocol::manifest::build_provenance(
                option_env!("CK_BUILD_REV"),
                option_env!("CK_BUILD_LOCK_DIGEST"),
                None,
            )
            .expect("build provenance must be canonical"),
        ))
        .consumes(vec![ConsumerRole::ToolClient { of: Vec::new() }])
        .capabilities(Some(CapabilityDeclarations {
            provides: vec!["doctor/v1".into()],
            requires: vec![],
            must_never_reach: vec![],
        }))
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
    let mut text =
        serde_json::to_string(&manifest_json(manifest)).expect("module manifest JSON serializes");
    text.push('\n');
    if let Err(error) = write_all(text.as_bytes()) {
        errln!("ck-subc-mcp: the manifest could not be written: {error}");
        std::process::exit(1);
    }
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
        assert_eq!(manifest.hosts_third_party_code, Some(false));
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
