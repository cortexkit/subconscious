use serde_json::json;
use subc_control::CatalogEntry;

#[test]
fn catalog_tool_tags_change_equality_and_serialize_only_when_present() {
    let bytes = br#"{"module_id":"legacy","ready":true,"roles":[],"control_ops":[]}"#;
    let old: CatalogEntry = serde_json::from_slice(bytes).unwrap();
    assert!(old.tool_tags.is_empty());
    assert_eq!(serde_json::to_vec(&old).unwrap(), bytes);

    let tagged = old.clone().with_tool_tags(
        serde_json::from_value(json!({
            "read": ["sample:stands_in.read/v1"]
        }))
        .unwrap(),
    );
    assert_ne!(tagged, old);
    let wire = serde_json::to_value(&tagged).unwrap();
    assert_eq!(
        wire["tool_tags"],
        json!({"read": ["sample:stands_in.read/v1"]})
    );
    assert_eq!(
        serde_json::from_value::<CatalogEntry>(wire).unwrap(),
        tagged
    );
}
