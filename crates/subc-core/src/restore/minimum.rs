use std::collections::BTreeMap;

use cortexkit_restore::plan::{LeftOut, Plan};
use semver::Version;
use subc_control::restore::{Cause, CauseValue};

use super::{
    host::Local,
    part_name,
    plan::{Host, Installed, NOT_DECLARED},
    Refusal,
};

const BACKUP: &str = "engram";
/// The parts whose data a backup holds, with the first public version of each that takes
/// it over by the contract; `None` as long as there is none. An older one is refused: it
/// may declare a restore and then lose what it should have kept of this computer. One
/// that declares nothing is refused as well. Leaving it out would bring the person's
/// computer back without its chats, for example.
const MINIMUM: [(&str, Option<&str>); 15] = [
    ("entorhinal", Some("0.1.187")),
    ("thalamus-harness", Some("0.1.4")),
    ("magic-context", Some("1.0.0-alpha4")),
    (BACKUP, Some("0.2.0")),
    ("cingulate", Some("0.92.0")),
    ("cerebellum", Some("0.3.0")),
    ("plexus", Some("0.1.11")),
    ("prefrontal", Some("0.1.6")),
    ("fusiform", Some("0.1.3")),
    ("motor", Some("0.1.0")),
    ("broca", None),
    ("basal", None),
    ("astrocyte", None),
    ("occipital", None),
    ("claustrum", None),
];

/// Check after all the parts have said what's here. Only a new plan uses this
/// requirement: an existing run must be able to finish or take its data back.
pub(super) async fn check(
    host: &Local,
    plan: &Plan,
    installed: &BTreeMap<String, Installed>,
) -> Result<(), Refusal> {
    let rows = MINIMUM
        .into_iter()
        .filter(|(id, _)| *id == BACKUP || plan.module(id).is_some() || undeclared(plan, id))
        .filter_map(|(id, minimum)| installed.get(id).map(|local| (id, minimum, local)))
        .collect::<Vec<_>>();
    let catalog = host
        .client
        .catalog_snapshot(None)
        .await
        .map_err(super::control::explain)?;
    let versions: BTreeMap<_, _> = catalog
        .modules
        .into_iter()
        .filter_map(|row| row.module_version.map(|version| (row.module_id, version)))
        .collect();
    let old = rows.into_iter().filter_map(|(id, minimum, local)| {
        let version = versions.get(id).map(String::as_str).or_else(|| {
            let release = local.release.as_ref()?;
            host.is_listed(local, release)
                .then_some(release.version.as_str())
        });
        let good = minimum.is_some_and(|minimum| compatible(version, minimum));
        (!good || undeclared(plan, id)).then_some(id)
    });
    refuse_old(old.chain(without_a_row(plan)))
}

fn undeclared(plan: &Plan, id: &str) -> bool {
    let left_out = |row: &LeftOut| row.module == id && row.code == NOT_DECLARED;
    plan.left_out.iter().any(left_out)
}

/// A part of CortexKit that the table doesn't know, for example a new one.
fn without_a_row(plan: &Plan) -> impl Iterator<Item = &str> {
    plan.modules
        .iter()
        .filter(|row| !row.entries.is_empty())
        .map(|row| row.module.as_str())
        .filter(|id| subc_daemon::cortexkit_modules::display_name(id).is_some())
        .filter(|id| MINIMUM.iter().all(|(known, _)| known != id))
}

fn compatible(version: Option<&str>, minimum: &str) -> bool {
    let minimum = Version::parse(minimum).expect("valid built-in minimum version");
    version
        .and_then(|version| Version::parse(version).ok())
        .is_some_and(|version| !version.cmp_precedence(&minimum).is_lt())
}

fn refuse_old<'a>(ids: impl Iterator<Item = &'a str>) -> Result<(), Refusal> {
    let parts: Vec<_> = ids.map(part_name).collect();
    if parts.is_empty() {
        return Ok(());
    }
    let mut cause = Cause::new("update_first", "update").with_module("ck");
    cause.values.insert(
        "parts".into(),
        CauseValue::names(parts.iter().map(String::as_str), parts.len() as u64),
    );
    Err(Refusal {
        message: format!(
            "Update these parts first: {}. Run ck upgrade, then start this again.",
            parts.join(", ")
        )
        .into(),
        causes: vec![cause],
        ..Refusal::new("update_first", "")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_minimum_versions_follow_semver_including_prereleases() {
        for (part, version, expected) in [
            ("entorhinal", Some("0.1.186"), false),
            ("entorhinal", Some("0.1.187"), true),
            ("magic-context", Some("1.0.0-alpha3"), false),
            ("magic-context", Some("1.0.0-alpha4"), true),
            ("magic-context", Some("1.0.0"), true),
            ("cerebellum", Some("0.2.1"), false),
            ("cerebellum", Some("0.3.0"), true),
            ("plexus", Some("not-semver"), false),
            ("broca", Some("99.0.0"), false),
            ("engram", None, false),
            ("engram", Some("0.2.0+build"), true),
            ("motor", Some("0.1.0-alpha.1"), false),
            ("motor", Some("0.1.0"), true),
            ("another-part", Some("not-semver"), true),
        ] {
            let minimum = MINIMUM
                .iter()
                .find(|(id, _)| *id == part)
                .map(|(_, version)| *version);
            assert_eq!(
                minimum.is_none_or(|minimum| {
                    minimum.is_some_and(|minimum| compatible(version, minimum))
                }),
                expected,
                "{part} {version:?}"
            );
        }
    }

    #[test]
    fn restore_refuses_a_cortexkit_part_that_no_version_is_known_for() {
        let row = |module: &str, entries: &[&str]| cortexkit_restore::plan::PlanModule {
            module: module.into(),
            entries: entries.iter().map(|entry| (*entry).into()).collect(),
            ..Default::default()
        };
        let mut plan = Plan::default();
        plan.modules = vec![
            row("cerebellum", &["cerebellum/marks"]),
            row("colliculus", &["colliculus/store"]),
            row("insula", &[]),
            row("a-part-of-ones-own", &["a-part-of-ones-own/store"]),
        ];
        assert_eq!(without_a_row(&plan).collect::<Vec<_>>(), ["colliculus"]);
    }

    #[test]
    fn restore_refuses_a_part_with_data_that_declares_no_restore() {
        let left_out = |module: &str, code: &str| LeftOut {
            module: module.into(),
            code: code.into(),
            ..Default::default()
        };
        let mut plan = Plan::default();
        plan.left_out = vec![
            left_out("broca", NOT_DECLARED),
            left_out("astrocyte", "not_installed"),
        ];
        assert!(undeclared(&plan, "broca"));
        assert!(!undeclared(&plan, "astrocyte"));
        assert!(!undeclared(&plan, "basal"));
    }

    #[test]
    fn restore_minimum_versions_name_all_old_parts_together() {
        let refusal = refuse_old(["entorhinal", "broca"].into_iter()).unwrap_err();
        assert_eq!(refusal.to_string(), "Update these parts first: Fonsos and Projects, Model Runner. Run ck upgrade, then start this again.");
        let causes = serde_json::to_value(refusal.into_causes()).unwrap();
        assert_eq!(
            causes[0]["values"]["parts"]["names"],
            serde_json::json!(["Fonsos and Projects", "Model Runner"])
        );
    }
}
