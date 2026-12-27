use cortexkit_causes::{Cause, StaticCauseDefinition as Definition};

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
    use cortexkit_causes::{CauseList, StaticCauseList};

    #[test]
    fn ck_causes_catalog_matches_definitions() {
        let mut definitions = setup::DEFINITIONS.to_vec();
        definitions.extend_from_slice(hub::DEFINITIONS);
        definitions.sort_by_key(|definition| definition.code);
        let mut compiled = StaticCauseList::new(OWNER, &[]).to_list();
        compiled.causes = definitions.iter().map(Into::into).collect();
        compiled.check().unwrap();
        let published = CauseList::parse(CAUSES_JSON).unwrap();
        assert_eq!(published, compiled);
        for &definition in setup::DEFINITIONS {
            let cause = new(definition);
            assert!(cause.group.known());
            assert_eq!(cause.module.as_deref(), Some(OWNER));
            published.allows(&cause).unwrap();
        }
    }
}
