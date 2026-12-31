//! Command paths, usage and option spelling shared by the dispatcher and its CLI tests.

pub(crate) struct OptionSpec {
    pub(crate) names: &'static str,
    pub(crate) value: Option<&'static str>,
    /// The option also works alone.
    pub(crate) value_optional: bool,
    pub(crate) summary: &'static str,
    /// Accepted, but in no help text.
    pub(crate) hidden: bool,
}

impl OptionSpec {
    pub(crate) fn matches(&self, name: &str) -> bool {
        self.names.split('|').any(|alias| alias == name)
    }
}

pub(crate) const fn flag(names: &'static str, summary: &'static str) -> OptionSpec {
    OptionSpec {
        names,
        value: None,
        value_optional: false,
        summary,
        hidden: false,
    }
}

pub(crate) const fn value(
    names: &'static str,
    argument: &'static str,
    summary: &'static str,
) -> OptionSpec {
    OptionSpec {
        names,
        value: Some(argument),
        value_optional: false,
        summary,
        hidden: false,
    }
}

pub(crate) const fn optional_value(
    names: &'static str,
    argument: &'static str,
    summary: &'static str,
) -> OptionSpec {
    OptionSpec {
        value_optional: true,
        ..value(names, argument, summary)
    }
}

/// An option that only `ck` itself passes on.
pub(crate) const fn hidden_flag(names: &'static str) -> OptionSpec {
    OptionSpec {
        names,
        value: None,
        value_optional: false,
        summary: "",
        hidden: true,
    }
}

/// An option with a value that only those use who know it from an earlier version.
pub(crate) const fn hidden_value(names: &'static str) -> OptionSpec {
    OptionSpec {
        names,
        value: Some("value"),
        value_optional: false,
        summary: "",
        hidden: true,
    }
}

pub(crate) struct CommandSpec {
    pub(crate) path: &'static str,
    pub(crate) arguments: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) options: &'static [OptionSpec],
    pub(crate) json: bool,
    pub(crate) hidden: bool,
    pub(crate) detail: &'static str,
}

pub(crate) const VERSION: &str = "--version|-V";
pub(crate) const HELP: &str = "--help|-h";

pub(crate) const GLOBALS: &[OptionSpec] = &[
    value("--subc", "file", "use a specific service connection file"),
    flag("--json", "use JSON output for commands that support it"),
    flag(
        "--verbose",
        "include diagnostic detail and complete metrics",
    ),
    flag(HELP, "show help"),
    flag(VERSION, "print the installed ck version"),
];

pub(crate) const ROOT: CommandSpec = CommandSpec {
    path: "",
    arguments: "[<command> [<args>]]",
    summary: "CortexKit operator CLI",
    options: GLOBALS,
    json: false,
    hidden: false,
    detail: "Run 'ck <command> --help' for the options at that level.\nPut any module command options after its name; ck passes those arguments through.",
};

macro_rules! command {
    ($path:literal, $arguments:literal, $summary:literal, $json:literal,
        [$($option:expr),* $(,)?] $(, detail = $detail:expr)? $(, hidden = $hidden:literal)?) => {
        CommandSpec {
            path: $path,
            arguments: $arguments,
            summary: $summary,
            json: $json,
            options: &[$($option),*],
            $(detail: $detail,)?
            $(hidden: $hidden,)?
            ..super::DEFAULT_SPEC
        }
    };
}

const DEFAULT_SPEC: CommandSpec = CommandSpec { detail: "", ..ROOT };

#[path = "schema/control.rs"]
mod control;
#[path = "schema/doctor.rs"]
mod doctor;
#[path = "schema/inspect.rs"]
mod inspect;
#[path = "schema/installation.rs"]
mod installation;

const GENERAL: &[CommandSpec] = &[
    CommandSpec {
        path: "help",
        arguments: "[<command> [<subcommand>]]",
        summary: "show help for a command",
        options: &[],
        json: false,
        hidden: false,
        detail: "With no command, show the top-level help.",
    },
    CommandSpec {
        path: "__install-bootstrap",
        arguments: "<archive-sha256> <version>",
        summary: "place ck from a verified installer archive",
        options: &[],
        json: false,
        hidden: true,
        detail: "Run only from the installer's private extraction directory.",
    },
];

pub(crate) const COMMANDS: &[&[CommandSpec]] = &[
    GENERAL,
    inspect::COMMANDS,
    control::COMMANDS,
    doctor::COMMANDS,
    installation::COMMANDS,
    installation::CONNECT,
];
