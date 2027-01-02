use super::ck_external::{external_domain_candidates, probe_external_domains, ExternalDomain};
use super::connect_cli::OFFERED as CONNECT_OFFERED;
use super::{
    activity, app_cli, backup_cli, ck_hub, config_cli, doctor_cli, machine_cli, mcp_cli,
    safety_cli, stack_cli, CATALOG_HELP, DAEMON_HELP, HEALTH_HELP, MODULE_HELP, PROVENANCE_HELP,
    QUOTA_HELP, ROUTES_HELP, SETUP_HELP, UPGRADE_HELP,
};

mod early;
mod schema;
pub(super) use early::dispatch_early;

pub(super) fn discover_external_domains() -> Vec<ExternalDomain> {
    probe_external_domains(
        external_domain_candidates()
            .into_values()
            .filter(|candidate| !is_builtin_domain(&candidate.name)),
    )
}

pub(super) const BUILTIN_DOMAINS: &[&str] = &[
    "activity",
    "app",
    "backup",
    "catalog",
    "config",
    "daemon",
    "doctor",
    "health",
    "help",
    "hub",
    "machine",
    "mcp",
    "module",
    // Retired domains stay listed so they are refused locally, never run from PATH.
    "policy-root",
    "provenance",
    "quota",
    "restore",
    "routes",
    "safety",
    "setup",
    "stack",
    // No command, but people try it: it answers with the right one.
    "uninstall",
    "upgrade",
    // Never dispatch the removed built-in domain to a binary on PATH.
    "window",
];

const TOP_HELP_BASE: &str = "ck — CortexKit operator CLI\n\nusage:\n  ck [--subc <connection-file>] [--json] <domain> [<verb>] [<args>]\n\ndomains:\n  setup     plan and apply the managed CortexKit installation\n  upgrade   plan managed component upgrades\n  config    status, show, plan, apply, stamp, unstamp, history, rollback, place-program\n  module    supervised modules: list, status, resources, profile, stderr, terminals, restart, stop, start, rescan, release\n  catalog   what is registered on the wire (not the supervised roster)
  routes    live consumers for one module or the whole service\n  provenance service-attested and module-declared build/process facts\n  health    one-line health for every supervised module\n  quota     AI-provider quota and usage windows\n  daemon    inspect, triage, lint, or upgrade the CortexKit service in place
  doctor    diagnose the stack and modules; --issue saves or files sanitized reports
  machine   after CortexKit was copied: say which computer counts
  hub       show or change your main computer
  backup    see, turn on or pause the cloud backup of this computer
  activity  consequential Fonso and module events
  app       open desktop apps or manage trusted development builds
  mcp       list outside apps and replace groups of their tools
  stack     stop, start, and check the stack
  safety    show or set the safety level";

const TOP_HELP_TAIL: &str = "flags:\n  --subc <file>   use a specific connection file (default: auto-discover)\n  --json          raw JSON output instead of tables\n  --verbose       include diagnostic detail and complete metrics\n\nrun 'ck <domain>' with no verb to see that domain's commands";

pub(super) fn is_builtin_domain(domain: &str) -> bool {
    domain == "connect"
        || CONNECT_OFFERED && domain == "disconnect"
        || BUILTIN_DOMAINS.contains(&domain)
}

pub(super) fn topic_help(topic: Option<&str>) -> String {
    match topic {
        Some("setup") => SETUP_HELP,
        Some("hub") => ck_hub::HELP,
        Some("upgrade") => UPGRADE_HELP,
        Some("module") => MODULE_HELP,
        Some("config") => config_cli::HELP,
        Some("safety") => safety_cli::HELP,
        Some("routes") => ROUTES_HELP,
        Some("catalog") => CATALOG_HELP,
        Some("provenance") => PROVENANCE_HELP,
        Some("quota") => QUOTA_HELP,
        Some("health") => HEALTH_HELP,
        Some("daemon") => DAEMON_HELP,
        Some("doctor") => doctor_cli::HELP,
        Some("machine") => machine_cli::HELP,
        Some("backup") => backup_cli::HELP,
        Some("mcp") => mcp_cli::HELP,
        Some("connect") if CONNECT_OFFERED => super::connect_cli::HELP,
        Some("disconnect") if CONNECT_OFFERED => super::connect_cli::BACK_HELP,
        Some("activity") => activity::HELP,
        Some("app") => app_cli::HELP,
        Some("stack") => stack_cli::HELP,
        _ => return top_help(),
    }
    .into()
}

/// Top-level help has one domain list. External commands have to opt in so a
/// module binary on PATH cannot accidentally become an operator command.
pub(super) fn top_help() -> String {
    let external = discover_external_domains();
    let mut out = String::from(TOP_HELP_BASE);
    if CONNECT_OFFERED {
        out.push_str("\n  connect   show which of your apps use CortexKit");
        out.push_str("\n  disconnect   switch back to the old plugins");
    }
    for domain in &external {
        out.push_str(&format!("\n  {:<9} {}", domain.name, domain.headline));
    }
    out.push_str("\n\n");
    out.push_str(TOP_HELP_TAIL);
    out
}

pub(super) fn print_static_domains() {
    const BUILTIN_DOMAINS: [&str; 8] = [
        "setup", "upgrade", "module", "health", "routes", "quota", "daemon", "doctor",
    ];
    let mut domains = BUILTIN_DOMAINS
        .iter()
        .map(|domain| (*domain).to_string())
        .collect::<Vec<_>>();
    if CONNECT_OFFERED {
        domains.push("connect".into());
        domains.push("disconnect".into());
    }
    for external in discover_external_domains() {
        if !domains.iter().any(|domain| domain == &external.name) {
            domains.push(external.name);
        }
    }
    println!("\ncommands: {}", domains.join(" · "));
}

#[cfg(test)]
mod tests {
    #[test]
    fn connect_help_is_available_when_offered() {
        assert!(super::top_help()
            .lines()
            .any(|line| line.starts_with("  connect ")));
        let help = super::topic_help(Some("connect"));
        assert!(help.contains("ck connect --report"));
        assert!(help.contains("--search small-model|local-engine"));
        assert!(super::top_help()
            .lines()
            .any(|line| line.starts_with("  disconnect ")));
        assert!(super::topic_help(Some("disconnect")).contains("--wait <minutes>"));
    }
}
