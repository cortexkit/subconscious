//! A made-up update of four parts, for the recorded samples.

use super::*;

pub(in crate::setup) const DIGEST: &str =
    "7d1f0c5e9a3b48c2be6f1a0d94e75c3862fb1d0ea7c94b53d8e2f60a1b7c9d34";

fn part(component: Component, from: &str, to: &str, megabytes: u64) -> Part {
    let name = match component {
        Component::Core => "CortexKit",
        component => part_plain_name(component),
    };
    let (module_id, finish) = match component {
        Component::Core => (Some("subconscious"), "service_restart"),
        Component::AlfonsoDesktop => (None, "app_restart"),
        component => (component.module_id(), "module_restart"),
    };
    let label = match component {
        Component::Core => "ck-subc",
        Component::Mc => "ck-mc",
        Component::Claustrum => "ck-claustrum",
        _ => component.label(),
    };
    Part {
        component: component.label().into(),
        name: name.into(),
        module_id: module_id.map(str::to_owned),
        from: Some(from.into()),
        to: to.into(),
        finish: finish.into(),
        notes_url: (component == Component::Core).then(|| {
            format!("https://github.com/cortexkit/subconscious/releases/tag/subc-core-v{to}")
        }),
        download_bytes: megabytes * 1024 * 1024,
        labels: vec![label],
    }
}

/// CortexKit itself, two modules and the app.
pub(in crate::setup) fn preview() -> UpgradePreview {
    UpgradePreview {
        digest: DIGEST.into(),
        parts: vec![
            part(Component::Core, "0.25.12", "0.26.0", 40),
            part(Component::Mc, "0.49.0", "0.50.0", 37),
            part(Component::Claustrum, "0.6.0", "0.6.1", 12),
            part(Component::AlfonsoDesktop, "0.1.0", "0.2.0", 60),
        ],
        assets: Vec::new(),
        version: Some("0.26.0".into()),
        held: Vec::new(),
        needs_approval: Vec::new(),
        still_to_do: Vec::new(),
    }
}

pub(in crate::setup) fn preview_with_core_programs() -> UpgradePreview {
    let mut preview = preview();
    preview.parts[0].labels.extend(["ck-nats-server", "ck"]);
    preview
}
