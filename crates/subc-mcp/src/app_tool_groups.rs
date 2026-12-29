//! Shared tool-group capability table for the gateway and the command line.

use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Group {
    Files,
    Commands,
    Search,
}

impl Group {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "files" => Some(Self::Files),
            "commands" => Some(Self::Commands),
            "search" => Some(Self::Search),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Commands => "commands",
            Self::Search => "search",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ToolGroupApp {
    pub name: &'static str,
    pub display_name: &'static str,
    pub read_group: Group,
    pub replacement: Replacement,
    pub reloads_settings: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Replacement {
    Deny {
        files: &'static [&'static str],
        commands: &'static [&'static str],
        search: &'static [&'static str],
    },
    ShellFeature,
    None,
}

pub const APPS: &[ToolGroupApp] = &[
    // Claude Code 2.1.358 (released 2026-12-24), docs checked 2026-12-29:
    // https://code.claude.com/docs/en/tools-reference#glob-tool-behavior
    // https://code.claude.com/docs/en/settings-reference#permissions-deny
    // https://code.claude.com/docs/en/settings#when-edits-take-effect
    // https://code.claude.com/docs/en/claude-directory
    ToolGroupApp {
        name: "claude-code",
        display_name: "Claude Code",
        read_group: Group::Files,
        reloads_settings: true,
        replacement: Replacement::Deny {
            files: &["Read", "Edit", "Write", "NotebookEdit"],
            commands: &["Bash", "PowerShell", "Monitor"],
            search: &["Grep", "Glob"],
        },
    },
    // Codex CLI 0.180.0 (released 2026-12-23), docs checked 2026-12-29:
    // https://developers.openai.com/codex/config-basic
    // https://developers.openai.com/codex/config-advanced
    // https://developers.openai.com/codex/cli/reference (feature edits apply to future sessions)
    // `shell_tool` gates execution but not the model's `apply_patch` tool:
    // https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/spec_plan.rs
    ToolGroupApp {
        name: "codex",
        display_name: "Codex",
        read_group: Group::Search,
        replacement: Replacement::ShellFeature,
        reloads_settings: false,
    },
    // Cursor CLI 2026.12.23-045d656, docs checked 2026-12-29. No replacement:
    // https://cursor.com/docs/cli/reference/permissions
    ToolGroupApp {
        name: "cursor",
        display_name: "Cursor",
        read_group: Group::Files,
        replacement: Replacement::None,
        reloads_settings: false,
    },
];

pub fn for_harness(harness: &str) -> Option<&'static ToolGroupApp> {
    let name = harness.to_ascii_lowercase();
    let name = name.strip_prefix("mcp:").unwrap_or(&name);
    APPS.iter().find(|app| app.name == name)
}

impl ToolGroupApp {
    pub fn supports(&self, group: Group) -> bool {
        match self.replacement {
            Replacement::Deny { .. } => true,
            Replacement::ShellFeature => group != Group::Files,
            Replacement::None => false,
        }
    }

    pub fn coupled(&self, native_windows: bool) -> bool {
        match self.replacement {
            Replacement::Deny { .. } => !native_windows,
            Replacement::ShellFeature => true,
            Replacement::None => false,
        }
    }
}

pub fn resolve<'a>(
    app: Option<&ToolGroupApp>,
    requested: &'a [String],
    native_windows: bool,
) -> (BTreeSet<Group>, BTreeSet<&'a str>) {
    let mut groups = BTreeSet::new();
    let mut ignored = BTreeSet::new();
    for name in requested {
        match Group::parse(name).filter(|group| app.is_some_and(|app| app.supports(*group))) {
            Some(group) => {
                groups.insert(group);
            }
            None => {
                ignored.insert(name.as_str());
            }
        }
    }
    if app.is_some_and(|app| app.coupled(native_windows))
        && groups.contains(&Group::Commands) != groups.contains(&Group::Search)
    {
        for group in [Group::Commands, Group::Search] {
            if groups.remove(&group) {
                ignored.insert(group.name());
            }
        }
    }
    (groups, ignored)
}
