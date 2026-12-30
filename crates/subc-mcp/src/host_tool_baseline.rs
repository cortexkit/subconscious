use super::app_tool_groups::{Group, ToolGroupApp};
use std::collections::BTreeSet;

fn host_groups(tags: &[String]) -> impl Iterator<Item = &str> {
    tags.iter().filter_map(|tag| {
        let name = tag.split_once(':').map_or(tag.as_str(), |(_, tag)| tag);
        let name = name.strip_prefix("host_group.")?;
        let name = name.split_once('/').map_or(name, |(group, _)| group);
        (!name.is_empty()).then_some(name)
    })
}

pub(super) fn allowed(
    tags: &[String],
    app: Option<&ToolGroupApp>,
    replaced: &BTreeSet<Group>,
) -> bool {
    let mut groups = BTreeSet::new();
    for name in host_groups(tags) {
        let Some(group) = Group::parse(name) else {
            return false;
        };
        groups.insert(group);
    }
    if groups.contains(&Group::Files) && groups.contains(&Group::Search) {
        match app.map(|app| app.read_group) {
            Some(Group::Search) => groups.remove(&Group::Files),
            Some(Group::Files) => groups.remove(&Group::Search),
            _ => false,
        };
    }
    groups.is_subset(replaced)
}
