use super::ck_external::{
    external_domain_candidates, probe_external_domain, run_domain_probe, ExternalDomain,
};
use super::{
    activity, app_cli, ck_hub, config_cli, doctor_cli, policy_root_cli, safety_cli, stack_cli,
    CATALOG_HELP, DAEMON_HELP, HEALTH_HELP, MACHINE_HELP, MODULE_HELP, PROVENANCE_HELP, QUOTA_HELP,
    ROUTES_HELP, SETUP_HELP, UPGRADE_HELP,
};

mod early;
mod schema;
pub(super) use early::dispatch_early;

pub(super) fn discover_external_domains(cache: bool) -> Vec<ExternalDomain> {
    external_domain_candidates()
        .into_values()
        .filter(|candidate| !is_builtin_domain(&candidate.name))
        .filter_map(|candidate| {
            let headline = if cache {
                probe_external_domain(&candidate)
            } else {
                run_domain_probe(&candidate.path).ok().flatten()
            }?;
            Some(ExternalDomain {
                name: candidate.name,
                headline,
            })
        })
        .collect()
}

pub(super) const BUILTIN_DOMAINS: &[&str] = &[
    "activity",
    "app",
    "catalog",
    "config",
    "daemon",
    "doctor",
    "health",
    "help",
    "hub",
    "machine",
    "module",
    "policy-root",
    "provenance",
    "quota",
    "routes",
    "safety",
    "setup",
    "stack",
    "upgrade",
    // Never dispatch the removed built-in domain to a binary on PATH.
    "window",
];

const TOP_HELP_BASE: &str = "ck — CortexKit operator CLI\n\nusage:\n  ck [--subc <connection-file>] [--json] <domain> [<verb>] [<args>]\n\ndomains:\n  setup     plan and apply the managed CortexKit installation\n  upgrade   plan managed component upgrades\n  config    status, show, plan, apply, stamp, unstamp, history, rollback, place-program\n  policy-root show, set, or recover the policy root\n  module    supervised modules: list, status, resources, profile, stderr, terminals, restart, stop, start, rescan, release\n  catalog   what is registered on the wire (not the supervised roster)
  routes    live consumers for one module or the whole service\n  provenance service-attested and module-declared build/process facts\n  health    one-line health for every supervised module\n  quota     AI-provider quota and usage windows\n  daemon    inspect, triage, lint, or upgrade the CortexKit service in place
  doctor    diagnose the stack and modules; --issue saves or files sanitized reports
  machine   this machine's id: show it, or adopt a restored one
  hub       move or inspect the message-bus hub
  activity  consequential Fonso and module events
  app       open desktop apps or manage trusted development builds
  stack     stop, start, and check the stack
  safety    show or set the safety level";

const TOP_HELP_TAIL: &str = "flags:\n  --subc <file>   use a specific connection file (default: auto-discover)\n  --json          raw JSON output instead of tables\n  --verbose       include diagnostic detail and complete metrics\n\nrun 'ck <domain>' with no verb to see that domain's commands";

pub(super) fn is_builtin_domain(domain: &str) -> bool {
    BUILTIN_DOMAINS.contains(&domain)
}

pub(super) fn topic_help(topic: Option<&str>) -> String {
    match topic {
        Some("setup") => SETUP_HELP,
        Some("hub") => ck_hub::HELP,
        Some("upgrade") => UPGRADE_HELP,
        Some("module") => MODULE_HELP,
        Some("config") => config_cli::HELP,
        Some("safety") => safety_cli::HELP,
        Some("policy-root") => policy_root_cli::HELP,
        Some("routes") => ROUTES_HELP,
        Some("catalog") => CATALOG_HELP,
        Some("provenance") => PROVENANCE_HELP,
        Some("quota") => QUOTA_HELP,
        Some("health") => HEALTH_HELP,
        Some("daemon") => DAEMON_HELP,
        Some("doctor") => doctor_cli::HELP,
        Some("machine") => MACHINE_HELP,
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
    top_help_with_tail(TOP_HELP_TAIL, true)
}

fn top_help_with_tail(tail: &str, cache: bool) -> String {
    let external = discover_external_domains(cache);
    let mut out = String::from(TOP_HELP_BASE);
    for domain in &external {
        out.push_str(&format!("\n  {:<9} {}", domain.name, domain.headline));
    }
    out.push_str("\n\n");
    out.push_str(tail);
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
    for external in discover_external_domains(true) {
        if !domains.iter().any(|domain| domain == &external.name) {
            domains.push(external.name);
        }
    }
    println!("\ncommands: {}", domains.join(" · "));
}
