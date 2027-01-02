use super::{flag, hidden_value, optional_value, value, CommandSpec, OptionSpec};
use subc_core::setup::installation_use::OWN_APPS_OFFERED;
use subc_core::stack::{RESTART_HELP, START_HELP, STOP_HELP};

const VERBOSE: OptionSpec = flag("--verbose", "show detailed outcomes and diagnostics");
const DRY_RUN: OptionSpec = flag(
    "--dry-run",
    "show the complete plan without applying changes",
);
const UNINSTALL: OptionSpec = flag("--uninstall", "remove the managed installation");
const COMPUTER: OptionSpec = value(
    "--with",
    "paired-computer",
    "exchange keys with this paired computer (required)",
);
const OWNER: OptionSpec = value(
    "--owner-pid",
    "pid",
    "give the positive process ID of the update owner (required)",
);
const UPDATE: OptionSpec = value("--update", "id", "give the update record ID (required)");
const TARGET: OptionSpec = value("--target", "target", "record the destination (required)");
const NEW: OptionSpec = value("--new", "path", "record the replacement path");
const MODULE: OptionSpec = value("--module", "id", "associate the step with a module ID");

const SETUP_OPTIONS: &[OptionSpec] = &[
    value(
        "--with",
        "component,...",
        "choose components by name instead of a positional component",
    ),
    flag("--choose", "choose which modules to add or remove"),
    // The vault's key in plain text, for installations that have such a file.
    hidden_value("--key-path"),
    DRY_RUN,
    VERBOSE,
    flag("--yes|-y", "skip the confirmation prompt"),
    value(
        "--safety-level",
        "open|balanced|careful|locked",
        "apply this level after setup; incompatible with --dry-run or --uninstall",
    ),
    flag("--first-computer", "set up this computer as the first one"),
    flag("--add-computer", "add this computer to an existing setup"),
    UNINSTALL,
    flag("--convert", "plan conversion for aft"),
    flag("--confirm", "apply the requested conversion"),
    // Keep this last: released builds take the schema without the final option.
    value(
        "--for",
        "alfonso|own-apps|both",
        "choose where to use CortexKit in a bare setup",
    ),
];

pub(super) const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        path: "restore",
        arguments: "",
        summary: "bring a computer's CortexKit back from its cloud backup",
        options: &[
            value("--backup", "id", "restore this backup, or show its plan, instead of choosing from the list"),
            flag("--list", "list computers with backups"),
            flag("--plan", "show what would come back without changing anything (needs --backup)"),
            flag("--stream", "with --plan: write JSON lines for an app"),
            optional_value("--status", "run", "show a restore without changing it; leave out the ID for the latest"),
            value("--continue", "run", "go on with a restore that stopped"),
            value("--stop", "run", "stop a restore where it can be continued or undone"),
            value("--undo", "run", "take a restore back"),
            value("--dismiss", "run", "stop showing a restore that ended"),
            flag("--key-stdin", "read 24 recovery words from a pipe"),
            flag("--without-key", "go on without saved sign-ins and keys"),
            value("--run", "run", "answer a request for an earlier key in this restore"),
        ],
        json: true,
        hidden: true,
        detail: "Without an option, choose a computer from the list and restore it here. You confirm it on this computer or on one of your devices.\n\nTaking a restore back also takes back work done with the restored data. An undo already underway continues without asking again.\n\nA restore, --continue, or --undo exits with code 1 if it stops or only partly finishes. A successful --stop exits with code 0.\n\nFor apps:\n  ck restore --key-stdin                give the account's recovery key\n  ck restore --key-stdin --run <run>    give an earlier key for this restore\n  ck restore --without-key --run <run>  go on without that earlier key\n\nGive the 24 words through a pipe, not in an argument. These forms print one JSON line, with or without --json. They do not start or resume the restore.",
    },
    CommandSpec {
        path: "setup",
        arguments: "[<component>]",
        summary: "plan and apply the managed CortexKit installation",
        options: if OWN_APPS_OFFERED {
            SETUP_OPTIONS
        } else {
            match SETUP_OPTIONS.split_last() {
                Some((_, legacy)) => legacy,
                None => &[],
            }
        },
        detail: "With no component specified, install CortexKit and the available standard components. On a computer with a desktop, also offer the Alfonso app. Add Remote Builds with ck setup motor or Chat Bots with ck setup wernicke, or select them in ck setup --choose. Explicit picks also install their requirements.",
        ..super::DEFAULT_SPEC
    },
    command!("setup operator-prompt", "", "set up Verify it's you on Linux, with administrator approval, or PowerShell 7 on Windows", false, [
        flag("--uninstall", "take back what this command set up"),
        flag("--stream", "ask in an app, which reads JSON lines"),
    ]),
    command!("setup share-keys", "--with <paired-computer>", "exchange deployment keys with a paired computer", false, [COMPUTER],
        detail = "Run this command on both computers after pairing."),
    command!("setup join", "", "add this computer to your others", true, [
        flag("--yes|-y", "show how to continue without prompting"),
    ], detail = "Shows a code that you scan with your phone, or type in Alfonso on another computer. Without such a device, sign in instead. An older CortexKit account program asks you to sign in and to pair. Steps already finished are skipped. With --yes, --json, or without an interactive terminal, print only a reminder."),

    command!("stack", "<command>", "stop, start, or check the stack", false, []),
    command!("stack stop", "", "stop the stack and wait for it to settle", true, [
        value("--timeout", "secs", "wait this long for the stop (default: 70 s)"),
    ], detail = STOP_HELP),
    command!("stack start", "", "start the stack and wait for health", true, [
        value("--timeout", "secs", "wait this long for health (default: 120 s)"),
    ], detail = START_HELP),
    command!("stack restart", "", "restart CortexKit and wait until it is healthy", true, [
        value("--timeout", "secs", "bound the start leg (default: 120 s)"),
    ], detail = RESTART_HELP),
    command!("stack status", "", "report stack status, even offline", true, [
        value("--timeout", "secs", "wait this long for a response (default: 2 s)"),
        flag("--quick", "don't look for what a setup left unfinished"),
    ]),

    command!("upgrade", "", "upgrade managed components", true, [
        DRY_RUN, VERBOSE,
        flag("--check", "report available updates without changing anything"),
        flag("--changes", "show all available changes in the terminal (requires --check)"),
        flag("--report", "print one update report (requires --check and --json)"),
        flag("--backup", "back up before the update"),
        flag("--no-backup", "don't back up before the update"),
    ], detail = "Use ck upgrade --stop <run id> before the update starts making changes.\n\nApplying an upgrade also sets up the local hub and registry on a lone computer, leaving paired computers alone."),
    command!("upgrade --clean-up", "", "delete the old programs of updates that have run well for a day", false, [], hidden = true),
    command!("upgrade --finish", "", "finish pending update work", false, [], hidden = true),
    command!("upgrade --last", "", "say how the newest update went", true, [
        flag("--verbose", "show the update's run ID as well"),
    ]),
    command!("upgrade --follow", "<run>", "print an update as JSON lines until it ends", false, []),
    command!("upgrade --stop", "<run id>", "stop a running update before it changes anything", true, []),
    command!("upgrade --stream", "", "update as a process of its own and print JSON lines", false, [
        value("--plan", "<digest>", "the plan_digest that the person approved"),
        flag("--backup", "back up before the update"),
        flag("--no-backup", "don't back up before the update"),
        value("--parent-window", "<handle>", "accepted for later use"),
    ]),
    CommandSpec {
        path: "upgrade --undo",
        arguments: "[--list | --forget]",
        summary: "restore the previous installation from a saved update",
        options: &[],
        json: true,
        hidden: true,
        detail: "--list lists saved updates without restoring them. --forget discards a saved update without restoring it.",
    },
    command!("upgrade --undo --list", "", "list saved updates without restoring them", true, [], hidden = true),
    command!("upgrade --undo --forget", "", "discard a saved update without restoring it", true, [], hidden = true),
    command!("upgrade --record-begin", "<title>", "start a private update record", false, [OWNER], hidden = true),
    command!("upgrade --record-current", "", "print the current private update record ID", false, [], hidden = true),
    command!("upgrade --record-step", "<kind>", "record a private update step by kind", false, [], hidden = true),
    command!("upgrade --record-step file", "", "record a file replacement or removal", false, [
        UPDATE, OWNER, TARGET, NEW, MODULE,
        flag("--remove", "record a removal instead of providing --new"),
        value("--role", "binary|format-map", "describe what the file contains"),
    ]),
    command!("upgrade --record-step bundle", "", "record a bundle replacement", false, [UPDATE, OWNER, TARGET, NEW]),
    command!("upgrade --record-step store", "", "record a saved copy of a store", false, [
        UPDATE, OWNER, MODULE,
        value("--store", "path", "give the destination store path (required)"),
        value("--snapshot", "path", "give the saved copy's path (required)"),
    ]),
    command!("upgrade --record-step activation", "", "record a program activation", false, [UPDATE, OWNER, TARGET]),
    command!("upgrade --record-done", "<index>", "mark an update step complete", false, [UPDATE, OWNER], hidden = true),
    command!("upgrade --record-end", "", "finish a private update record", false, [UPDATE], hidden = true),
];

pub(super) const CONNECT: &[CommandSpec] = if OWN_APPS_OFFERED {
    &[
        CommandSpec {
            path: "connect",
            arguments: "[opencode|pi …]",
            summary: "show which of your apps use CortexKit",
            options: &[
                flag("--report", "show what was left behind"),
                flag("--clean-up", "delete what only the old plugins used"),
                flag("--yes", "continue without a terminal question"),
                value(
                    "--search",
                    "small-model|local-engine",
                    "choose search by meaning",
                ),
                value(
                    "--wait",
                    "minutes",
                    "wait for open apps (default: 10 minutes)",
                ),
            ],
            json: true,
            hidden: false,
            detail: "ck connect opencode switches OpenCode to the CortexKit plugin.",
        },
        CommandSpec {
            path: "disconnect",
            arguments: "opencode|pi …",
            summary: "switch back to the old plugins",
            options: &[
                flag("--yes", "continue without a terminal question"),
                value(
                    "--wait",
                    "minutes",
                    "wait for open apps (default: 10 minutes)",
                ),
            ],
            json: true,
            hidden: false,
            detail: "ck disconnect opencode switches it back to what was there before.\n\nExit codes: 0 finished or unchanged, 2 usage, 3 service unavailable, 4 incomplete, 5 apps still open, 130 interrupted.",
        },
    ]
} else {
    &[]
};
