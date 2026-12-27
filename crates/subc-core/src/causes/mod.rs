use cortexkit_causes::{Cause, StaticCauseDefinition as Definition};

#[doc(hidden)]
pub mod doctor;
pub mod hub;

#[cfg(test)]
mod setup;

const OWNER: &str = "ck";

/// The public cause list shipped next to the release archives.
pub const CAUSES_JSON: &str = include_str!("../../causes-ck.json");

pub fn new(definition: Definition) -> Cause {
    Cause::new(definition.code, definition.group).with_module(OWNER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_causes::{CauseDefinition, CauseList};

    #[test]
    fn ck_causes_catalog_matches_definitions() {
        let mut definitions: Vec<_> = setup::DEFINITIONS
            .iter()
            .chain(doctor::DEFINITIONS)
            .chain(hub::DEFINITIONS)
            .copied()
            .collect();
        definitions.sort_by_key(|definition| definition.code);
        let compiled =
            CauseList::new(OWNER).with_causes(definitions.iter().map(CauseDefinition::from));
        compiled.check().unwrap();
        let published = CauseList::parse(CAUSES_JSON).unwrap();
        assert_eq!(published, compiled);
        for definition in definitions {
            let cause = new(definition);
            assert!(cause.group.known());
            assert_eq!(cause.module.as_deref(), Some(OWNER));
            if definition.values.iter().all(|value| value.optional) {
                published.allows(&cause).unwrap();
            }
        }
    }
}
