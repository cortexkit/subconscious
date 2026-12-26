//! The text and JSON views for `ck quota`.

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

// How `ck quota` and the app read the quota module's usage rows and name
// its accounts.
use ck_ui::quota::{
    account_identifiers, account_label, account_name, account_org, account_pseudonym,
    entry_error_detail, format_provider_display_name, mask_identifiers, parse_rfc3339_to_utc_secs,
    provider_id, quota_disconnect_kind, quota_entry_is_balance_only, quota_entry_is_connected,
    quota_pool_lines_for_entry, quota_window_rows_for_entry, quota_window_used_percent, usage_rows,
    QuotaDisconnectKind, USAGE_METHOD, USAGE_MODULE,
};
use serde_json::{json, Value};
use tokio::time;

use super::{
    ansi_color_enabled, format_duration_two_units, month_abbr, next_step, print_help_footer,
    utc_parts_from_epoch_secs, vault_lock, CkClient, CkError, Command, JsonOutput,
};

#[cfg(test)]
mod tests;

pub(super) const QUOTA_HELP: &str = "ck quota - AI-provider quota and usage windows\n\nusage: ck [--json] quota [--verbose] [--redact] [<provider-id>]\n\n  ck quota              connected providers and their usage windows\n  ck quota --verbose    include unavailable accounts and their full reasons\n  ck quota claude       one provider's windows and status in detail\n  ck quota --redact     hide account names and organizations for screenshots; not with --json";

pub(super) const QUOTA_REDACT_JSON_REFUSAL: &str = "--redact cannot be used with --json. Omit --json for redacted text output, or omit --redact for unredacted JSON.";

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    let mut provider_id = None;
    let mut verbose = false;
    let mut redact = false;
    for argument in tail {
        let argument = argument.to_string_lossy();
        if argument == "--verbose" {
            verbose = true;
        } else if argument == "--redact" {
            redact = true;
        } else if provider_id.is_none() {
            provider_id = Some(argument.into_owned());
        }
    }
    match provider_id.as_deref() {
        Some("-h") | Some("--help") | Some("help") => Ok(Command::Help(QUOTA_HELP.into())),
        _ => Ok(Command::Quota {
            provider_id,
            verbose,
            redact,
        }),
    }
}

pub(super) async fn quota(
    client: &mut CkClient,
    provider_filter: Option<&str>,
    json_output: JsonOutput,
    verbose: bool,
    redact: bool,
    subc: Option<&Path>,
) -> Result<(), CkError> {
    ensure_quota_module_registered(client).await?;
    let route = client.route_open_management(USAGE_MODULE).await?;
    let body = client
        .route_request_value(route, json!({ "method": USAGE_METHOD, "params": {} }))
        .await?;
    client.route_goodbye(route).await;

    let providers = usage_rows(&body)
        .cloned()
        .ok_or_else(|| CkError::Message(format!("unexpected usage.get reply: {body}")))?;
    if let Some(filter) = provider_filter {
        if !providers.iter().any(|p| provider_id(p) == filter) {
            let ids = provider_ids_sorted(&providers);
            let error = CkError::rejected(format!(
                "unknown provider '{filter}'; valid ids: {}",
                ids.join(", ")
            ));
            if json_output.enabled {
                return Err(error);
            }
            let command = if verbose {
                "ck quota --verbose"
            } else {
                "ck quota"
            };
            return Err(CkError::WithFooter {
                error: Box::new(error),
                footer: next_step(command, "to list connected providers", subc),
            });
        }
    }

    if json_output.enabled {
        json_output.print(&body)?;
    } else {
        let entries = quota_entries_for_table(&providers, provider_filter, verbose);
        // A missing reading is not evidence that someone has never signed in.
        // Only offer login when every provider reports that it has no credential.
        let no_credentials = !providers.is_empty()
            && providers.iter().all(|entry| {
                !quota_entry_is_connected(entry)
                    && entry.get("errorClass").and_then(Value::as_str) == Some("credential_absent")
            });
        if !providers.is_empty() && (entries.is_empty() || no_credentials) {
            match vault_lock::answer(client).await {
                Some(vault_lock::Vault::PasswordNeeded) => {
                    println!("{}", vault_lock::locked());
                    return Ok(());
                }
                Some(vault_lock::Vault::Closed(summary)) => {
                    println!("{summary}");
                    return Ok(());
                }
                _ => {}
            }
        }
        if entries.is_empty() {
            print_empty_quota(providers.is_empty(), !verbose && !no_credentials, subc);
        } else {
            print_quota_table(&providers, entries, provider_filter, verbose, redact);
        }
        let value_lines = subscription_value_lines(client, provider_filter, verbose).await;
        if !value_lines.is_empty() {
            // A blank line sets the section apart from the quota table's last row.
            println!();
        }
        for line in value_lines {
            println!("{line}");
        }
        if no_credentials {
            print_help_footer(&[next_step("ck auth login", "to connect an account", subc)]);
        }
    }
    Ok(())
}

/// Module that records the daily subscription multiplier (API list value of
/// the tokens used, divided by the subscription fee paid for them).
const SUBSCRIPTION_VALUE_MODULE_ID: &str = "astrocyte";

/// The multiplier section is an extra on top of the quota table, so a slow or
/// wedged module must not hold `ck quota` hostage: past this the section says
/// "timed out" and the command finishes.
const SUBSCRIPTION_VALUE_TIMEOUT: Duration = Duration::from_secs(3);

const SUBSCRIPTION_VALUE_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);

enum SubscriptionValueFetch {
    NotRegistered,
    Failed(String),
    Report(Value),
}

/// Lines for the "value vs API list price" section printed under the quota
/// table. Never returns an error: a missing module prints nothing, and any
/// other failure becomes one `unavailable (...)` line.
async fn subscription_value_lines(
    client: &mut CkClient,
    provider_filter: Option<&str>,
    verbose: bool,
) -> Vec<String> {
    let fetch = time::timeout(SUBSCRIPTION_VALUE_TIMEOUT, fetch_subscription_value(client))
        .await
        .unwrap_or_else(|_| SubscriptionValueFetch::Failed("timed out".to_string()));
    match fetch {
        SubscriptionValueFetch::NotRegistered => Vec::new(),
        SubscriptionValueFetch::Failed(reason) => {
            vec![format!("value vs API list price: unavailable ({reason})")]
        }
        SubscriptionValueFetch::Report(report) => match report.get("latest") {
            Some(Value::Array(latest)) => {
                subscription_value_render(latest, provider_filter, verbose)
            }
            _ => vec!["value vs API list price: unavailable (unexpected reply)".to_string()],
        },
    }
}

async fn fetch_subscription_value(client: &mut CkClient) -> SubscriptionValueFetch {
    let catalog = match client.catalog_list().await {
        Ok(catalog) => catalog,
        Err(error) => return SubscriptionValueFetch::Failed(subscription_value_error(&error)),
    };
    if !catalog
        .iter()
        .any(|entry| entry.module_id == SUBSCRIPTION_VALUE_MODULE_ID)
    {
        return SubscriptionValueFetch::NotRegistered;
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|now| now.as_millis() as i64)
        .unwrap_or(0);
    let from_ms = now_ms
        .saturating_sub(SUBSCRIPTION_VALUE_WINDOW.as_millis() as i64)
        .max(0);
    let route = match client
        .route_open_management(SUBSCRIPTION_VALUE_MODULE_ID)
        .await
    {
        Ok(route) => route,
        Err(error) => return SubscriptionValueFetch::Failed(subscription_value_error(&error)),
    };
    let reply = client
        .route_request_value(
            route,
            json!({
                "method": "spend.multiplier.report",
                "params": { "from_ms": from_ms, "to_ms": now_ms },
            }),
        )
        .await;
    client.route_goodbye(route).await;
    match reply {
        Ok(mut body) => match body.get_mut("result") {
            Some(result) => SubscriptionValueFetch::Report(result.take()),
            None => SubscriptionValueFetch::Failed("unexpected reply".to_string()),
        },
        Err(error) => SubscriptionValueFetch::Failed(subscription_value_error(&error)),
    }
}

/// The short reason shown in `unavailable (...)`. A module error frame is
/// decoded as `code — message`; only the code is kept so the line stays short.
fn subscription_value_error(error: &CkError) -> String {
    match error {
        CkError::Rejected { message, .. } => {
            message.split(" — ").next().unwrap_or(message).to_string()
        }
        CkError::ResponseTimeout { .. } => "timed out".to_string(),
        _ => "request failed".to_string(),
    }
}

/// One line per `latest` observation, under a heading; nothing at all when no
/// observation matches. The figure is `fee_multiplier`: API list dollars per
/// dollar of subscription fee paid over the interval the tokens cover.
///
/// Account identities are deliberately not read (only the count), so this
/// section has nothing for `--redact` to hide.
fn subscription_value_render(
    latest: &[Value],
    provider_filter: Option<&str>,
    verbose: bool,
) -> Vec<String> {
    let rows: Vec<&Value> = latest
        .iter()
        .filter(|row| {
            provider_filter.is_none_or(|filter| {
                row.get("quota_provider").and_then(Value::as_str) == Some(filter)
            })
        })
        .collect();
    if rows.is_empty() {
        return Vec::new();
    }
    let provider = |row: &Value| {
        row.get("quota_provider")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string()
    };
    let width = rows
        .iter()
        .map(|row| provider(row).len())
        .max()
        .unwrap_or(0);
    let mut lines = vec!["value vs API list price (last 7 days)".to_string()];
    for row in rows {
        let name = provider(row);
        let Some(fee_multiplier) = row.get("fee_multiplier").and_then(Value::as_f64) else {
            lines.push(format!("  {name:<width$}  not enough usage yet"));
            continue;
        };
        let mut segments = vec![format!("{fee_multiplier:.1}x the fee")];
        let accounts = row
            .get("accounts_included")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        segments.push(format!(
            "{accounts} {}",
            if accounts == 1 { "account" } else { "accounts" }
        ));
        if let Some(day) = row.get("observation_day").and_then(Value::as_str) {
            segments.push(day.to_string());
        }
        if row.get("low_resolution").and_then(Value::as_bool) == Some(true) {
            segments.push("low resolution".to_string());
        }
        let reasons = subscription_value_approximation_reasons(row);
        if !reasons.is_empty() {
            segments.push(if verbose {
                format!("approximate ({})", reasons.join(", "))
            } else {
                "approximate".to_string()
            });
        }
        lines.push(format!("  {name:<width$}  {}", segments.join(" · ")));
    }
    lines
}

/// Why a row's figure is only approximate, empty when it is exact as far as
/// the row can tell. The error runs BOTH ways, so no direction is claimed:
/// unpriced tokens, tokens priced at the base rate (their long-context tier
/// was never tested) and tokens whose request recorded no speed mode (priced
/// at the standard rate on a model that also charges more for a fast mode)
/// make it read low, while usage from accounts left out of the fee still
/// counts toward the API value and makes it read high.
///
/// `error_deflating`/`error_inflating` on the row are deliberately not used:
/// they describe the quota-consumed multiplier, not the fee multiplier shown.
fn subscription_value_approximation_reasons(row: &Value) -> Vec<String> {
    let mut reasons = Vec::new();
    if row
        .get("unpriced_tokens")
        .and_then(Value::as_array)
        .is_some_and(|entries| !entries.is_empty())
    {
        reasons.push("some usage not priced".to_string());
    }
    let excluded = row
        .get("accounts_excluded")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if excluded > 0 {
        let noun = if excluded == 1 { "account" } else { "accounts" };
        reasons.push(format!("{excluded} {noun} not in the fee"));
    }
    let base_rate = row
        .get("base_rate_tier_untested_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if base_rate > 0 {
        reasons.push(format!(
            "{} tokens priced at base rate",
            compact_token_count(base_rate)
        ));
    }
    // The count of tokens with no recorded speed mode is stored on each model
    // line, not on the row, so sum the per-model counts here.
    let mode_unrecorded: i64 = row
        .get("api_nanos_by_model")
        .and_then(Value::as_array)
        .map(|lines| {
            lines
                .iter()
                .filter_map(|line| line.get("mode_unrecorded_tokens").and_then(Value::as_i64))
                .sum()
        })
        .unwrap_or(0);
    if mode_unrecorded > 0 {
        reasons.push(format!(
            "{} tokens with no recorded speed mode",
            compact_token_count(mode_unrecorded)
        ));
    }
    reasons
}

/// `263M`-style token count: whole units, or one decimal below 10 of a unit.
fn compact_token_count(tokens: i64) -> String {
    let value = tokens as f64;
    for (scale, suffix) in [(1e9, "B"), (1e6, "M"), (1e3, "K")] {
        if value >= scale {
            let scaled = value / scale;
            return if scaled < 10.0 {
                format!("{scaled:.1}{suffix}")
            } else {
                format!("{scaled:.0}{suffix}")
            };
        }
    }
    tokens.to_string()
}

async fn ensure_quota_module_registered(client: &mut CkClient) -> Result<(), CkError> {
    let catalog = client.catalog_list().await?;
    if catalog.iter().any(|entry| entry.module_id == USAGE_MODULE) {
        return Ok(());
    }
    Err(CkError::rejected(format!(
        "module '{}' is not registered — is it enabled in subc.jsonc?",
        USAGE_MODULE
    )))
}

fn provider_ids_sorted(providers: &[Value]) -> Vec<String> {
    let mut ids = providers.iter().map(provider_id).collect::<Vec<_>>();
    ids.sort();
    ids.dedup();
    ids
}

const QUOTA_PROGRESS_BAR_WIDTH: usize = 16;

fn quota_entries_for_table<'a>(
    providers: &'a [Value],
    filter: Option<&str>,
    verbose: bool,
) -> Vec<&'a Value> {
    let mut entries = providers.iter().collect::<Vec<_>>();
    // Balance-only providers (money, no rate window) sort AFTER the windowed
    // cohort so credit lines group at the end instead of landing mid-column
    // between percentages and reset timers. The cohort test is structural
    // (window absence + spend presence), never a provider-name list: a name
    // list is complete on the day it is written and silently wrong when the
    // next balance provider lands — the world changes, the list does not.
    entries.sort_by_key(|entry| (quota_entry_is_balance_only(entry), provider_id(entry)));
    entries
        .into_iter()
        .filter(|entry| {
            let matches_filter =
                filter.is_none() || filter.is_some_and(|wanted| provider_id(entry) == wanted);
            // The default view keeps degraded accounts visible so they are not
            // mistaken for unconfigured ones. A detailed view also shows rows
            // without a credential, without a quota plan, or without a class.
            matches_filter
                && (filter.is_some()
                    || verbose
                    || (entry.get("errorClass").and_then(Value::as_str)
                        != Some("no_quota_reported")
                        && (quota_entry_is_connected(entry)
                            || quota_disconnect_kind(entry) != QuotaDisconnectKind::Inert)))
        })
        .collect()
}

fn quota_entry_not_running_locally(entry: &Value) -> bool {
    entry.get("errorClass").and_then(Value::as_str) == Some("local_source_unavailable")
        || entry
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|error| {
                error.contains("no Antigravity language server")
                    || error.contains("no local provider process")
            })
}

/// `redact` affects only this text table. The JSON branch in `quota` prints the
/// complete reply without redacting account data, and `run` refuses `--json`
/// with `--redact` before connecting, so a caller who asks for both gets an
/// error instead of identities that look redacted. JSON keeps account fields
/// intact on purpose: a consumer reads a missing `account` field as "this
/// provider resolves no identity" and may count accounts differently, so a
/// display flag must not be able to change what the payload says.
fn print_quota_table(
    providers: &[Value],
    entries: Vec<&Value>,
    filter: Option<&str>,
    verbose: bool,
    redact: bool,
) {
    let color_enabled = ansi_color_enabled();

    // Group by provider so each provider renders as one section with its
    // accounts beneath it, mirroring the breakdown layout users know from
    // oh-my-pi's usage CLI.
    let mut order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for entry in entries {
        let id = provider_id(entry);
        if !grouped.contains_key(&id) {
            order.push(id.clone());
        }
        grouped.entry(id).or_default().push(entry);
    }

    let mut first_provider = true;
    for id in order {
        if !first_provider {
            println!();
        }
        first_provider = false;
        let group = &grouped[&id];
        let account_count = group
            .iter()
            .filter(|entry| !account_label(entry).is_empty())
            .count();
        let key_count = group.len() - account_count;
        let mut counts = Vec::new();
        if account_count > 0 {
            counts.push(format!(
                "{account_count} {}",
                if account_count == 1 {
                    "account"
                } else {
                    "accounts"
                }
            ));
        }
        if key_count > 0 {
            counts.push(format!(
                "{key_count} {}",
                if key_count == 1 { "key" } else { "keys" }
            ));
        }
        if group
            .iter()
            .all(|entry| quota_entry_not_running_locally(entry))
        {
            println!(
                "{} {}",
                color_text(&format_provider_display_name(&id), "1;36", color_enabled),
                dim_text("— not running locally", color_enabled)
            );
            continue;
        }
        println!(
            "{} {}",
            color_text(&format_provider_display_name(&id), "1;36", color_enabled),
            dim_text(&format!("— {}", counts.join(", ")), color_enabled)
        );

        // A shared label template across the provider's accounts keeps window
        // rows aligned; a window one account reports and a DEGRADED sibling
        // lacks renders as an explicit "not reported" row (see
        // quota_window_lines_for_entry for why a clean sibling omits it).
        let templates = quota_window_templates(group);
        let label_width = templates
            .iter()
            .map(|label| label.chars().count())
            .max()
            .unwrap_or(0);

        for entry in group {
            print_quota_account(
                entry,
                &templates,
                label_width,
                color_enabled,
                verbose,
                redact,
            );
        }

        if account_count > 1 {
            let stats = quota_provider_window_stats(group);
            if !stats.is_empty() {
                let parts: Vec<String> = stats
                    .iter()
                    .map(|stat| {
                        let noun = if stat.accounts == 1 {
                            "account"
                        } else {
                            "accounts"
                        };
                        format!(
                            "{} → {:.2}/{} {noun} used ({:.2}× quota left)",
                            stat.window, stat.used_accounts, stat.accounts, stat.remaining_accounts
                        )
                    })
                    .collect();
                println!(
                    "  {}",
                    dim_text(&format!("capacity: {}", parts.join(" · ")), color_enabled)
                );
            }
        }
    }

    if filter.is_none() && !verbose {
        // Only Inert entries are summary-only now: classified degraded entries
        // render as named sections above, so counting them here again would
        // double-report and re-bury the named line under a number.
        let inert = providers
            .iter()
            .filter(|entry| {
                !quota_entry_is_connected(entry)
                    && quota_disconnect_kind(entry) == QuotaDisconnectKind::Inert
            })
            .count();
        if inert > 0 {
            println!();
            println!(
                "{}",
                dim_text(&format!("{inert} providers not configured"), color_enabled)
            );
        }
    }
}

/// Status classification for the colored dots, matching the progress-bar
/// color thresholds so the dot and the bar never disagree.
fn quota_status_color(used_percent: f64) -> &'static str {
    if used_percent >= 100.0 {
        "31"
    } else if used_percent >= 80.0 {
        "33"
    } else {
        "32"
    }
}

fn quota_entry_worst_used(entry: &Value) -> Option<f64> {
    quota_window_rows_for_entry(entry)
        .iter()
        .filter_map(|(_, window)| quota_window_used_percent(window))
        .fold(None, |acc, used| {
            Some(acc.map_or(used, |max: f64| max.max(used)))
        })
}

fn print_empty_quota(empty_reply: bool, show_verbose: bool, subc: Option<&Path>) {
    let reason = quota_empty_reason(empty_reply, show_verbose);
    println!("{}", dim_text(reason, ansi_color_enabled()));
    if empty_reply {
        print_help_footer(&[next_step(
            "ck module status <module-id>",
            "to check Usage Limits",
            subc,
        )]);
    } else if show_verbose {
        print_help_footer(&[next_step(
            "ck quota --verbose",
            "to list unavailable providers",
            subc,
        )]);
    }
}

/// An empty array from Usage Limits means it reported nothing at all,
/// not that every reported row was hidden.
fn quota_empty_reason(empty_reply: bool, show_verbose: bool) -> &'static str {
    match (empty_reply, show_verbose) {
        (true, _) => "no providers reported — Usage Limits may still be starting",
        (false, true) => "no connected accounts (--verbose to list unavailable providers)",
        (false, false) => "no connected accounts",
    }
}

fn print_quota_account(
    entry: &Value,
    templates: &[String],
    label_width: usize,
    color_enabled: bool,
    verbose: bool,
    redact: bool,
) {
    // The account's name, or its pseudonym under --redact; the rule is
    // `ck_ui::quota::account_name`, which the app's Usage panel uses too.
    let label = account_name(entry, redact);
    if !quota_entry_is_connected(entry) {
        let reason = quota_error_text(entry, redact).unwrap_or_else(|| "no usage data".to_string());
        let reason = if verbose {
            reason
        } else {
            shorten_quota_reason(&reason)
        };
        // "Which ones" is the first question after seeing the failing count, so
        // the class is named here rather than left to the prose. The prose is the
        // producer's human message and carries no stability promise; the class is
        // the stable name, and printing both means an unrecognised class still
        // arrives with a readable explanation beside it.
        let detail = match (
            entry.get("errorClass").and_then(Value::as_str),
            quota_disconnect_kind(entry),
        ) {
            (_, QuotaDisconnectKind::ModuleDefect) => {
                format!("{label} [quota-module defect] — {reason}")
            }
            (Some(class), QuotaDisconnectKind::UserFixable) => {
                format!("{label} [{class}] — {reason}")
            }
            _ => format!("{label} — {reason}"),
        };
        println!(
            "  {} {}",
            dim_text("○", color_enabled),
            dim_text(&detail, color_enabled)
        );
        return;
    }

    let dot_color = quota_entry_worst_used(entry).map(quota_status_color);
    let dot = match dot_color {
        Some(color) => color_text("●", color, color_enabled),
        None => dim_text("●", color_enabled),
    };
    let mut header = format!("  {dot} {}", bold_text(&label, color_enabled));
    for extra in quota_account_header_extras(entry, redact) {
        header.push_str(&dim_text(&format!(" · {extra}"), color_enabled));
    }
    println!("{header}");

    // A connected account can still carry a degraded-path error (one probe
    // arm failing while others serve). The default view keeps it quiet;
    // --verbose surfaces it under the account header.
    if verbose {
        if let Some(detail) = quota_error_text(entry, redact) {
            let warning = format!("{} {detail}", ck_ui::glyphs::text("⚠"));
            println!("      {}", dim_text(&warning, color_enabled));
        }
    }

    // Money renders beside window rows, not among them: a balance has no
    // period, so it gets its own line under the account header instead of a
    // progress bar. An entry with pools and no windows is HEALTHY (deepseek's
    // balance-only shape) -- "no limits reported" stays only for entries with
    // no pools of either kind and no windows.
    let pool_lines = quota_pool_lines_for_entry(entry);
    for line in &pool_lines {
        println!("      {line}");
    }
    let rows = quota_window_rows_for_entry(entry);
    if rows.is_empty() {
        if pool_lines.is_empty() {
            println!("      {}", dim_text("no limits reported", color_enabled));
        }
        return;
    }
    for line in quota_window_lines_for_entry(entry, &rows, templates, label_width, color_enabled) {
        println!("{line}");
    }
}

/// One line per template label. A label another account of the provider
/// reports but this entry lacks renders as `not reported` ONLY when the entry
/// is degraded (carries an `error`): then the absence is genuinely unknown. On
/// a clean entry the producer's contract (insula `docs/consumer-contract.md`,
/// "a window set carries no completeness claim") is that the windows present
/// are all of them — a free-tier account simply has no five-hour pool — so a
/// gap row there would claim ignorance where the entry states a positive fact.
/// The union still sizes the label column so aligned rows survive the omission.
fn quota_window_lines_for_entry(
    entry: &Value,
    rows: &[(String, Value)],
    templates: &[String],
    label_width: usize,
    color_enabled: bool,
) -> Vec<String> {
    let by_label: HashMap<&str, &Value> = rows
        .iter()
        .map(|(label, window)| (label.as_str(), window))
        .collect();
    let degraded = entry_error_detail(entry).is_some();
    let mut lines = Vec::new();
    for template in templates {
        match by_label.get(template.as_str()) {
            Some(window) => lines.push(format_quota_window_line(
                template,
                window,
                label_width,
                color_enabled,
            )),
            None if degraded => lines.push(format!(
                "      {} {:<label_width$}  {}  {}",
                dim_text("○", color_enabled),
                template,
                dim_text(&"·".repeat(QUOTA_PROGRESS_BAR_WIDTH), color_enabled),
                dim_text("not reported", color_enabled)
            )),
            None => {}
        }
    }
    lines
}

fn format_quota_window_line(
    label: &str,
    window: &Value,
    label_width: usize,
    color_enabled: bool,
) -> String {
    let Some(used) = quota_window_used_percent(window) else {
        return format!(
            "      {} {:<label_width$}  {}  {}",
            dim_text("○", color_enabled),
            label,
            dim_text(&"·".repeat(QUOTA_PROGRESS_BAR_WIDTH), color_enabled),
            dim_text("no data", color_enabled)
        );
    };
    let dot = color_text("●", quota_status_color(used), color_enabled);
    let bar = format_quota_progress_bar(used, color_enabled);
    let details = quota_window_details(window);
    format!(
        "      {dot} {label:<label_width$}  {bar}  {}",
        dim_text(&details, color_enabled)
    )
}

/// The human detail string after the bar: real utilization, the effective
/// pacing note for relaxed windows, and a relative reset time.
fn quota_window_details(window: &Value) -> String {
    let mut parts = Vec::new();
    let used = window.get("usedPercent").and_then(Value::as_f64);
    let raw = window.get("rawUsedPercent").and_then(Value::as_f64);
    match (used, raw) {
        (Some(effective), Some(raw)) => {
            parts.push(format!(
                "{}% used ({}% eff · resets banked)",
                format_used_percent(raw),
                format_used_percent(effective)
            ));
        }
        (Some(value), None) => parts.push(format!("{}% used", format_used_percent(value))),
        (None, Some(raw)) => parts.push(format!("{}% used", format_used_percent(raw))),
        (None, None) => parts.push("no data".to_string()),
    }
    if let Some(counts) = quota_window_counts(window) {
        parts.push(counts);
    }
    if let Some(relative) = quota_resets_relative(window) {
        parts.push(format!("resets in {relative}"));
    } else {
        let absolute = format_resets_at_rate_window(window);
        if absolute != "-" {
            parts.push(format!("resets {absolute}"));
        }
    }
    parts.join(" · ")
}

/// Absolute consumed/total ("10,336 / 40,000") when the provider reports
/// counts (cortexkit-provider-usage 0.3.0 usedCount/totalCount).
fn quota_window_counts(window: &Value) -> Option<String> {
    let used = window.get("usedCount").and_then(Value::as_f64)?;
    let total = window.get("totalCount").and_then(Value::as_f64);
    let fmt = |v: f64| -> String {
        let rounded = v.round() as i64;
        // Thousands separators for readability at token scale.
        let raw = rounded.abs().to_string();
        let sep: String = raw
            .as_bytes()
            .rchunks(3)
            .rev()
            .map(|c| std::str::from_utf8(c).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(",");
        if rounded < 0 {
            format!("-{sep}")
        } else {
            sep
        }
    };
    match total {
        Some(total) => Some(format!("{} / {}", fmt(used), fmt(total))),
        None => Some(fmt(used)),
    }
}

/// Relative reset countdown ("4h32m", "5d9h") from the window's resetsAt.
fn quota_resets_relative(window: &Value) -> Option<String> {
    let raw = window.get("resetsAt").and_then(Value::as_str)?;
    let reset_secs = parse_rfc3339_to_utc_secs(raw)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    if reset_secs <= now {
        return None;
    }
    Some(format_duration_two_units(reset_secs - now))
}

/// The row's non-empty error text, or `None`. With `redact`, exact occurrences
/// of the identifiers [`account_identifiers`] returns for the row
/// (`accountInfo.email`, `account` in full and its shortened UUID form,
/// `accountInfo.orgName`, and the stored-credential label `credentialRef`) are
/// replaced by [`account_pseudonym`], because a provider's error sentence can
/// quote the account it is about. Other text is left unchanged.
fn quota_error_text(entry: &Value, redact: bool) -> Option<String> {
    let error = entry_error_detail(entry)?;
    if !redact {
        return Some(error);
    }
    Some(mask_identifiers(
        &error,
        &account_identifiers(entry),
        &account_pseudonym(entry),
    ))
}

/// Optional account metadata after the label: org, plan, saved resets, and
/// staleness. The producer adds these fields incrementally, so skipped fields
/// do not produce empty segments.
fn quota_account_header_extras(entry: &Value, redact: bool) -> Vec<String> {
    let mut extras = Vec::new();
    let info = entry.get("accountInfo");
    // The account name precedes these extras. The organization comes first if
    // the provider reports it and `--redact` is not set.
    if let Some(org) = account_org(entry, redact) {
        extras.push(org);
    }
    if let Some(plan) = info
        .and_then(|i| i.get("planType"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        extras.push(format!("plan: {plan}"));
    }
    if let Some(resets) = entry.get("savedResets") {
        let count = resets
            .get("availableCount")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if count > 0 {
            let noun = if count == 1 {
                "saved reset"
            } else {
                "saved resets"
            };
            let mut segment = format!("{} {count} {noun}", ck_ui::glyphs::text("✦"));
            if let Some(expires) = resets
                .get("soonestExpiresAt")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_to_utc_secs)
            {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                if expires > now {
                    segment.push_str(&format!(
                        " · soonest expires in {}",
                        format_duration_two_units(expires - now)
                    ));
                }
            }
            extras.push(segment);
        }
    }
    if let Some(fetched) = entry
        .get("fetchedAt")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_to_utc_secs)
    {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // Only worth a line when meaningfully stale; a fresh sweep is the
        // normal case and would just be noise on every row.
        if now > fetched + 90 {
            extras.push(format!(
                "fetched {} ago",
                format_duration_two_units(now - fetched)
            ));
        }
    }
    if let Some(segment) = quota_stale_segment(entry) {
        extras.push(segment);
    }
    extras
}

/// Render a `stale` disclosure: this entry is a preserved last-known-good
/// reading served through an ongoing refresh failure.
///
/// The rendered duration is the BLIND time (now - stale.since: how long the
/// producer has been unable to look), deliberately not the reading's age
/// (now - fetchedAt, rendered separately above). The reading was taken, then
/// the failure began; conflating the two is the confusion the wire field
/// exists to prevent, so the renderer must not reintroduce it.
fn quota_stale_segment(entry: &Value) -> Option<String> {
    let stale = entry.get("stale")?;
    let class = stale
        .get("class")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        // The producer may preserve a reading for a reason it cannot
        // classify; the state is still worth disclosing.
        .unwrap_or("cause unstated");
    let since_raw = stale.get("since").and_then(Value::as_str);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let duration = match since_raw.and_then(parse_rfc3339_to_utc_secs) {
        // `since` is always at or after the reading was taken, so a future
        // `since` means a producer or clock defect: show the raw value
        // instead of a fabricated duration.
        Some(since) if since <= now => format_duration_two_units(now - since),
        _ => format!("since {}", since_raw.unwrap_or("unknown")),
    };
    Some(format!(
        "\u{26a0} last good reading \u{b7} refresh failing for {duration} ({class})"
    ))
}

/// Distinct window labels across a provider's accounts, in first-seen order,
/// so every account renders the same row set (absent ones as "not reported").
fn quota_window_templates(group: &[&Value]) -> Vec<String> {
    let mut seen = Vec::new();
    for entry in group {
        for (label, _) in quota_window_rows_for_entry(entry) {
            if !seen.contains(&label) {
                seen.push(label);
            }
        }
    }
    seen
}

struct QuotaWindowStat {
    window: String,
    accounts: usize,
    used_accounts: f64,
    remaining_accounts: f64,
}

/// Per-window account-capacity aggregation for multi-account providers: each
/// account contributes its most-burned fraction per window label, so the
/// summary reads as "accounts' worth of quota" burned and left.
fn quota_provider_window_stats(group: &[&Value]) -> Vec<QuotaWindowStat> {
    let mut buckets: Vec<(String, Vec<f64>)> = Vec::new();
    for entry in group {
        if account_label(entry).is_empty() {
            continue;
        }
        let mut account_max: HashMap<String, f64> = HashMap::new();
        for (label, window) in quota_window_rows_for_entry(entry) {
            let Some(used) = quota_window_used_percent(&window) else {
                continue;
            };
            let fraction = (used / 100.0).clamp(0.0, 1.0);
            let current = account_max.entry(label).or_insert(0.0);
            if fraction > *current {
                *current = fraction;
            }
        }
        for (label, fraction) in account_max {
            match buckets.iter_mut().find(|(name, _)| *name == label) {
                Some((_, fractions)) => fractions.push(fraction),
                None => buckets.push((label, vec![fraction])),
            }
        }
    }
    buckets
        .into_iter()
        .filter(|(_, fractions)| fractions.len() > 1)
        .map(|(window, fractions)| {
            let accounts = fractions.len();
            let used_accounts: f64 = fractions.iter().sum();
            QuotaWindowStat {
                window,
                accounts,
                used_accounts,
                remaining_accounts: (accounts as f64 - used_accounts).max(0.0),
            }
        })
        .collect()
}

fn bold_text(text: &str, color_enabled: bool) -> String {
    color_text(text, "1", color_enabled)
}

fn color_text(text: &str, code: &str, color_enabled: bool) -> String {
    if color_enabled {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn format_used_percent(value: f64) -> String {
    let rounded = (value * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < f64::EPSILON {
        format!("{rounded:.0}")
    } else {
        format!("{rounded:.1}")
    }
}

fn format_quota_progress_bar(used_percent: f64, color_enabled: bool) -> String {
    let percent = if used_percent.is_finite() {
        used_percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let filled = ((percent / 100.0) * QUOTA_PROGRESS_BAR_WIDTH as f64).round() as usize;
    let bar = format!(
        "{}{}",
        "█".repeat(filled),
        "░".repeat(QUOTA_PROGRESS_BAR_WIDTH - filled)
    );
    if !color_enabled {
        return bar;
    }

    let color = if percent < 60.0 {
        32
    } else if percent <= 85.0 {
        33
    } else {
        31
    };
    format!("\x1b[{color}m{bar}\x1b[0m")
}

fn dim_text(text: &str, color_enabled: bool) -> String {
    if color_enabled {
        format!("\x1b[2m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn format_resets_at_rate_window(window: &Value) -> String {
    let raw = window
        .get("resetsAt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(raw) = raw else {
        return "-".to_string();
    };
    format_reset_timestamp(&raw).unwrap_or(raw)
}

fn format_reset_timestamp(raw: &str) -> Option<String> {
    let secs = parse_rfc3339_to_utc_secs(raw)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let utc = utc_parts_from_epoch_secs(secs);
    let now_utc = utc_parts_from_epoch_secs(now);
    if utc.year == now_utc.year && utc.month == now_utc.month && utc.day == now_utc.day {
        Some(format!("{:02}:{:02} UTC", utc.hour, utc.minute))
    } else {
        Some(format!(
            "{} {:02} {:02}:{:02} UTC",
            month_abbr(utc.month),
            utc.day,
            utc.hour,
            utc.minute
        ))
    }
}

/// Keep the default table short without splitting words in the reason.
fn shorten_quota_reason(reason: &str) -> String {
    const MAX: usize = 120;
    let Some((end, next)) = reason.char_indices().nth(MAX) else {
        return reason.to_string();
    };
    let head = &reason[..end];
    let complete = if next.is_whitespace() || head.ends_with(char::is_whitespace) {
        head.trim_end()
    } else if let Some((words, _)) = head.rsplit_once(char::is_whitespace) {
        words.trim_end()
    } else {
        // A single unbroken word can be longer than the entire cell.
        ""
    };
    format!("{complete}… (--verbose for full)")
}
