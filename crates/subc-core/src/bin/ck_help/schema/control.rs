use super::{flag, hidden_flag, value, CommandSpec, OptionSpec};

const VERBOSE: OptionSpec = flag("--verbose", "include diagnostic detail");
const WAIT: OptionSpec = flag(
    "--wait",
    "follow the action until it settles, even when piped",
);
const NO_WAIT: OptionSpec = flag("--no-wait", "return at the acknowledgement");
const FROM: OptionSpec = value(
    "--from",
    "state",
    "do nothing unless the state is still this one: copied or replaced",
);
const REPLACED_AT: OptionSpec = value(
    "--replaced-at",
    "ms",
    "with --from replaced, the time of that replacement",
);
const MACHINE_STREAM: OptionSpec = flag(
    "--stream",
    "with --json, print one JSON object a line for a program, and read its answers from stdin",
);
const LINES: OptionSpec = value("-n", "count", "limit the number of retained lines");

pub(super) const COMMANDS: &[CommandSpec] = &[
    command!("mcp", "[<command>]", "list outside apps and their tool groups", true, []),
    command!("mcp replace", "<app> <group>[,<group>...]", "use CortexKit's tools for whole groups", true, []),
    command!("mcp give-back", "<app> [<group>...]", "restore the app's own tools for whole groups", true, []),
    command!("app", "<command>", "open desktop apps and manage trusted development builds", false, []),
    command!("app open", "<app>", "ask the local CortexKit service to open an installed desktop app", true, [
        value("--after-setup", "<id>", "check and open the app that a first install just placed; <id> comes from its setup stream"),
        flag("--bootstrap-desktop", "used by the downloaded Alfonso: hand over to the installed ck")]),
    command!("app place-waiting", "", "install the new version of Alfonso that waits until Alfonso is closed", true, [
        flag("--wait", "go on in the background for up to two minutes, until Alfonso is closed"),
        flag("--reopen", "open Alfonso afterwards"),
        value("--helper", "id", "used by ck itself: the background process that --wait starts")]),
    command!("app trust", "<app-path>", "trust a development build after you verify it's you", true, []),
    command!("app trusted", "", "list trusted development builds", true, []),
    command!("app untrust", "<build>", "remove a trusted build: its CDHash on macOS, its checksum or path elsewhere", true, []),

    command!("config", "<command>", "plan, apply, and inspect service configuration changes", false, [],
        detail = "Plans only prepare a view. Apply its digest to request approval on a trusted surface."),
    command!("config status", "", "say whether settings protection is on and what waits for your approval", true, []),
    command!("config protect", "on|off", "turn settings protection on or off", true, []),
    command!("config approvers", "[allow|remove <id or name>]", "show, allow or remove the devices that may approve on this computer", true, [],
        detail = "Allow asks whether it's you. Remove asks nothing."),
    command!("config approvers start-anew", "", "empty that list after Connected Devices gave this computer a new identity", true, [],
        detail = "It asks whether it's you. Without a new identity it asks nobody and changes nothing."),
    command!("config show", "<module>", "show a module's settings, where each value comes from, and what its last update means", true, []),
    command!("config fleet", "[<module>]", "show settings for all computers and what this computer uses", true, []),
    command!("config plan", "", "prepare a configuration change plan", true, []),
    command!("config apply", "<digest>", "request approval and apply the plan with this digest", true, []),
    command!("config approve-program", "<module>", "approve a changed program of your own module", true, []),
    command!("config revert", "<digest>", "restore approved settings files covered by a pending capture plan", true, []),
    command!("config stamp", "", "prepare a plan to turn settings protection on", true, []),
    command!("config unstamp", "", "prepare a plan to turn settings protection off", true, []),
    command!("config history", "", "list approved configuration generations", true, []),
    command!("config rollback", "<generation>", "prepare a plan to restore an approved configuration generation", true, []),
    command!("config place-program", "<module> <path> <sha256> [<manifest-json>]", "place a module program for development", true, [],
        detail = "Requires the service's dev-placement feature."),

    command!("safety", "", "show the current safety level and any differences", true, []),
    command!("safety set", "<open|balanced|careful|locked>", "apply a safety level", true, [],
        detail = "The CortexKit service decides whether the change needs approval."),

    command!("daemon", "[<command>]", "inspect, triage, lint, or upgrade the CortexKit service", true, [VERBOSE],
        detail = "With no command, show the status of the running CortexKit service."),
    command!("daemon announce-restart", "", "tell the CortexKit service a restart is coming", true, [VERBOSE], hidden = true),
    command!("daemon lint", "[<config-file>]", "check configuration and manifests without a running CortexKit service", false, [VERBOSE]),
    command!("daemon triage", "", "inspect the local run directory without contacting the CortexKit service", true, [VERBOSE]),
    command!("daemon upgrade", "--in-place", "replace the CortexKit service with the executable at its startup path", true, [
        flag("--in-place", "use the executable path of the running CortexKit service (required; Linux and macOS)"),
        VERBOSE,
    ]),

    command!("hub", "<command>", "show or change your main computer", false, []),
    command!("hub move", "<computer>", "make a computer the main computer, by name or fingerprint", true, [
        value("--wait", "minutes", "wait this long for progress (default: 15 minutes)"),
    ], detail = "The move continues after ck exits."),
    command!("hub join", "<computer> | --cancel", "use another computer as the main computer of this one", true, [
        flag("--cancel", "cancel a pending join instead"),
        flag("--stream", "print one JSON object a line for a program, and read its answers from stdin"),
        flag("--yes-if-empty", "with --stream, don't ask if this computer has nothing of its own"),
        flag("--resume", "with --stream and no computer, go on with a join that waits or runs"),
        hidden_flag("--after-pairing"),
    ], detail = "Use a computer name or fingerprint. Review the report before confirming."),
    command!("hub join --cancel", "", "cancel a pending join", true, [VERBOSE]),
    command!("hub status", "", "show which computer is the main computer", true, []),
    command!("hub help", "[windows-roaming]", "show this help or Windows recovery steps", false, []),
    command!("hub help windows-roaming", "", "recover message bus data from the Windows Roaming folder", false, []),

    command!("machine", "[<command>]", "say which computer counts after CortexKit was copied, and show this computer's ID", true, [VERBOSE],
        detail = "With no command, say whether this CortexKit was copied from another computer and what you can do."),
    command!("machine replaces-old", "", "let this computer replace the old one that CortexKit was copied from", true, [
        FROM, REPLACED_AT, MACHINE_STREAM, VERBOSE,
    ], detail = "Checks first that your saved keys open here. Run it again if it was cut off."),
    command!("machine use-again", "", "use this computer again after another one took its place (not possible yet)", true, [
        FROM, REPLACED_AT, MACHINE_STREAM, VERBOSE,
    ], detail = "Checks first that your saved keys open here. Run it again if it was cut off."),
    command!("machine keep-both", "", "keep both computers after CortexKit was copied (not possible yet)", false, [VERBOSE]),
    command!("machine undecide", "", "take back a choice that isn't finished", true, [VERBOSE]),
    command!("machine show", "", "compare the stored machine ID with the ID of the running CortexKit service", true, [VERBOSE]),
    command!("machine adopt", "<id>", "restore a machine ID (32 lowercase hexadecimal digits)", true, [
        flag("--force", "write the ID even if the service is running"), VERBOSE,
    ], detail = "The new identity takes effect the next time the CortexKit service starts."),

    command!("backup", "[<command>]", "see, turn on or pause the cloud backup of this computer", true, [VERBOSE],
        detail = "With no command, say whether backup is on, when the last backup was made, how much of the limit is used, and what to do next."),
    command!("backup on", "", "turn on the cloud backup, or go on with a paused one", false, [
        value("--limit", "GB", "how much the backups can take, from 1 to 50 GB (default: 50)"),
        flag("--yes", "answer the question beforehand, for example in a script"), VERBOSE,
    ], detail = "Says first what happens, and asks. If your account already has backups, it asks your other computers to let this one in."),
    command!("backup off", "", "pause the cloud backup; the backups made so far stay", false, [VERBOSE]),
    command!("backup now", "", "make a backup at once and show how far it is", false, [VERBOSE]),

    command!("module", "<command>", "inspect and control supervised modules", false, [],
        detail = "exit codes:\n  1  operation refused or failed (including read-only timeout)\n  4  mutating operation timed out; outcome unknown, verify before retrying"),
    command!("module check-script", "<file>", "check a script with the installed runner", false, [
        value("--runtime", "bun|python", "override the runtime chosen from the file extension"),
    ]),
    command!("module list", "", "list modules, state, and health", true, [VERBOSE]),
    command!("module status", "<id>", "show one module in detail", true, [VERBOSE]),
    command!("module resources", "", "show live resource use for all modules", true, []),
    command!("module profile", "<id>", "sample one module's process", true, [
        value("--seconds", "seconds", "sample for 1 to 10 seconds (default: 1)"),
    ]),
    command!("module logs", "[<id>]", "show one module's retained logs, or list all log files", true, [
        flag("-f", "follow new events"), LINES,
        value("--since", "duration", "show recent events (for example 10m or 2h)"),
        value("--tag", "tag", "show one canonical tag"),
        value("--level", "level", "show this level and more severe levels"),
        value("--lane", "source", "select module, stderr, daemon, or a harness lane"),
    ]),
    command!("module stderr", "<id>", "show retained stderr for one module", true, [LINES]),
    command!("module terminals", "<id>", "show retained terminal exits for one module", true, [VERBOSE]),
    command!("module restart", "<id>", "drain and restart a module", true, [
        flag("--now", "restart without waiting for in-flight requests"),
        value("--drain-ms|--drain-timeout-ms", "ms", "set this restart's in-flight request deadline"),
        WAIT, NO_WAIT,
        flag("--swap", "start the replacement before draining the old process; requires safe overlap"),
        value("--ready-ms", "ms", "set the replacement's readiness deadline with --swap"),
    ]),
    command!("module stop", "<id>", "disable and stop a module until it is started again", true, [
        WAIT, NO_WAIT,
        flag("--for-update", "tell callers the module is coming back while its program is replaced"),
        value("--within", "duration", "with --for-update, how long callers are told to wait (default: 10m, at most 30m)"),
    ]),
    command!("module start", "<id>", "enable and start a module", true, [WAIT, NO_WAIT]),
    command!("module rescan", "", "reread service configuration and reconcile the module set", true, [
        flag("--dry-run", "preview reconciliation without applying changes"),
    ]),
    command!("module release", "<id>", "release a removed module's reserved ID", true, []),
];
