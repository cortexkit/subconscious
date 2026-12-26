use super::super::{display_width, parse_command};
use super::*;
use ck_ui::{
    metrics::format_minor_amount,
    quota::{quota_spend_lines_for_entry, shorten_uuid_label},
};

#[test]
fn malformed_unicode_reset_timestamps_are_refused_without_panicking() {
    for raw in [
        "2026-01-01T00:00:0é",
        "2026-01-01T00:00:00+0é00",
        "202é-01-01T00:00:00Z",
    ] {
        assert_eq!(parse_rfc3339_to_utc_secs(raw), None, "{raw}");
    }
    assert_eq!(
        parse_rfc3339_to_utc_secs("2026-01-01T03:00:00+03:00"),
        parse_rfc3339_to_utc_secs("2026-01-01T00:00:00Z")
    );
}

#[test]
fn reset_timestamp_display_labels_its_utc_timezone() {
    let formatted = format_reset_timestamp("2026-01-01T03:00:00+03:00").unwrap();
    assert!(formatted.ends_with("00:00 UTC"), "{formatted}");
}

/// An entry may say what went wrong as facts, for apps in other languages. The table
/// goes on using its English sentence.
#[test]
fn causes_beside_an_entry_change_nothing_in_the_table() {
    let mut failed = serde_json::json!({
        "provider": "deepseek", "account": "server", "usage": {},
        "error": {"kind": "auth", "message": "The key was refused."},
        "staleSince": "2026-01-01T00:00:00Z"
    });
    let shown = |entry: &Value| {
        (
            quota_error_text(entry, true),
            quota_error_text(entry, false),
            quota_account_header_extras(entry, false),
            quota_stale_segment(entry),
        )
    };
    let before = shown(&failed);
    failed["causes"] = serde_json::json!([
        {"code": "key_refused", "group": "sign_in", "values": {"provider": {"id": "deepseek"}}}
    ]);
    assert_eq!(shown(&failed), before);
}

#[test]
fn balance_only_providers_sort_to_the_end() {
    let providers = vec![
        serde_json::json!({"provider": "deepseek", "usage": {}, "spend": [{"amount": 2402, "unit": "CNY"}]}),
        serde_json::json!({"provider": "claude", "usage": {"primary": {"usedPercent": 40}}}),
        serde_json::json!({"provider": "zenmux-new", "usage": {}, "spend": [{"amount": 5, "unit": "USD"}]}),
        serde_json::json!({"provider": "gemini", "usage": {"primary": {"usedPercent": 10}}}),
    ];
    let order: Vec<String> = quota_entries_for_table(&providers, None, false)
        .iter()
        .map(|entry| provider_id(entry))
        .collect();
    assert_eq!(order, ["claude", "gemini", "deepseek", "zenmux-new"]);
    // Windowed entries are NOT balance-only even when a spend pool rides along:
    let mixed = serde_json::json!({"provider": "x", "usage": {"primary": {"usedPercent": 1}}, "spend": [{"amount": 1}]});
    assert!(!quota_entry_is_balance_only(&mixed));
}

#[test]
fn quota_progress_bars_have_fixed_width_at_thresholds() {
    for (percent, filled) in [(0.0, 0), (47.0, 8), (60.0, 10), (85.0, 14), (100.0, 16)] {
        let expected = format!(
            "{}{}",
            "█".repeat(filled),
            "░".repeat(QUOTA_PROGRESS_BAR_WIDTH - filled)
        );
        let actual = format_quota_progress_bar(percent, false);
        assert_eq!(actual, expected, "unexpected bar for {percent}%");
        assert_eq!(display_width(&actual), QUOTA_PROGRESS_BAR_WIDTH);
    }
}

#[test]
fn window_details_include_used_and_total_counts_when_present() {
    let enriched = serde_json::json!({
        "usedPercent": 25.8, "usedCount": 10336.0, "totalCount": 40000.0
    });
    let details = quota_window_details(&enriched);
    assert!(
        details.contains("10,336 / 40,000"),
        "counts must render with separators: {details}"
    );
    // Absent counts leave the line unchanged (no stray separators).
    let plain = serde_json::json!({ "usedPercent": 25.8 });
    let details = quota_window_details(&plain);
    assert!(!details.contains('/'), "no counts, no slash: {details}");
    // used without total renders alone.
    let used_only = serde_json::json!({ "usedPercent": 25.8, "usedCount": 512.0 });
    assert!(quota_window_details(&used_only).contains("512"));
}

#[test]
fn relaxed_window_renders_raw_percent_with_effective_note() {
    // A relaxed (banked-reset) window carries provider truth in
    // rawUsedPercent beside the effective pacing number; the human view
    // must show the raw value, not the effective zero.
    let relaxed = serde_json::json!({ "usedPercent": 0.0, "rawUsedPercent": 70.0 });
    let details = quota_window_details(&relaxed);
    assert!(
        details.contains("70% used"),
        "raw percent missing: {details}"
    );
    assert!(
        details.contains("(0% eff · resets banked)"),
        "effective note missing: {details}"
    );
    // The bar and status dot follow the raw number too.
    assert_eq!(quota_window_used_percent(&relaxed), Some(70.0));

    // Unrelaxed windows omit the field and keep the plain rendering.
    let plain = serde_json::json!({ "usedPercent": 58.0 });
    let details = quota_window_details(&plain);
    assert!(
        details.contains("58% used"),
        "plain percent missing: {details}"
    );
    assert!(!details.contains("eff"), "unexpected note: {details}");
}

#[test]
fn countdown_durations_use_two_units() {
    assert_eq!(format_duration_two_units(16_320), "4h32m");
    assert_eq!(format_duration_two_units(5 * 86_400 + 9 * 3_600), "5d9h");
    assert_eq!(format_duration_two_units(45), "45s");
    assert_eq!(format_duration_two_units(31 * 60), "31m");
    assert_eq!(format_duration_two_units(2 * 3_600), "2h");
}

#[test]
fn window_templates_union_labels_across_accounts_in_first_seen_order() {
    let a = serde_json::json!({
        "provider": "anthropic",
        "usage": {
            "primary": { "usedPercent": 25.0, "windowMinutes": 300 },
            "secondary": { "usedPercent": 54.0, "windowMinutes": 10080 },
            "extraRateWindows": [
                { "title": "7 Day (Fable)", "window": { "usedPercent": 97.0 } }
            ]
        }
    });
    let b = serde_json::json!({
        "provider": "anthropic",
        "usage": {
            "primary": { "usedPercent": 7.0, "windowMinutes": 300 }
        }
    });
    let group = vec![&a, &b];
    let templates = quota_window_templates(&group);
    assert_eq!(templates, ["5h", "week", "7 Day (Fable)"]);
}

#[test]
fn provider_capacity_stats_sum_binding_fractions_per_window() {
    // Two accounts on the same 5h window at 25% and 7% burn 0.32 accounts'
    // worth of quota, leaving 1.68x; single-account windows are omitted
    // (capacity math is only informative across account multiples).
    let a = serde_json::json!({
        "provider": "anthropic",
        "account": "first",
        "usage": {
            "primary": { "usedPercent": 25.0, "windowMinutes": 300 },
            "secondary": { "usedPercent": 54.0, "windowMinutes": 10080 }
        }
    });
    let b = serde_json::json!({
        "provider": "anthropic",
        "account": "second",
        "usage": {
            "primary": { "usedPercent": 7.0, "windowMinutes": 300 }
        }
    });
    let group = vec![&a, &b];
    let stats = quota_provider_window_stats(&group);
    assert_eq!(stats.len(), 1, "only the shared 5h window qualifies");
    let stat = &stats[0];
    assert_eq!(stat.window, "5h");
    assert_eq!(stat.accounts, 2);
    assert!((stat.used_accounts - 0.32).abs() < 1e-9);
    assert!((stat.remaining_accounts - 1.68).abs() < 1e-9);
}

#[test]
fn point_3_keys_do_not_contribute_to_account_capacity() {
    let account = |name, used| {
        serde_json::json!({
            "provider": "deepseek", "account": name,
            "usage": {"primary": {"usedPercent": used, "windowMinutes": 60}}
        })
    };
    let first = account("first", 20);
    let second = account("second", 40);
    let key = serde_json::json!({"provider":"deepseek", "credentialRef":"apikey:deepseek",
        "usage":{"primary":{"usedPercent":100,"windowMinutes":60}}});
    let stats = quota_provider_window_stats(&[&first, &second, &key]);
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].accounts, 2);
    assert!((stats[0].used_accounts - 0.6).abs() < 1e-9);
    assert!(quota_provider_window_stats(&[&first, &key]).is_empty());
}

#[test]
fn account_header_extras_are_additive_and_absent_safe() {
    // Bare current-wire entry: no extras at all.
    let bare = serde_json::json!({ "provider": "codex", "account": "291f5165" });
    assert!(quota_account_header_extras(&bare, false).is_empty());

    // An entry with optional account and saved-reset details.
    let enriched = serde_json::json!({
        "provider": "codex",
        "account": "operator@example.com",
        "accountInfo": { "email": "operator@example.com", "planType": "pro" },
        "savedResets": { "availableCount": 4 }
    });
    let extras = quota_account_header_extras(&enriched, false);
    // email is the primary label upstream, never repeated in extras.
    assert_eq!(extras.len(), 2, "extras: {extras:?}");
    assert_eq!(extras[0], "plan: pro");
    assert!(extras[1].starts_with("✦ 4 saved resets"));
}

/// A `stale` disclosure renders the BLIND duration (now - since), never
/// the reading's age (now - fetchedAt): the two answer different
/// questions, and the renderer must not reintroduce the conflation the
/// wire field exists to prevent.
#[test]
fn stale_disclosure_renders_blind_duration_not_reading_age() {
    // No disclosure -> no segment; the fresh path is unchanged.
    let fresh = serde_json::json!({ "provider": "codex" });
    assert!(quota_stale_segment(&fresh).is_none());

    // A reading fetched ~2h ago whose refresh began failing ~5m ago: the
    // segment must carry the minutes, not the hours. If the renderer
    // read fetchedAt instead of stale.since, this asserts red.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let iso = |secs: u64| {
        // Render an RFC3339 UTC timestamp without pulling a date crate
        // into the test: reuse the parser as the round-trip oracle.
        let days = secs / 86_400;
        let (mut y, mut rem) = (1970u64, days);
        loop {
            let len = if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                366
            } else {
                365
            };
            if rem < len {
                break;
            }
            rem -= len;
            y += 1;
        }
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let lens = [
            31,
            if leap { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        let mut m = 0;
        while rem >= lens[m] {
            rem -= lens[m];
            m += 1;
        }
        format!(
            "{y:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            m + 1,
            rem + 1,
            (secs % 86_400) / 3600,
            (secs % 3600) / 60,
            secs % 60
        )
    };
    let fetched_at = iso(now - 7_200);
    let since = iso(now - 300);
    // The oracle: the hand-rolled formatter must agree with the parser
    // the renderer uses, or the assertions below test nothing.
    assert_eq!(parse_rfc3339_to_utc_secs(&since), Some(now - 300));

    let entry = serde_json::json!({
        "provider": "codex",
        "fetchedAt": fetched_at,
        "stale": { "since": since, "class": "upstream_failed" }
    });
    let segment = quota_stale_segment(&entry).expect("disclosure renders");
    assert!(
        segment.contains("5m") && !segment.contains("2h"),
        "must render blind time, not reading age: {segment}"
    );
    assert!(segment.contains("upstream_failed"), "{segment}");

    // A classless disclosure still renders, with the cause named absent.
    let unclassified = serde_json::json!({
        "provider": "codex",
        "stale": { "since": since }
    });
    let segment = quota_stale_segment(&unclassified).expect("renders");
    assert!(segment.contains("cause unstated"), "{segment}");
}

#[test]
fn missing_window_renders_as_not_reported_row() {
    let entry = serde_json::json!({
        "provider": "anthropic",
        "account": "person@example.invalid",
        "usage": { "primary": { "usedPercent": 7.0, "windowMinutes": 300 } }
    });
    // Render against a template set that includes a window this account
    // does not report; the line must exist and say so rather than vanish.
    let templates = ["5h".to_string(), "7 Day (Fable)".to_string()];
    let rows = quota_window_rows_for_entry(&entry);
    let by_label: Vec<&str> = rows.iter().map(|(label, _)| label.as_str()).collect();
    assert!(by_label.contains(&"5h"));
    assert!(!by_label.contains(&"7 Day (Fable)"));
    // The not-reported arm is exercised through print_quota_account; here
    // we pin the line formatting primitive it uses.
    let line = format_quota_window_line("5h", &rows[0].1, templates[1].len(), false);
    assert!(line.contains("7% used"), "line: {line}");
    assert!(line.contains("●"), "status dot missing: {line}");
}

#[test]
fn window_slots_are_walked_past_a_hole() {
    // The three slots are positions, not a ranking, and each is filled from
    // its own optional upstream field -- so a middle slot can be absent while
    // a later one is present. Every other fixture here is dense, which means
    // a walker that stopped at the first gap would pass all of them.
    let entry = serde_json::json!({
        "provider": "anthropic",
        "usage": {
            "primary": { "usedPercent": 25.0, "windowMinutes": 300 },
            "tertiary": { "usedPercent": 36.0, "windowMinutes": 10080 }
        }
    });
    let rows = quota_window_rows_for_entry(&entry);
    assert_eq!(
        rows.len(),
        2,
        "a hole at `secondary` must not truncate the walk: {rows:?}"
    );
    // Walking past the hole matters because the LATER slot carries the binding
    // constraint: reporting only the first shows 25% for an account limited at
    // 36%.
    let worst = rows
        .iter()
        .filter_map(|(_, w)| w.get("usedPercent").and_then(Value::as_f64))
        .fold(f64::MIN, f64::max);
    assert_eq!(worst, 36.0, "binding constraint lost: {rows:?}");
}

#[test]
fn table_account_labels_shorten_only_uuid_shapes() {
    assert_eq!(
        shorten_uuid_label("550e8400-e29b-41d4-a716-446655440000"),
        "550e8400"
    );
    assert_eq!(shorten_uuid_label("work"), "work");
    assert_eq!(
        shorten_uuid_label("not-a-uuid-e29b-41d4-a716-446655440000"),
        "not-a-uuid-e29b-41d4-a716-446655440000"
    );
}

/// Two antigravity accounts: the paid one meters four windows, the
/// free-tier one two. Upstream meters nothing else for the free account,
/// and its entry is clean, so no gap row may claim otherwise. Put an
/// `error` on the same entry and the gap rows appear, because then the
/// absence really is unknown.
#[test]
fn a_clean_entry_omits_gap_rows_and_a_degraded_one_shows_them() {
    // Real antigravity shape: extra rate windows keyed by title.
    let extra =
        |title: &str| json!({ "id": title, "title": title, "window": { "usedPercent": 10.0 } });
    let two_windows = json!({
        "usage": { "extraRateWindows": [extra("Gemini Weekly"), extra("3P Weekly")] }
    });
    let templates: Vec<String> = [
        "Gemini Weekly",
        "Gemini Five Hour",
        "3P Weekly",
        "3P Five Hour",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let rows = quota_window_rows_for_entry(&two_windows);
    assert_eq!(rows.len(), 2, "fixture must actually lack two of the four");
    assert!(
        templates
            .iter()
            .filter(|t| rows.iter().any(|(l, _)| l == *t))
            .count()
            == 2,
        "fixture labels must be the template's labels: {rows:?}"
    );

    let clean = quota_window_lines_for_entry(&two_windows, &rows, &templates, 12, false);
    assert_eq!(clean.len(), 2, "clean entry renders only what it reports");
    assert!(
        clean.iter().all(|line| !line.contains("not reported")),
        "{clean:?}"
    );

    let mut degraded = two_windows.clone();
    degraded["error"] = json!("one probe arm failed");
    let rows = quota_window_rows_for_entry(&degraded);
    let lines = quota_window_lines_for_entry(&degraded, &rows, &templates, 12, false);
    assert_eq!(lines.len(), 4, "degraded entry renders the union");
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("not reported"))
            .count(),
        2
    );
}

#[test]
fn spend_pools_render_as_lines_and_the_three_wire_states_stay_distinct() {
    // The deepseek shape: pools present, usage empty. The account holds
    // money and must not render as "no limits reported".
    let with_pools = json!({
        "usage": {},
        "spend": [
            { "id": "granted_balance", "funding": "granted", "basis": "reported",
              "remaining": { "minor": 0, "exponent": 2, "unit": "CNY" } },
            { "id": "topped_up_balance", "funding": "purchased", "basis": "reported",
              "remaining": { "minor": 2402, "exponent": 2, "unit": "CNY" } },
        ],
    });
    let lines = quota_spend_lines_for_entry(&with_pools);
    assert_eq!(
        lines,
        vec![
            "credit  0.00 CNY left · provider grant",
            "credit  24.02 CNY left · bought credit"
        ],
        "each pool renders its own line with minor/10^exponent and verbatim unit"
    );

    // The codex shape: the producer asked, the provider has no credit
    // product. `[]` must produce zero lines, never a "0 credit" line.
    let empty_pools = json!({ "usage": {}, "spend": [] });
    assert!(quota_spend_lines_for_entry(&empty_pools).is_empty());

    // Most providers: spend absent entirely. Also zero lines.
    let absent = json!({ "usage": {} });
    assert!(quota_spend_lines_for_entry(&absent).is_empty());

    // A unit that is not a currency code renders verbatim (minimax
    // reports "credit" when the provider states no currency).
    let free_unit = json!({
        "spend": [{ "funding": "granted",
            "remaining": { "minor": 5, "exponent": 0, "unit": "credit" } }],
    });
    assert_eq!(
        quota_spend_lines_for_entry(&free_unit),
        vec!["credit  5 credit left · provider grant"]
    );
}

#[test]
fn spend_repro_extra_usage_shows_label_and_same_unit_total() {
    let entry = json!({ "spend": [{
        "id": "extra_usage", "label": "Extra usage", "funding": "unknown",
        "basis": "derived", "spendable": true,
        "total": { "minor": 10000, "exponent": 2, "unit": "USD" },
        "remaining": { "minor": 7500, "exponent": 2, "unit": "USD" }
    }] });
    assert_eq!(
        quota_spend_lines_for_entry(&entry),
        vec!["Extra usage  75.00 of 100.00 USD left"]
    );
}

#[test]
fn spend_empty_or_absent_label_falls_back_to_credit() {
    for label in [None, Some("")] {
        let mut pool = json!({ "remaining": { "minor": 7, "exponent": 0, "unit": "points" } });
        if let Some(label) = label {
            pool["label"] = json!(label);
        }
        assert_eq!(
            quota_spend_lines_for_entry(&json!({"spend": [pool]})),
            vec!["credit  7 points left"]
        );
    }
}

#[test]
fn spend_total_without_remaining_shows_stated_limit() {
    let entry = json!({"spend": [{"label": "Allowance", "total": {"minor": 500, "exponent": 2, "unit": "USD"}}]});
    assert_eq!(
        quota_spend_lines_for_entry(&entry),
        vec!["Allowance  limit 5.00 USD"]
    );
}

#[test]
fn spend_reset_shows_date_and_absence_claims_nothing() {
    let entry = json!({"spend": [
        {"label": "Monthly", "remaining": {"minor": 1, "exponent": 0, "unit": "USD"}, "resetsAt": local_noon(10, 1)},
        {"label": "No date", "remaining": {"minor": 1, "exponent": 0, "unit": "USD"}},
        {"label": "Unparsed", "remaining": {"minor": 1, "exponent": 0, "unit": "USD"}, "resetsAt": "next billing cycle"}
    ]});
    assert_eq!(
        quota_spend_lines_for_entry(&entry),
        vec![
            "Monthly  1 USD left · resets 2026-10-01",
            "No date  1 USD left",
            "Unparsed  1 USD left · resets next billing cycle"
        ]
    );
}

#[test]
fn spend_expiry_shows_date_apart_from_reset() {
    let entry = json!({"spend": [
        {"label": "API credit (Max 20x)", "funding": "subscription",
         "remaining": {"minor": 19663, "exponent": 2, "unit": "USD"},
         "total": {"minor": 20000, "exponent": 2, "unit": "USD"},
         "expiresAt": local_noon(11, 6)},
        {"label": "Both", "remaining": {"minor": 1, "exponent": 0, "unit": "USD"},
         "resetsAt": local_noon(10, 1), "expiresAt": local_noon(12, 31)}
    ]});
    assert_eq!(
        quota_spend_lines_for_entry(&entry),
        vec![
            "API credit (Max 20x)  196.63 of 200.00 USD left · expires 2026-11-06 · included in subscription",
            "Both  1 USD left · resets 2026-10-01 · expires 2026-12-31"
        ]
    );
}

fn local_noon(month: u32, day: u32) -> String {
    use chrono::TimeZone;
    chrono::Local
        .with_ymd_and_hms(2026, month, day, 12, 0, 0)
        .unwrap()
        .to_rfc3339()
}

#[test]
fn spend_false_is_stopped_but_absent_spendable_is_unstated() {
    let entry = json!({"spend": [
        {"remaining": {"minor": 1, "exponent": 0, "unit": "USD"}, "spendable": false},
        {"remaining": {"minor": 1, "exponent": 0, "unit": "USD"}}
    ]});
    assert_eq!(
        quota_spend_lines_for_entry(&entry),
        vec!["credit  1 USD left · stopped", "credit  1 USD left"]
    );
}

#[test]
fn spend_unknown_or_new_funding_is_omitted_but_known_funding_describes_cost() {
    let entry = json!({"spend": [
        {"funding": "unknown", "remaining": {"minor": 1, "exponent": 0, "unit": "USD"}},
        {"funding": "future_kind", "remaining": {"minor": 1, "exponent": 0, "unit": "USD"}},
        {"funding": "subscription", "remaining": {"minor": 1, "exponent": 0, "unit": "USD"}}
    ]});
    assert_eq!(
        quota_spend_lines_for_entry(&entry),
        vec![
            "credit  1 USD left",
            "credit  1 USD left",
            "credit  1 USD left · included in subscription"
        ]
    );
}

#[test]
fn spend_mismatched_units_show_each_amounts_own_unit() {
    let entry = json!({"spend": [{
        "remaining": {"minor": 150, "exponent": 2, "unit": "USD"},
        "total": {"minor": 20, "exponent": 0, "unit": "credit"}
    }]});
    assert_eq!(
        quota_spend_lines_for_entry(&entry),
        vec!["credit  1.50 USD of 20 credit left"]
    );
}

#[test]
fn minor_amount_formatting_is_integer_math_with_the_exponent_honoured() {
    assert_eq!(format_minor_amount(2402, 2), "24.02");
    assert_eq!(format_minor_amount(5, 2), "0.05");
    assert_eq!(format_minor_amount(-2402, 2), "-24.02");
    assert_eq!(format_minor_amount(7, 0), "7");
    // A hostile exponent must not panic the renderer.
    assert_eq!(format_minor_amount(1, -3), "1");
}

#[test]
fn empty_quota_table_distinguishes_a_silent_module_from_a_quiet_host() {
    // The producer never returns an empty array for "nothing configured": a
    // host with no usable credentials still returns a full array of
    // unavailable entries. So an empty wire array can only be a cold module
    // or a structural failure, and it must not share a message with the
    // case where every provider answered and none were connected.
    let silent_module = quota_empty_reason(true, false);
    let all_unavailable = quota_empty_reason(false, true);

    assert_ne!(
        silent_module, all_unavailable,
        "an empty wire array must not read the same as a host whose providers all answered"
    );

    // The silent-module case is the only one where something upstream is
    // actually broken, so it has to say so rather than describe the host.
    assert!(
        silent_module.contains("Usage Limits"),
        "empty wire array must name the module, got: {silent_module}"
    );
    assert!(
        !all_unavailable.contains("Usage Limits"),
        "a fully-answered host must not blame the module, got: {all_unavailable}"
    );
}

#[test]
fn quota_default_filters_to_connected_entries_even_without_windows() {
    // The wire signals "connected" by the presence of a usage object, never
    // an explicit ok flag (the real module emits usage OR error, no ok key).
    let providers = vec![
        serde_json::json!({
            "provider": "connected",
            "usage": { "primary": { "usedPercent": 0.0 } }
        }),
        serde_json::json!({
            "provider": "empty-windows",
            "usage": {}
        }),
        serde_json::json!({
            "provider": "unavailable",
            "error": "no session: no API key set"
        }),
        serde_json::json!({
            "provider": "missing-usage"
        }),
    ];

    let default_entries = quota_entries_for_table(&providers, None, false);
    let default_ids = default_entries
        .iter()
        .map(|entry| provider_id(entry))
        .collect::<Vec<_>>();
    assert_eq!(default_ids, ["connected", "empty-windows"]);
    let empty_windows = default_entries
        .iter()
        .find(|entry| provider_id(entry) == "empty-windows")
        .expect("connected empty-window entry");
    assert!(quota_window_rows_for_entry(empty_windows).is_empty());

    assert_eq!(quota_entries_for_table(&providers, None, true).len(), 4);
    assert_eq!(
        quota_entries_for_table(&providers, Some("unavailable"), false).len(),
        1
    );
}

/// The whole point of the split is that the second number is trustworthy, so
/// it must be zero when every degraded provider is degraded for a reason
/// nobody can act on. A count that is permanently non-zero while nothing is
/// wrong stops being read within a week.
#[test]
fn a_never_configured_provider_is_not_counted_as_failing() {
    for class in ["credential_absent", "no_quota_reported"] {
        let entry = serde_json::json!({
            "provider": "p", "error": "x", "errorClass": class
        });
        assert_eq!(
            quota_disconnect_kind(&entry),
            QuotaDisconnectKind::Inert,
            "{class} must not land in a bucket that implies work"
        );
    }
}

/// A credential that broke this morning is the case the split exists to
/// surface. Exercised across every actionable class the producer ships today
/// rather than one representative, so a class going quiet is a failure here
/// rather than a silent drop in the count.
#[test]
fn a_broken_credential_is_counted_as_failing() {
    for class in [
        "credential_unusable",
        "credential_rejected",
        "upstream_failed",
        "decode_failed",
    ] {
        let entry = serde_json::json!({
            "provider": "p", "error": "x", "errorClass": class
        });
        assert_eq!(
            quota_disconnect_kind(&entry),
            QuotaDisconnectKind::UserFixable,
            "{class} names something a person can fix"
        );
    }
}

/// A failure inside the quota module is real and NOT the reader's to fix.
/// Putting it beside a broken credential would tell them to go re-authorise
/// something that is working — a bucket whose implied action cannot succeed
/// is worse than an unlabelled one, because it directs the work confidently.
#[test]
fn a_failure_inside_the_quota_module_is_not_blamed_on_the_user() {
    let entry = serde_json::json!({
        "provider": "p", "error": "internal error: provider fetch panicked",
        "errorClass": "internal_error"
    });
    assert_eq!(
        quota_disconnect_kind(&entry),
        QuotaDisconnectKind::ModuleDefect
    );
}

/// The class list is open and grows on the producer's side. A class this
/// build has never seen must surface rather than be filed under "nothing to
/// do" — the direction matters, because the quiet failure is the one that
/// reproduces the blindness the field was added to remove.
#[test]
fn a_class_this_build_has_never_seen_still_surfaces() {
    let entry = serde_json::json!({
        "provider": "p", "error": "something new", "errorClass": "a_class_from_the_future"
    });
    assert_eq!(
        quota_disconnect_kind(&entry),
        QuotaDisconnectKind::UserFixable
    );
}

/// A provider with only degraded accounts stays named in the default view.
/// Otherwise it looks unconfigured, and people may check provider bindings
/// instead of the credential. A never-configured provider stays hidden.
#[test]
fn a_fully_degraded_provider_stays_in_the_default_table() {
    let providers = vec![
        serde_json::json!({
            "provider": "claude", "error": "credential requires authentication",
            "errorClass": "credential_unusable"
        }),
        serde_json::json!({ "provider": "idle", "error": "x", "errorClass": "credential_absent" }),
    ];
    let entries = quota_entries_for_table(&providers, None, false);
    let ids: Vec<_> = entries.iter().map(|e| provider_id(e)).collect();
    assert!(
        ids.contains(&"claude".to_string()),
        "a classified degraded provider must render as a named section, got {ids:?}"
    );
    assert!(
        !ids.contains(&"idle".to_string()),
        "an inert never-configured provider stays summary-only, got {ids:?}"
    );
}

#[test]
fn quota_hides_no_plan_rows_only_in_the_default_view() {
    let providers = [
        json!({"provider": "claude", "account": "no-plan", "errorClass": "no_quota_reported"}),
        json!({"provider": "claude", "account": "rejected", "errorClass": "credential_rejected"}),
        json!({"provider": "claude", "account": "unusable", "errorClass": "credential_unusable"}),
        json!({"provider": "claude", "account": "absent", "errorClass": "credential_absent"}),
        json!({"provider": "jetbrains", "errorClass": "no_quota_reported"}),
    ];
    for (filter, verbose, expected) in [
        (None, false, &providers[1..3]),
        (None, true, &providers[..]),
        (Some("claude"), false, &providers[..4]),
        (Some("jetbrains"), false, &providers[4..]),
    ] {
        let entries = quota_entries_for_table(&providers, filter, verbose);
        let expected = expected.iter().collect::<Vec<_>>();
        assert_eq!(entries, expected, "filter={filter:?}, verbose={verbose}");
    }
}

/// A producer predating the field must render exactly as it did before, or
/// shipping this turns every disconnected provider on an older fleet into an
/// alarm. Not vacuous: the entry really is disconnected, so it cannot pass by
/// being mistaken for a healthy one.
#[test]
fn an_entry_with_no_class_is_not_counted_as_failing() {
    let entry = serde_json::json!({ "provider": "p", "error": "no session: x" });
    assert!(!quota_entry_is_connected(&entry));
    assert_eq!(quota_disconnect_kind(&entry), QuotaDisconnectKind::Inert);
}

#[test]
fn quota_verbose_flag_is_parsed_and_documented() {
    let command = parse_command(
        "quota",
        &[OsString::from("anthropic"), OsString::from("--verbose")],
    )
    .unwrap();
    assert!(matches!(
        command,
        Command::Quota {
            provider_id: Some(provider_id),
            verbose: true,
            redact: false,
        } if provider_id == "anthropic"
    ));
    assert!(QUOTA_HELP.contains("--verbose"));
}

/// Under `--redact` the account header drops the organization name, which
/// often names the account's owner, and keeps the plan type, which names
/// nobody. The pseudonym that replaces the email is tested with its rule
/// in `ck_ui::quota`.
#[test]
fn redact_drops_the_org_from_the_account_header_and_keeps_the_plan() {
    let entry = json!({
        "account": "11111111-2222-3333-4444-555555555555",
        "accountInfo": {
            "email": "alex@example.com",
            "orgName": "Alex's Organization",
            "planType": "max",
        },
    });

    let redacted = quota_account_header_extras(&entry, true);
    assert!(
        !redacted.iter().any(|e| e.contains("Organization")),
        "org name survived redaction: {redacted:?}"
    );
    assert!(redacted.iter().any(|e| e == "plan: max"));

    let visible = quota_account_header_extras(&entry, false);
    assert!(visible.iter().any(|e| e == "Alex's Organization"));
}

/// An identifying field that `--redact` doesn't know about must not reach
/// redacted output.
///
/// `--redact` hides the fields it names. A new identifying field on
/// `accountInfo` reaches output only if the header starts printing it,
/// and then it would show under `--redact` too unless the header also
/// hides it there. A provider profile can carry a person's full name,
/// display name and organization name, and the quota module may start
/// passing them on.
///
/// The header reads only the fields it names rather than every field in
/// the map, so an unknown field stays hidden until someone adds it to the
/// header. This test catches that moment: the fixture carries such fields,
/// and redacted output must not contain them, so adding one to the header
/// without hiding it under `--redact` fails here.
///
/// It can't catch a field under a name the fixture doesn't carry. Hiding
/// every `accountInfo` field unless it is known to be safe would.
#[test]
fn an_unclassified_identity_field_does_not_reach_redacted_output() {
    let entry = json!({
        "account": "11111111-2222-3333-4444-555555555555",
        "accountInfo": {
            "email": "alex@example.com",
            "orgName": "Alex's Organization",
            "planType": "max",
            // Identity fields a provider profile carries. None is shown
            // today; each would leak if it were added to the header
            // without being hidden under --redact.
            "fullName": "Alex Example",
            "displayName": "Alex",
            "organizationName": "Alex's Organization",
        },
    });

    let redacted = quota_account_header_extras(&entry, true).join(" | ");
    for leaked in ["Alex", "Example", "Organization", "alex@example.com"] {
        assert!(
            !redacted.contains(leaked),
            "an identifying value reached redacted output: {leaked:?} in {redacted:?}"
        );
    }
    assert!(
        redacted.contains("plan: max"),
        "the plan type identifies nobody and is the point of the screenshot: {redacted:?}"
    );
}

/// A `latest` row shaped like astrocyte's `Observation` (the
/// `multiplier_observation` columns as `spend.multiplier.report` serves
/// them), with the fields the renderer does not read kept so the fixture
/// stays a faithful sample of the wire shape.
fn multiplier_observation_fixture(provider: &str) -> Value {
    json!({
        "observation_id": 1,
        "quota_provider": provider,
        "observation_day": "2026-09-25",
        "snapshot_at_ms": 1_790_000_000_000_i64,
        "interval_start_ms": 1_789_913_600_000_i64,
        "interval_end_ms": 1_790_000_000_000_i64,
        "token_interval_start_ms": 1_789_913_600_000_i64,
        "token_interval_end_ms": 1_790_000_000_000_i64,
        "window_pool_key": "weekly",
        "window_minutes": 10080,
        "input_tokens": 1000,
        "cache_read_tokens": 0,
        "cache_write_tokens": 0,
        "output_tokens": 500,
        "reasoning_tokens": 0,
        "api_nanos": 898_000_000_i64,
        "api_nanos_by_model": [],
        "unpriced_tokens": [],
        "tokens_outside_quota_coverage": 0,
        "base_rate_tier_untested_tokens": 0,
        "subscription_nanos": 20_000_000,
        "fee_paid_nanos": 10_000_000,
        "delta_percent": 2.5,
        "accounts_included_count": 5,
        "accounts_included": [
            {"account": "a1", "email": "one@example.com"},
            {"account": "a2", "email": "two@example.com"},
            {"account": "a3"},
            {"account": "a4"},
            {"account": "a5"}
        ],
        "accounts_excluded": [],
        "excluded_pairs": {},
        "low_resolution": false,
        "scope_rules": [],
        "plan_prices": [],
        "catalog_resolved_at_ms": 1_790_000_000_000_i64,
        "api_twins": {},
        "reasoning_billed_as_output": [],
        "error_deflating": "",
        "error_inflating": "",
        "multiplier": 44.9,
        "fee_multiplier": 89.8,
    })
}

#[test]
fn subscription_value_renders_one_line_per_provider_with_fee_multiplier() {
    let mut codex = multiplier_observation_fixture("codex");
    codex["fee_multiplier"] = json!(53.84);
    codex["accounts_included"] = json!([{"account": "c1"}, {"account": "c2"}]);
    let lines = subscription_value_render(
        &[multiplier_observation_fixture("claude"), codex],
        None,
        false,
    );
    assert_eq!(
        lines,
        vec![
            "value vs API list price (last 7 days)",
            "  claude  89.8x the fee · 5 accounts · 2026-09-25",
            "  codex   53.8x the fee · 2 accounts · 2026-09-25",
        ]
    );
    let joined = lines.join("\n");
    assert!(
        !joined.contains("example.com") && !joined.contains("a1"),
        "account identities must never be rendered: {joined}"
    );
}

#[test]
fn subscription_value_null_fee_multiplier_says_not_enough_usage() {
    let mut row = multiplier_observation_fixture("claude");
    row["fee_multiplier"] = Value::Null;
    row["multiplier"] = Value::Null;
    assert_eq!(
        subscription_value_render(&[row], None, false),
        vec![
            "value vs API list price (last 7 days)",
            "  claude  not enough usage yet",
        ]
    );
}

#[test]
fn subscription_value_marks_low_resolution() {
    let mut row = multiplier_observation_fixture("claude");
    row["low_resolution"] = json!(true);
    assert_eq!(
        subscription_value_render(&[row], None, false)[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25 · low resolution"
    );
}

#[test]
fn subscription_value_unpriced_tokens_make_the_figure_approximate() {
    let mut row = multiplier_observation_fixture("claude");
    row["unpriced_tokens"] = json!([{
        "reason": "no_rate",
        "model": "mystery-model",
        "role": "input",
        "tokens": 1200,
        "measurements": 3
    }]);
    assert_eq!(
        subscription_value_render(std::slice::from_ref(&row), None, false)[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25 · approximate"
    );
    assert_eq!(
        subscription_value_render(&[row], None, true)[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25 · approximate (some usage not priced)"
    );
}

#[test]
fn subscription_value_excluded_accounts_make_the_figure_approximate() {
    let mut row = multiplier_observation_fixture("claude");
    row["accounts_excluded"] = json!([{"account": "x1"}, {"account": "x2"}]);
    assert_eq!(
        subscription_value_render(std::slice::from_ref(&row), None, false)[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25 · approximate"
    );
    assert_eq!(
        subscription_value_render(&[row], None, true)[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25 · approximate (2 accounts not in the fee)"
    );
}

#[test]
fn subscription_value_base_rate_tokens_make_the_figure_approximate() {
    let mut row = multiplier_observation_fixture("claude");
    row["base_rate_tier_untested_tokens"] = json!(263_400_000_i64);
    assert_eq!(
        subscription_value_render(std::slice::from_ref(&row), None, false)[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25 · approximate"
    );
    assert_eq!(
        subscription_value_render(&[row], None, true)[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25 · approximate (263M tokens priced at base rate)"
    );
}

/// Requests that recorded no speed mode are priced at the standard rate, so
/// the figure reads low wherever the model also charges more for a fast
/// mode. The count is stored on each model line, so the reason sums them.
#[test]
fn subscription_value_mode_unrecorded_tokens_make_the_figure_approximate() {
    let mut row = multiplier_observation_fixture("codex");
    row["api_nanos_by_model"] = json!([
        {"model": "openai/gpt-5.6", "mode_unrecorded_tokens": 4_000_000_000_i64},
        {"model": "openai/gpt-5.6-mini", "mode_unrecorded_tokens": 1_100_000_000_i64},
        {"model": "openai/o5", "mode_unrecorded_tokens": 0}
    ]);
    assert_eq!(
        subscription_value_render(std::slice::from_ref(&row), None, false)[1],
        "  codex  89.8x the fee · 5 accounts · 2026-09-25 · approximate"
    );
    assert_eq!(
        subscription_value_render(&[row], None, true)[1],
        "  codex  89.8x the fee · 5 accounts · 2026-09-25 · approximate (5.1B tokens with no recorded speed mode)"
    );
}

/// Model lines written before speed-mode tracking existed have no count,
/// so they add nothing and do not make the figure approximate.
#[test]
fn subscription_value_model_lines_without_a_mode_count_are_not_approximate() {
    let mut row = multiplier_observation_fixture("claude");
    row["api_nanos_by_model"] = json!([{"model": "anthropic/opus-5.5"}]);
    assert_eq!(
        subscription_value_render(&[row], None, true)[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25"
    );
}

/// All three triggers at once: one `approximate` clause, never repeated,
/// with every reason listed under --verbose; the rows' error-band strings
/// (written for the other multiplier) never appear.
#[test]
fn subscription_value_verbose_lists_every_approximation_reason_in_one_clause() {
    let mut row = multiplier_observation_fixture("claude");
    row["unpriced_tokens"] = json!([{
        "reason": "no_rate", "model": "m", "role": "input", "tokens": 1, "measurements": 1
    }]);
    row["accounts_excluded"] = json!([{"account": "x1"}]);
    row["base_rate_tier_untested_tokens"] = json!(263_000_000_i64);
    row["error_deflating"] = json!("DEFLATING-BAND");
    row["error_inflating"] = json!("INFLATING-BAND");
    let quiet = subscription_value_render(std::slice::from_ref(&row), None, false);
    let verbose = subscription_value_render(&[row], None, true);
    assert_eq!(
        quiet[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25 · approximate"
    );
    assert_eq!(
        verbose[1],
        "  claude  89.8x the fee · 5 accounts · 2026-09-25 · approximate (some usage not priced, 1 account not in the fee, 263M tokens priced at base rate)"
    );
    for line in quiet.iter().chain(&verbose) {
        assert!(!line.contains("BAND"), "error band rendered: {line}");
    }
}

#[test]
fn subscription_value_provider_filter_keeps_only_the_matching_provider() {
    let rows = [
        multiplier_observation_fixture("claude"),
        multiplier_observation_fixture("codex"),
    ];
    assert_eq!(
        subscription_value_render(&rows, Some("codex"), false),
        vec![
            "value vs API list price (last 7 days)",
            "  codex  89.8x the fee · 5 accounts · 2026-09-25",
        ]
    );
    assert!(subscription_value_render(&rows, Some("gemini"), false).is_empty());
}

#[test]
fn subscription_value_empty_latest_prints_no_heading() {
    assert!(subscription_value_render(&[], None, false).is_empty());
}

#[test]
fn subscription_value_error_keeps_only_the_module_error_code() {
    assert_eq!(
        subscription_value_error(&CkError::rejected(
            "invalid_range — from_ms 5 must be non-negative and earlier than to_ms 1".into()
        )),
        "invalid_range"
    );
}

/// Parsing keeps `--redact` on the quota command, and quota help
/// advertises it. The integration tests in `ck_quota_output` check that
/// combining it with `--json` is a usage error.
#[test]
fn redact_is_parsed_as_a_render_flag_and_is_documented() {
    let command = parse_command(
        "quota",
        &[OsString::from("--redact"), OsString::from("claude")],
    )
    .unwrap();
    assert!(matches!(
        command,
        Command::Quota {
            provider_id: Some(provider_id),
            verbose: false,
            redact: true,
        } if provider_id == "claude"
    ));
    assert!(QUOTA_HELP.contains("--redact"));
}
