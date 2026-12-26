#![forbid(unsafe_code)]

//! `ck quota` prints pinned default and verbose tables for recorded `usage.get`
//! rows covering every window shape (the three slots and `extraRateWindows`,
//! whose numbers sit under `window`), spend pools, a failing account, and
//! disconnected rows. Accounts are invented; reset times are in the past so
//! the output doesn't move with the clock.
//!
//! The same rows also check `--redact`: no email, account id or organization
//! name reaches its output, error text included, and `--json --redact` is
//! refused instead of printing the unredacted reply.

#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use cortexkit_test_support::{dev_command, ScratchDir};
use serde_json::{json, Value};

mod common;

struct Daemon {
    root: ScratchDir,
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(pid) = fs::read_to_string(self.root.join("insula.pid"))
            .ok()
            .and_then(|p| p.trim().parse::<i32>().ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
}

impl Daemon {
    fn connection(&self) -> PathBuf {
        self.root
            .join("runtime")
            .join(subc_transport::CONNECTION_FILE_NAME)
    }

    fn ck(&self, args: &[&str]) -> String {
        let mut command = dev_command(common::ckdev_ck());
        common::kit::isolate_client(&mut command, &self.root.join("client"));
        let out = command
            .env("TZ", "UTC")
            .arg("--subc")
            .arg(self.connection())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ck {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}

fn usage_rows() -> Value {
    json!([
        {
            "provider": "claude",
            "account": "acct-ops",
            "accountInfo": { "email": "ops@example.test", "orgName": "Ops Example Org", "planType": "max" },
            "usage": {
                "primary": { "usedPercent": 25.0, "windowMinutes": 300, "resetsAt": "2020-01-01T05:00:00Z" },
                "secondary": { "usedPercent": 40.0, "rawUsedPercent": 60.0, "windowMinutes": 10080, "resetsAt": "2020-01-07T00:00:00Z" },
                "extraRateWindows": [
                    { "id": "opus-weekly", "title": "Opus weekly",
                      "window": { "usedPercent": 70.0, "windowMinutes": 10080, "windowKind": "weekly", "resetsAt": "2020-01-07T00:00:00Z" } }
                ]
            }
        },
        {
            "provider": "claude",
            "account": "acct-dev",
            "accountInfo": { "email": "dev@example.test" },
            "error": "token expired for dev@example.test",
            "errorClass": "credential_expired"
        },
        {
            "provider": "antigravity",
            "account": "acct-ag",
            "accountInfo": { "email": "ag@example.test" },
            "usage": { "extraRateWindows": [
                { "id": "gemini-weekly", "title": "Gemini Models weekly",
                  "window": { "resetsAt": "2020-01-03T22:00:53Z", "usedPercent": 100.0, "windowKind": "weekly", "windowMinutes": 10080 } },
                { "id": "3p-weekly", "title": "Claude and GPT models weekly",
                  "window": { "resetsAt": "2020-01-01T21:23:30Z", "usedPercent": 100.0, "windowKind": "weekly", "windowMinutes": 10080 } }
            ]}
        },
        {
            "provider": "claude-console",
            "account": "0f1e2d3c-aaaa-bbbb-cccc-000000000001",
            "usage": {},
            "spend": [
                { "basis": "reported", "expiresAt": "2020-01-25T00:00:00Z", "funding": "subscription", "id": "pool-1",
                  "label": "API credit (Max 20x)",
                  "remaining": { "exponent": 2, "minor": 19663, "unit": "USD" },
                  "total": { "exponent": 2, "minor": 20000, "unit": "USD" } },
                { "basis": "reported", "funding": "purchased", "id": "pool-2", "label": "Bought credit",
                  "remaining": { "exponent": 2, "minor": 500, "unit": "USD" } }
            ]
        },
        {
            "provider": "deepseek",
            "usage": {},
            "spend": [{ "label": "Balance", "remaining": { "exponent": 2, "minor": 2402, "unit": "CNY" } }]
        },
        { "provider": "codebuff", "error": "no session", "errorClass": "credential_absent" },
        { "provider": "jetbrains", "error": "no quota reported", "errorClass": "no_quota_reported" },
        { "provider": "kimi", "error": "the quota module crashed", "errorClass": "internal_error" }
    ])
}

fn boot() -> Daemon {
    boot_with_rows(usage_rows())
}

fn boot_with_rows(rows: Value) -> Daemon {
    let root = ScratchDir::new("ck-quota-output");
    for dir in ["config/cortexkit", "runtime", "data/cortexkit/run"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let config = json!({
        "version": 1,
        "modules": {
            "insula": {
                "program": env!("CARGO_BIN_EXE_fake-aft-stub"),
                "env": {
                    "FAKE_AFT_MODULE_ID": "insula",
                    "FAKE_AFT_ROLE": "management_surface",
                    "FAKE_AFT_PID_PATH": root.join("insula.pid"),
                    "FAKE_AFT_USAGE_GET_FIXTURE": rows.to_string(),
                }
            }
        }
    });
    fs::write(
        root.join("config/cortexkit/subc.jsonc"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let child = dev_command(common::ckdev_subc())
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("SUBC_PORT", "0")
        .env("SUBC_CGROUP_PLACEMENT", "disabled")
        .env_remove("CK_LOG")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let daemon = Daemon { root, child };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline, "insula never registered");
        if daemon.connection().exists() {
            let mut command = dev_command(common::ckdev_ck());
            common::kit::isolate_client(&mut command, &daemon.root.join("client"));
            let out = command
                .arg("--subc")
                .arg(daemon.connection())
                .args(["module", "status", "insula", "--json"])
                .output()
                .unwrap();
            if serde_json::from_slice::<Value>(&out.stdout)
                .is_ok_and(|status| status["module"]["live"] == true)
            {
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    daemon
}

#[test]
fn point_1_and_2_recorded_keys_print_individually_and_redact() {
    let ten = "      ● 1h  ██░░░░░░░░░░░░░░  10% used · resets Jan 15 13:00 UTC\n";
    let seventy = "      ● 1h  ███████████░░░░░  70% used · resets Jan 15 13:00 UTC\n";
    for (name, fixture, plain, redacted) in [
        (
            "two-keys",
            include_str!("../../ck-ui/tests/fixtures/quota-wire-v6/usage-get-two-keys.json"),
            format!("DeepSeek — 2 keys\n  ● DeepSeek · fetched <age> ago\n{ten}  ● server · fetched <age> ago\n{seventy}"),
            format!("DeepSeek — 2 keys\n  ● account · fetched <age> ago\n{ten}  ● account · fetched <age> ago\n{seventy}"),
        ),
        (
            "one-failing",
            include_str!("../../ck-ui/tests/fixtures/quota-wire-v6/usage-get-one-failing.json"),
            format!("DeepSeek — 2 keys\n  ● DeepSeek · fetched <age> ago\n{ten}  ○ apikey:deepseek:server (server) [credential_rejected] — unauthorized: synthetic key rejected\n"),
            format!("DeepSeek — 2 keys\n  ● account · fetched <age> ago\n{ten}  ○ account [credential_rejected] — unauthorized: synthetic key rejected\n"),
        ),
        (
            "other-computer",
            include_str!("../../ck-ui/tests/fixtures/quota-wire-v6/usage-get-other-computer.json"),
            format!("DeepSeek — 1 key\n  ● desktop-copy · fetched <age> ago\n{ten}"),
            format!("DeepSeek — 1 key\n  ● account · fetched <age> ago\n{ten}"),
        ),
        (
            "unnamed-sign-in",
            include_str!("../../ck-ui/tests/fixtures/quota-wire-v6/usage-get-unnamed-sign-in.json"),
            format!("Claude — 1 key\n  ● Claude · fetched <age> ago\n{ten}"),
            format!("Claude — 1 key\n  ● account · fetched <age> ago\n{ten}"),
        ),
    ] {
        let reply: Value = serde_json::from_str(fixture).unwrap();
        let daemon = boot_with_rows(reply["result"].clone());
        for (args, expected) in [(vec!["quota"], plain), (vec!["quota", "--redact"], redacted)] {
            let got = daemon.ck(&args);
            let normalized = got.lines().map(|line| match line.split_once(" · fetched ") {
                Some((prefix, _)) => format!("{prefix} · fetched <age> ago\n"),
                None => format!("{line}\n"),
            }).collect::<String>();
            assert_eq!(normalized, expected, "{name} {args:?}");
        }
    }
}

#[test]
fn point_2_mixed_provider_counts_accounts_and_keys_separately() {
    let reply: Value = serde_json::from_str(include_str!(
        "../../ck-ui/tests/fixtures/quota-wire-v6/usage-get-two-keys.json"
    ))
    .unwrap();
    let mut rows = reply["result"].as_array().unwrap().clone();
    rows.push(
        json!({"provider":"deepseek", "account":"verified", "usage":{
        "primary":{"usedPercent":20,"windowMinutes":60}}}),
    );
    let got = boot_with_rows(Value::Array(rows)).ck(&["quota"]);
    assert!(got.starts_with("DeepSeek — 1 account, 2 keys\n"), "{got}");
    assert!(!got.contains("capacity:"), "{got}");
}

const QUOTA_DEFAULT: &str = "Antigravity — 1 account\n  ● ag@example.test\n      ● Gemini Models weekly          ████████████████  100% used · resets Jan 03 22:00 UTC\n      ● Claude and GPT models weekly  ████████████████  100% used · resets Jan 01 21:23 UTC\n\nClaude — 2 accounts\n  ● ops@example.test · Ops Example Org · plan: max\n      ● 5h           ████░░░░░░░░░░░░  25% used · resets Jan 01 05:00 UTC\n      ● week         ██████████░░░░░░  60% used (40% eff · resets banked) · resets Jan 07 00:00 UTC\n      ● Opus weekly  ███████████░░░░░  70% used · resets Jan 07 00:00 UTC\n  ○ dev@example.test [credential_expired] — token expired for dev@example.test\n\nKimi — 1 account\n  ○ account [quota-module defect] — the quota module crashed\n\nClaude Console — 1 account\n  ● 0f1e2d3c\n      API credit (Max 20x)  196.63 of 200.00 USD left · expires 2020-01-25 · included in subscription\n      Bought credit  5.00 USD left · bought credit\n\nDeepseek — 1 account\n  ● account\n      Balance  24.02 CNY left\n\n2 providers not configured\n";
const QUOTA_VERBOSE: &str = "Antigravity — 1 account\n  ● ag@example.test\n      ● Gemini Models weekly          ████████████████  100% used · resets Jan 03 22:00 UTC\n      ● Claude and GPT models weekly  ████████████████  100% used · resets Jan 01 21:23 UTC\n\nClaude — 2 accounts\n  ● ops@example.test · Ops Example Org · plan: max\n      ● 5h           ████░░░░░░░░░░░░  25% used · resets Jan 01 05:00 UTC\n      ● week         ██████████░░░░░░  60% used (40% eff · resets banked) · resets Jan 07 00:00 UTC\n      ● Opus weekly  ███████████░░░░░  70% used · resets Jan 07 00:00 UTC\n  ○ dev@example.test [credential_expired] — token expired for dev@example.test\n\nCodebuff — 1 account\n  ○ account — no session\n\nJetbrains — 1 account\n  ○ account — no quota reported\n\nKimi — 1 account\n  ○ account [quota-module defect] — the quota module crashed\n\nClaude Console — 1 account\n  ● 0f1e2d3c\n      API credit (Max 20x)  196.63 of 200.00 USD left · expires 2020-01-25 · included in subscription\n      Bought credit  5.00 USD left · bought credit\n\nDeepseek — 1 account\n  ● account\n      Balance  24.02 CNY left\n";

#[test]
fn ck_quota_prints_pinned_default_and_verbose_text() {
    let daemon = boot();
    let cases = [
        (["quota"].as_slice(), QUOTA_DEFAULT),
        (["quota", "--verbose"].as_slice(), QUOTA_VERBOSE),
    ];
    let mut report = String::new();
    for (args, want) in cases {
        let want = want
            .replace("Kimi — 1 account\n  ○ account", "Kimi — 1 key\n  ○ Kimi")
            .replace(
                "Codebuff — 1 account\n  ○ account",
                "Codebuff — 1 key\n  ○ Codebuff",
            )
            .replace(
                "Jetbrains — 1 account\n  ○ account",
                "Jetbrains — 1 key\n  ○ Jetbrains",
            )
            .replace(
                "Deepseek — 1 account\n  ● account",
                "DeepSeek — 1 key\n  ● DeepSeek",
            );
        let got = daemon.ck(args);
        if got != want {
            report += &format!("ck {args:?}\n--- got ---\n{got:?}\n--- want ---\n{want:?}\n");
        }
    }
    assert!(report.is_empty(), "{report}");
}

#[test]
fn ck_quota_reports_the_no_plan_reason_for_a_named_provider() {
    let daemon = boot();
    for args in [
        ["quota", "jetbrains"].as_slice(),
        ["quota", "--verbose", "jetbrains"].as_slice(),
    ] {
        assert_eq!(
            daemon.ck(args),
            "Jetbrains — 1 key\n  ○ Jetbrains — no quota reported\n"
        );
    }
    assert_eq!(
        daemon.ck(&["quota", "codebuff"]),
        "Codebuff — 1 key\n  ○ Codebuff — no session\n"
    );
}

/// For these rows, default and verbose `--redact` output omit the known email,
/// account-id and organization-name substrings. The plan stays visible, and
/// the expired-token error keeps its message with an `account ` pseudonym in
/// place of the email it quoted.
#[test]
fn ck_quota_redact_hides_identities_in_names_headers_and_error_text() {
    let daemon = boot();
    for args in [
        ["quota", "--redact"].as_slice(),
        ["quota", "--verbose", "--redact"].as_slice(),
    ] {
        let got = daemon.ck(args);
        for leaked in ["@example.test", "acct-", "0f1e2d3c", "Ops Example Org"] {
            assert!(
                !got.contains(leaked),
                "ck {args:?} printed {leaked:?}:\n{got}"
            );
        }
        assert!(
            got.contains(" · plan: max\n"),
            "ck {args:?} lost the plan:\n{got}"
        );
        assert!(
            got.contains("[credential_expired] — token expired for account "),
            "ck {args:?} dropped or did not mask the error text:\n{got}"
        );
    }
}

/// `ck --json quota --redact` is refused before connecting, in either flag
/// order. JSON output is the unredacted reply, so printing it would show every
/// identity while the caller believes it redacted.
#[test]
fn ck_json_quota_redact_is_refused_before_connecting() {
    let root = ScratchDir::new("ck-quota-json-redact");
    for args in [
        ["--json", "quota", "--redact"],
        ["quota", "--redact", "--json"],
    ] {
        let mut command = dev_command(common::ckdev_ck());
        common::kit::isolate_client(&mut command, &root.join("client"));
        let out = command
            .arg("--subc")
            .arg(root.join("no-daemon-here"))
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "ck {args:?}: {stderr}");
        assert!(out.stdout.is_empty(), "ck {args:?} printed output");
        assert!(
            stderr.contains("--redact cannot be used with --json"),
            "ck {args:?}: {stderr}"
        );
    }
}
