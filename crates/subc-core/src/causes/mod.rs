use cortexkit_causes::{Cause, Causes, StaticCauseDefinition as Definition};

#[doc(hidden)]
pub mod doctor;
pub mod hub;
pub mod machine;
pub mod restore;
pub mod setup;

const OWNER: &str = "ck";

/// The public cause list shipped next to the release archives.
pub const CAUSES_JSON: &str = include_str!("../../causes-ck.json");

pub fn new(definition: Definition) -> Cause {
    Cause::new(definition.code, definition.group).with_module(OWNER)
}

pub fn one(cause: Cause) -> Causes {
    Causes::new(vec![cause]).expect("a single cause is a valid list")
}

pub fn wire(causes: &Causes) -> serde_json::Value {
    serde_json::Value::Array(causes.as_slice().iter().map(Cause::to_json_value).collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use cortexkit_causes::{CauseDefinition, CauseList};

    /// All of `ck`'s causes in the order of their codes.
    fn compiled() -> CauseList {
        let mut definitions: Vec<_> = [
            setup::DEFINITIONS,
            doctor::DEFINITIONS,
            hub::DEFINITIONS,
            restore::DEFINITIONS,
            machine::DEFINITIONS,
        ]
        .concat()
        .iter()
        .map(CauseDefinition::from)
        .collect();
        definitions.sort_by(|a, b| a.code.cmp(&b.code));
        let list = CauseList::new(OWNER).with_causes(definitions);
        list.check().unwrap();
        list
    }

    #[test]
    fn ck_causes_catalog_matches_definitions() {
        let compiled = compiled();
        CauseList::parse(CAUSES_JSON).unwrap();
        assert!(
            CAUSES_JSON == compiled.to_json(),
            "run write_ck_causes_catalog to refresh the published list"
        );
        assert!(compiled
            .causes
            .iter()
            .all(|definition| definition.group.known()));
    }

    pub(crate) fn pin(object: &serde_json::Value, code: &str) -> Cause {
        let causes = Causes::from_object(object).expect("object has valid causes");
        let cause = causes.first();
        assert_eq!(cause.code, code);
        assert_eq!(cause.module.as_deref(), Some(OWNER));
        CauseList::parse(CAUSES_JSON)
            .unwrap()
            .allows(cause)
            .unwrap();
        cause.clone()
    }

    #[test]
    #[ignore = "rewrites the release catalog from the definitions"]
    fn write_ck_causes_catalog() {
        std::fs::write(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("causes-ck.json"),
            compiled().to_json(),
        )
        .unwrap();
    }
}
