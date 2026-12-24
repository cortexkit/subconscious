use serde_json::json;
use subc_control::CatalogEntry;

/// An entry from an older service has no member, and its bytes stay the same.
#[test]
fn catalog_entry_without_hooks_preserves_legacy_bytes() {
    let bytes = br#"{"module_id":"legacy","ready":true,"roles":[],"control_ops":[]}"#;
    let entry: CatalogEntry = serde_json::from_slice(bytes).unwrap();
    assert_eq!(entry.hooks, None);
    assert_eq!(serde_json::to_vec(&entry.with_hooks(None)).unwrap(), bytes);
}

/// A reader tells an unreadable declaration from an absent one, and one broken
/// module doesn't cost it the rest of the catalog.
#[test]
fn catalog_entry_with_an_unreadable_declaration_still_decodes() {
    for (hooks, reason) in [
        (
            json!({"malformed":"hooks[0].ops is required"}),
            "hooks[0].ops is required",
        ),
        (
            json!([{"hook":"pre_user"}]),
            "hooks[0].ops is required; an empty list means that it only reads",
        ),
        (json!(null), "hooks must be a list"),
        (json!("later"), "hooks must be a list"),
    ] {
        let entry: CatalogEntry = serde_json::from_value(json!({
            "module_id":"broken", "ready":true, "roles":[], "control_ops":[], "hooks":hooks
        }))
        .unwrap();
        let hooks = entry.hooks.expect("never as if undeclared");
        assert_eq!(hooks.entries().unwrap_err().reason(), reason);
    }
}
