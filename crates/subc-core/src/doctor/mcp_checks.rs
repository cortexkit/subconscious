use super::{Finding, Layer, Severity};
use crate::mcp_apps::{
    self,
    groups::{self, Group},
    SETTINGS_MODULE,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) fn findings(effective: &Value) -> Vec<Finding> {
    let mut findings = Vec::new();
    if let Some(harnesses) = effective.get("harness").and_then(Value::as_object) {
        for (harness, overlay) in harnesses {
            let Some(replacements) = overlay.get("replace_groups").and_then(Value::as_array) else {
                continue;
            };
            let requested: Vec<_> = replacements
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let (_, ignored) =
                groups::resolve(groups::for_harness(harness), &requested, cfg!(windows));
            if !ignored.is_empty() {
                let names = ignored.iter().copied().collect::<Vec<_>>().join(", ");
                findings.push(Finding::new(
                    "mcp.replacement_ignored", Layer::Module, Severity::Warning,
                    format!("CortexKit ignored these tool groups for {harness}: {names}. Run ck mcp to see which groups you can replace."),
                    json!({"app": harness, "groups": ignored}),
                ).for_module(SETTINGS_MODULE));
            }
        }
    }
    for app in groups::APPS {
        if ![Group::Files, Group::Commands, Group::Search]
            .into_iter()
            .any(|group| app.supports(group))
        {
            continue;
        }
        let requested = mcp_apps::requested(effective, app.name);
        let (replaced, _) = groups::resolve(Some(app), &requested, cfg!(windows));
        let Ok(path) = mcp_apps::replace_file(app) else {
            continue;
        };
        let Ok(disabled) = mcp_apps::app_groups_disabled(app, &path) else {
            continue;
        };
        if let Some(finding) = disagreement(app, &replaced, &disabled, cfg!(windows)) {
            findings.push(finding);
        }
    }
    findings
}

fn disagreement(
    app: &groups::ToolGroupApp,
    replaced: &BTreeSet<Group>,
    disabled: &BTreeSet<Group>,
    windows: bool,
) -> Option<Finding> {
    let mut fix = replaced
        .symmetric_difference(disabled)
        .copied()
        .collect::<BTreeSet<_>>();
    if fix.is_empty() {
        return None;
    }
    if app.coupled(windows)
        && [Group::Commands, Group::Search]
            .iter()
            .any(|group| fix.contains(group))
    {
        fix.extend([Group::Commands, Group::Search]);
    }
    let groups =
        |which: &BTreeSet<Group>| which.iter().map(|group| group.name()).collect::<Vec<_>>();
    let command = format!("ck mcp replace {} {}", app.name, groups(&fix).join(","));
    let both: BTreeSet<_> = replaced.difference(disabled).copied().collect();
    let neither: BTreeSet<_> = disabled.difference(replaced).copied().collect();
    Some(Finding::new(
        "mcp.replacement_disagrees", Layer::Module, Severity::Warning,
        format!("CortexKit and {} do not agree on which tools to use. Run {command} to use CortexKit's tools for these groups.", app.name),
        json!({"app": app.name, "both": groups(&both), "neither": groups(&neither), "command": command}),
    ).for_module(SETTINGS_MODULE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_disagreement_names_both_directions_in_one_finding() {
        let app = groups::for_harness("claude-code").unwrap();
        let finding =
            disagreement(app, &[Group::Files].into(), &[Group::Search].into(), false).unwrap();
        assert_eq!(
            finding.evidence,
            json!({"app":"claude-code", "both":["files"], "neither":["search"], "command":"ck mcp replace claude-code files,commands,search"})
        );
        let files = [Group::Files].into();
        assert!(disagreement(app, &files, &files, true).is_none());
    }
}
