use super::{flag, value, CommandSpec};

const VERBOSE: super::OptionSpec = flag("--verbose", "include diagnostic detail");

pub(super) const COMMANDS: &[CommandSpec] = &[
    command!("activity", "", "show consequential Fonso and module events", true, [
        value("--agent", "id", "match the service-stamped Fonso ID"),
        value("--project", "path", "match the service-stamped project root"),
        value("--module", "id", "match the recording module"),
        value("--kind", "kind", "match an event kind"),
        value("--since-ms", "ms", "include events at or after this Unix time in milliseconds"),
        value("--until-ms", "ms", "include events at or before this Unix time in milliseconds"),
        value("--limit", "count", "limit the initial query (default: 100)"),
        flag("--follow|-f", "keep showing new events that match the filters"),
    ], detail = "Times in the table are UTC. With --json, follow prints one entry per line."),
    command!("catalog", "[<module-id>]", "show what is registered on the wire", true, [VERBOSE],
        detail = "Omit the ID to list all registrations. This is not the supervised roster."),
    command!("health", "[<module-id>]", "show module health", true, [
        flag("--verbose", "show the complete metrics tree for a module"),
    ], detail = "Without an ID, read cached health for all supervised modules. With an ID, probe that module."),
    command!("provenance", "<module-id>", "show service-attested and module-declared build and process facts", true, [VERBOSE]),
    command!("quota", "[<provider-id>]", "show AI-provider quota and usage windows", true, [
        flag("--verbose", "include unavailable accounts, but omit accounts without a quota plan"),
        flag("--redact", "hide emails and organization names; not with --json"),
    ]),
    command!("routes", "[<module-id>]", "show live route consumers for a module or the whole service", true, [VERBOSE]),
];
