use super::{flag, hidden_flag, value, CommandSpec, OptionSpec};

const VERBOSE: OptionSpec = flag("--verbose", "include diagnostic detail");
const WAIT: OptionSpec = flag(
    "--wait",
    "follow the action until it settles, even when piped",
);
const NO_WAIT: OptionSpec = flag("--no-wait", "return at the acknowledgement");
const LINES: OptionSpec = value("-n", "count", "limit the number of retained lines");

pub(super) const COMMANDS: &[CommandSpec] = &[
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
    command!("config show", "<module>", "show a module's settings, where each value comes from, and what its last update means", true, []),
    command!("config fleet", "[<module>]", "show settings for all computers and what this computer uses", true, []),
    command!("config plan", "", "prepare a configuration change plan", true, []),
    command!("config apply", "<digest>", "request approval and apply the plan with this digest", true, []),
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

    command!("hub", "<command>", "move, join, or inspect the message-bus hub", false, []),
    command!("hub move", "<computer>", "move the hub to a computer by name or fingerprint", true, [
        value("--wait", "minutes", "wait this long for progress (default: 15 minutes)"),
    ], detail = "The move continues after ck exits."),
    command!("hub join", "<computer> | --cancel", "join a hub on another computer", true, [
        flag("--cancel", "cancel a pending join instead"),
        flag("--stream", "print one JSON object a line for a program, and read its answers from stdin"),
        flag("--yes-if-empty", "with --stream, don't ask if this computer has nothing of its own"),
        flag("--resume", "with --stream and no computer, go on with a join that waits or runs"),
        hidden_flag("--after-pairing"),
    ], detail = "Use a computer name or fingerprint. Review the report before confirming."),
    command!("hub join --cancel", "", "cancel a pending hub join", true, [VERBOSE]),
    command!("hub status", "", "show which computer is the hub", true, []),
    command!("hub help", "[windows-roaming]", "show hub help or Windows recovery steps", false, []),
    command!("hub help windows-roaming", "", "recover a message hub store from the Windows Roaming folder", false, []),

    command!("machine", "<command>", "show or restore this machine's ID", false, [VERBOSE]),
    command!("machine show", "", "compare the stored machine ID with the ID of the running CortexKit service", true, [VERBOSE]),
    command!("machine adopt", "<id>", "restore a machine ID (32 lowercase hexadecimal digits)", true, [
        flag("--force", "write the ID even if the service is running"), VERBOSE,
    ], detail = "The new identity takes effect the next time the CortexKit service starts."),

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

    command!("policy-root", "<command>", "inspect or prepare changes to the Fonso policy root", false, [], hidden = true),
    command!("policy-root show", "", "show the active policy root", true, []),
    command!("policy-root set", "", "prepare a plan to set the policy root", true, [
        value("--vault-key", "name", "select a key stored in the vault"),
        value("--public-key", "hex", "use a 64-digit lowercase hexadecimal public key"),
        value("--key-id", "hex", "give the matching 16-digit lowercase hexadecimal key ID"),
    ], detail = "Use either --vault-key or both --public-key and --key-id. Apply the plan digest with ck config apply."),
    command!("policy-root recover", "", "prepare a plan to recover the policy root", true, [
        value("--body", "file", "read the signed recovery body from this file (required)"),
    ], detail = "Apply the plan digest with ck config apply."),
];
