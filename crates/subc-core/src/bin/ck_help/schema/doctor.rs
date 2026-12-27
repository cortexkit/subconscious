use super::{flag, value, CommandSpec, OptionSpec};

const VERBOSE: OptionSpec = flag("--verbose", "include every diagnostic note in plain text");
const REPORT: OptionSpec = value(
    "--report",
    "file",
    "save a private report with module log lines that can name folders and projects",
);
const FULL: OptionSpec = flag(
    "--full",
    "run deep checks one module at a time (up to 30 minutes each)",
);
const MODULE: OptionSpec = value("--module", "id", "check only this module (required)");
const FROM: OptionSpec = value(
    "--from",
    "file",
    "check the module named in a failure file first",
);
const EVIDENCE: OptionSpec = flag("--evidence", "include structured evidence in the stream");
const OWNER: OptionSpec = value(
    "--parent-window",
    "handle",
    "use this Windows owner window handle in decimal",
);
const FORGET: OptionSpec = flag("--forget", "remove the local rescue login and exit");
const ONLY: OptionSpec = value(
    "--only",
    "key@digest,...",
    "select fixes by owner/ID and SHA-256 digest (required)",
);
const SUBMIT: OptionSpec = value(
    "--submit",
    "digest",
    "ask for approval and file the saved send set with this digest (required)",
);

pub(super) const COMMANDS: &[CommandSpec] = &[
    command!(
        "doctor",
        "",
        "diagnose the stack, even when the CortexKit service is down",
        true,
        [
            VERBOSE,
            REPORT,
            FULL,
            value(
                "--subc",
                "file",
                "check a specific CortexKit service instead of the default"
            ),
        ],
        detail = "Without a mode, run checks and print a report without applying fixes."
    ),
    command!(
        "doctor --fix",
        "",
        "attempt an offered update undo or ask to apply module fixes",
        true,
        [VERBOSE, REPORT, FULL]
    ),
    command!(
        "doctor --fix --stream",
        "--json --only <key@digest,...>",
        "stream progress from selected fixes",
        true,
        [
            ONLY,
            EVIDENCE,
            OWNER,
            flag("--force", "allow selected risky fixes"),
        ]
    ),
    command!(
        "doctor --stream",
        "--json",
        "stream live check events as JSON lines",
        true,
        [FROM, EVIDENCE]
    ),
    command!(
        "doctor --full --stream",
        "--json --module <id>",
        "stream one module's full check, asking before a stop",
        true,
        [MODULE, EVIDENCE, OWNER]
    ),
    command!(
        "doctor --agent",
        "",
        "open the standalone rescue agent for the local stack",
        false,
        [FORGET]
    ),
    command!(
        "doctor --agent --stream",
        "",
        "stream rescue agent events as JSON lines",
        false,
        [FROM, OWNER]
    ),
    command!(
        "doctor --issue",
        "",
        "save sanitized module reports and ask before filing publicly",
        false,
        [REPORT]
    ),
    command!(
        "doctor --issue --preview",
        "--json",
        "save and print the issue send set without filing",
        true,
        [flag(
            "--words-stdin",
            "read the reporter's own words from stdin (up to 4,000 characters)"
        )]
    ),
    command!(
        "doctor --issue --stream",
        "--json --submit <digest>",
        "stream approval and filing progress for a saved send set",
        true,
        [SUBMIT, OWNER]
    ),
];
