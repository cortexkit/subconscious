//! Renders each screen at the sizes the design was drawn at and compares it
//! cell for cell with the frames in `tests/golden/`: glyphs with `.txt`, and
//! style roles with `.styles`. The frames are the specification; there is no
//! switch to rewrite them from the app's output.

use ck_ui::app::{App, Overlay, Request, Tab};
use ck_ui::glyphs::{use_on_this_thread, Glyphs};
use ck_ui::live::settings::{PreviewOutcome, PreviewReply};
use ck_ui::model::{Daemon, LogLevel, LogLine, ServiceStatus};
use ck_ui::screens::logs::LogState;
use ck_ui::theme::Bg;
use ck_ui::time::{Timestamp, UtcOffset};
use ck_ui::{Snapshot, Theme};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;
use ratatui::Terminal;

#[path = "fixtures/resource_snapshot.rs"]
mod resource_fixture;

#[path = "fixtures/setup_views.rs"]
mod setup_views;

const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden");

/// The design frames' state: broca selected in Modules, "br" typed in the
/// palette, the first attention row selected, clock tick 0.
fn app() -> App {
    let mut app = App::new(Theme::test());
    app.mod_sel = 3;
    app.palette_query = "br".to_string();
    app
}

fn render_at(app: &App, snap: &Snapshot, w: u16, h: u16, now: Timestamp) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|f| app.render(f.buffer_mut(), snap, now))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn glyph_rows(buf: &Buffer) -> Vec<String> {
    let a = buf.area;
    (0..a.height)
        .map(|y| (0..a.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect()
}

/// Style runs in the golden format: `y x len fg bg mods` for every run of
/// cells sharing a style other than plain.
fn style_runs(buf: &Buffer) -> Vec<String> {
    let a = buf.area;
    let mut runs = Vec::new();
    for y in 0..a.height {
        let role = |x: u16| {
            let c = &buf[(x, y)];
            Theme::test_roles(c.fg, c.bg, c.modifier)
        };
        let mut x = 0;
        while x < a.width {
            let r = role(x);
            let mut n = 1;
            while x + n < a.width && role(x + n) == r {
                n += 1;
            }
            if r != ("-".into(), "-".into(), String::new()) {
                let mods = if r.2.is_empty() { "-" } else { &r.2 };
                runs.push(format!("{y} {x} {n} {} {} {mods}", r.0, r.1));
            }
            x += n;
        }
    }
    runs
}

fn check(name: &str, app: &App, snap: &Snapshot) {
    check_at(name, app, snap, Snapshot::fixture_now());
}

fn check_at(name: &str, app: &App, snap: &Snapshot, now: Timestamp) {
    let (w, h) = frame_size(name);
    compare(name, &render_at(app, snap, w, h, now));
}

/// A golden name's size: `home-120x36` is 120 by 36.
fn frame_size(name: &str) -> (u16, u16) {
    let size = name.rsplit('-').next().unwrap();
    let (w, h) = size.split_once('x').unwrap();
    (w.parse().unwrap(), h.parse().unwrap())
}

fn compare(name: &str, buf: &Buffer) {
    let want_txt = std::fs::read_to_string(format!("{GOLDEN}/{name}.txt")).unwrap();
    let want_styles = std::fs::read_to_string(format!("{GOLDEN}/{name}.styles")).unwrap();
    let want_rows: Vec<&str> = want_txt.lines().collect();
    let got_rows = glyph_rows(buf);
    let want_runs: Vec<&str> = want_styles.lines().filter(|l| !l.is_empty()).collect();
    let got_runs = style_runs(buf);

    let mut report = String::new();
    let mut shown = 0;
    for y in 0..want_rows.len().max(got_rows.len()) {
        let want = want_rows.get(y).copied().unwrap_or("<missing>");
        let got = got_rows.get(y).map_or("<missing>", String::as_str);
        if want != got && shown < 6 {
            report += &format!("row {y}\n  expected |{want}|\n  actual   |{got}|\n");
            shown += 1;
        }
    }
    let missing: Vec<&&str> = want_runs
        .iter()
        .filter(|r| !got_runs.iter().any(|g| g == **r))
        .collect();
    let extra: Vec<&String> = got_runs
        .iter()
        .filter(|g| !want_runs.contains(&g.as_str()))
        .collect();
    if !missing.is_empty() || !extra.is_empty() {
        report += "style runs expected but not drawn:\n";
        for r in missing.iter().take(20) {
            report += &format!("  - {r}\n");
        }
        report += "style runs drawn but not expected:\n";
        for r in extra.iter().take(20) {
            report += &format!("  + {r}\n");
        }
    }
    assert!(
        report.is_empty(),
        "{name} differs from the golden frame:\n{report}"
    );
}

fn check_resource_frame(name: &str, app: &App, snap: &Snapshot) {
    check(name, app, snap);
    let (w, h) = name.rsplit('-').next().unwrap().split_once('x').unwrap();
    let buf = render_at(
        app,
        snap,
        w.parse().unwrap(),
        h.parse().unwrap(),
        Snapshot::fixture_now(),
    );
    for (ext, rows) in [("txt", glyph_rows(&buf)), ("styles", style_runs(&buf))] {
        let actual = rows.join("\n") + "\n";
        let expected = std::fs::read(format!("{GOLDEN}/{name}.{ext}")).unwrap();
        assert_eq!(
            actual.as_bytes(),
            expected,
            "{name}.{ext} must match byte for byte"
        );
    }
}

#[test]
fn home_80x24() {
    check("home-80x24", &app(), &Snapshot::fixture());
}

#[test]
fn home_120x36() {
    check("home-120x36", &app(), &Snapshot::fixture());
}

#[test]
fn home_160x48() {
    check("home-160x48", &app(), &Snapshot::fixture());
}

fn home_without_motor_snapshot() -> Snapshot {
    let mut snap = Snapshot::fixture();
    snap.modules.data.retain(|m| m.id != "motor");
    snap.build_server.data.installed = Some(false);
    snap.build_server.loaded = false;
    snap.build_server.error = Some("motor isn't installed".into());
    snap.build_server.error_kind = ck_ui::model::FaultKind::Sentence;
    snap
}

#[test]
fn home_without_optional_motor() {
    check(
        "home-no-motor-120x36",
        &app(),
        &home_without_motor_snapshot(),
    );
}

fn home_not_enrolled_snapshot() -> Snapshot {
    let mut snap = Snapshot::fixture();
    let metrics = serde_json::json!({
        "enrolled": false,
        "lastPublishUnix": null,
        "lastPublished": null,
        "publishStaleness": "never_published"
    });
    let backups = ck_ui::live::map::backups(Some(&metrics), Some("Not set up for cloud backup."));
    snap.backups = ck_ui::model::Panel::new(Snapshot::fixture_now(), backups);
    let engram = snap
        .modules
        .data
        .iter_mut()
        .find(|m| m.id == "engram")
        .unwrap();
    engram.status = ck_ui::model::Status::Ok;
    engram.status_since = None;
    engram.summary = "Not set up for cloud backup.".into();
    engram.health_line = engram.summary.clone();
    snap
}

#[test]
fn home_with_backups_not_enrolled() {
    check(
        "home-backups-not-enrolled-120x36",
        &app(),
        &home_not_enrolled_snapshot(),
    );
}

fn stop_snapshot() -> Snapshot {
    let now = Snapshot::fixture_now();
    let mut state = ck_ui::live::State::empty("This computer");
    state.connection = ck_ui::live::Connection::Up {
        daemon_ver: "test".into(),
    };
    state.record_roster(
        vec![subc_control::SupervisorEntry::new(
            "worker",
            "running",
            true,
            true,
            subc_control::SupervisorHealthStatus::Ok,
        )],
        now,
    );
    ck_ui::live::assemble(&state, now)
}

#[test]
fn modules_stop_pending_80x24() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let snap = stop_snapshot();
    let mut app = App::new(Theme::test());
    app.tab = Tab::Modules;
    for key in [KeyCode::Char('s'), KeyCode::Enter] {
        assert!(app.handle_key(KeyEvent::new(key, KeyModifiers::NONE), &snap));
    }
    check("modules-stop-pending-80x24", &app, &snap);
}

#[test]
fn modules_stop_unconfirmed_120x36() {
    let mut snap = stop_snapshot();
    snap.modules.data[0].resources = Some(Default::default());
    snap.stop_completions.insert(
        "worker".into(),
        ck_ui::model::StopCompletion {
            sequence: 1,
            unconfirmed: true,
        },
    );
    let mut app = App::new(Theme::test());
    app.tab = Tab::Modules;
    check("modules-stop-unconfirmed-120x36", &app, &snap);
}

#[test]
fn modules_resource_frames() {
    for name in resource_fixture::FRAMES {
        let (snap, selected) = resource_fixture::frame(name);
        let mut app = app();
        app.tab = Tab::Modules;
        app.mod_sel = selected;
        check_resource_frame(name, &app, &snap);
    }
}

#[test]
fn modules_older_daemon_keeps_the_legacy_frames() {
    let snap = Snapshot::fixture();
    assert!(snap.modules.data.iter().all(|m| m.resources.is_none()));
    assert!(snap.resource_rows.is_empty());
    let mut app = app();
    app.tab = Tab::Modules;
    check("modules-120x36", &app, &snap);
    check("modules-160x48", &app, &snap);
}

/// What the design's Save overlay says saving does: broca needs a restart
/// to use its new environment, with 3 runs in flight and a 30 s drain. The
/// live layer gets this from the daemon's `supervisor.rescan_checked`
/// preview.
fn broca_restart_preview() -> PreviewOutcome {
    PreviewOutcome::Ready(
        serde_json::from_value(serde_json::json!({
            "added": [], "removed": [], "changed_pending_reload": ["broca"],
            "unchanged": 25, "preview": true,
            "module_actions": [{
                "module_id": "broca", "action": "restart", "changed": ["environment"],
                "drain_timeout_ms": 30000,
                "busy_gauges": [{"gauge": "runs_in_flight", "value": 3}]
            }],
            "expect": {
                "config_sha256": "0".repeat(64),
                "staged_generation": {"incarnation": "design", "counter": 1}
            }
        }))
        .unwrap(),
    )
}

/// Answers the newest preview the app asked for, the way the live layer
/// records a reply in a later snapshot.
fn answer_preview(app: &mut App, snap: &mut Snapshot, outcome: PreviewOutcome) {
    app.on_snapshot(snap, Snapshot::fixture_now());
    let ticket = app
        .requests
        .iter()
        .rev()
        .find_map(|r| match r {
            Request::RescanPreview { ticket, .. } => Some(*ticket),
            _ => None,
        })
        .expect("an edit asks for a preview");
    let seq = snap.previews.len() as u64 + 1;
    snap.previews.push((seq, PreviewReply { ticket, outcome }));
    app.on_snapshot(snap, Snapshot::fixture_now());
}

/// Settings as the design frames draw it: broca selected, `subc.jsonc` read
/// from `text` at `config_path`, and the frame's one edit, a new `CK_LOG`
/// variable, typed through the editor so it is on its undo history and asks
/// for a preview.
fn settings_session(text: String, config_path: &str) -> (App, Snapshot) {
    let mut app = app();
    app.tab = Tab::Settings;
    let mut snap = Snapshot::fixture();
    snap.host.data.home = Some("/Users/alex".into());
    snap.settings = ck_ui::live::settings::SettingsReading {
        config_path: Some(config_path.into()),
        capable: true,
        text: Some(text),
        error: None,
    };
    app.on_snapshot(&snap, Snapshot::fixture_now());
    app.settings.selected = Some("broca".into());
    let mut staged = app.settings.candidate.clone();
    subc_jsonc::set_member(
        &mut staged,
        &["modules", "broca", "env", "CK_LOG"],
        &serde_json::json!("info,broca.requests=debug"),
    )
    .unwrap();
    app.settings.focus = 2;
    app.settings.row = 6;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    app.settings.key(key(KeyCode::Char('e')), 24);
    for ch in "CK_LOG".chars() {
        app.settings.key(key(KeyCode::Char(ch)), 24);
    }
    app.settings.key(key(KeyCode::Enter), 24);
    for ch in "info,broca.requests=debug".chars() {
        app.settings.key(key(KeyCode::Char(ch)), 24);
    }
    app.settings.key(key(KeyCode::Enter), 24);
    assert_eq!(
        app.settings.document(),
        serde_json::from_str::<serde_json::Value>(&subc_jsonc::jsonc_to_json(&staged).unwrap())
            .unwrap()
    );
    app.settings.focus = 1;
    (app, snap)
}

/// The broca entry's comment, as the Settings frame lists it.
const BROCA_COMMENT: &str = "// BROCA_STATE_ROOT is the stable data folder. Its ledgers are not\n// disposable -- anyone writing a cleanup for it cannot tell the\n// difference.\n";

/// The banner names the restart from the daemon's preview of the edit.
#[test]
fn settings_120x36() {
    let snap = Snapshot::fixture();
    let mut modules = serde_json::Map::new();
    for module in &snap.modules.data {
        modules.insert(module.id.clone(), serde_json::json!({"program": "unused"}));
    }
    modules.insert(
        "broca".into(),
        serde_json::json!({
            "program": "/Users/alex/.local/share/cortexkit/bin/ck-broca",
            "env": {"BROCA_STATE_ROOT": "/Users/alex/.local/share/cortexkit/broca"},
            "reserved": "yes · only a service-launched broca may register",
            "restart": "drains up to 30 s · backoff 100 ms to 30 s",
            "health": "checked every 30 s"
        }),
    );
    let mut text = serde_json::to_string_pretty(&serde_json::json!({"modules": modules})).unwrap();
    let at = text.find("\"BROCA_STATE_ROOT\"").unwrap();
    text.insert_str(at, BROCA_COMMENT);
    let path = if cfg!(windows) {
        "C:/design/subc.jsonc"
    } else {
        "/design/subc.jsonc"
    };
    let (mut app, mut snap) = settings_session(text, path);
    answer_preview(&mut app, &mut snap, broca_restart_preview());
    check("settings-120x36", &app, &snap);
}

/// The Save overlay over the Settings frame. The frame's diff sits at lines
/// 306-310 of `~/.config/cortexkit/subc.jsonc`, with `"env"` and broca's
/// comment unindented, so the file is built to put them there; the comment
/// lines above `"modules"` only fill the lines the frame doesn't show.
///
/// Not run on Windows: the frame shows a config path under a Unix home, and
/// on Windows only a path with a drive is absolute, which ck requires before
/// it edits a file.
#[cfg(not(windows))]
#[test]
fn diff_120x36() {
    let snap = Snapshot::fixture();
    let mut head = vec!["{".to_string(), "  \"modules\": {".to_string()];
    let mut ids: Vec<&str> = snap.modules.data.iter().map(|m| m.id.as_str()).collect();
    ids.sort();
    for id in ids.into_iter().filter(|id| *id != "broca") {
        head.push(format!("    \"{id}\": {{\"program\": \"unused\"}},"));
    }
    head.extend(
        [
            "    \"broca\": {",
            "      \"program\": \"/Users/alex/.local/share/cortexkit/bin/ck-broca\",",
            "      \"reserved\": \"yes · only a service-launched broca may register\",",
            "      \"restart\": \"drains up to 30 s · backoff 100 ms to 30 s\",",
        ]
        .map(String::from),
    );
    // Broca's comment starts on line 304, so its last line is line 306.
    let filler = 303 - head.len();
    let mut lines = vec![head[0].clone()];
    lines.extend((0..filler).map(|i| format!("  // line {} of the example's padding", i + 2)));
    lines.extend(head[1..].iter().cloned());
    lines.extend(BROCA_COMMENT.lines().map(String::from));
    lines.extend(
        [
            "\"env\": {",
            "  \"BROCA_STATE_ROOT\": \"/Users/alex/.local/share/cortexkit/broca\"",
            "},",
            "      \"health\": \"checked every 30 s\"",
            "    }",
            "  }",
            "}",
        ]
        .map(String::from),
    );
    assert_eq!(lines[305], "// difference.");
    let text = lines.join("\n") + "\n";
    let (mut app, mut snap) = settings_session(text, "/Users/alex/.config/cortexkit/subc.jsonc");
    answer_preview(&mut app, &mut snap, broca_restart_preview());
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), &snap);
    assert!(app.settings.save.open);
    check("diff-120x36", &app, &snap);
}

#[test]
fn devices_120x36() {
    let mut app = app();
    app.tab = Tab::Devices;
    app.devices.sel = Some(1);
    check("devices-120x36", &app, &Snapshot::fixture());
}

#[test]
fn pair_120x36() {
    let mut app = app();
    app.tab = Tab::Devices;
    app.devices.sel = Some(1);
    app.overlay = Some(Overlay::Pairing);
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("golden/fixture.json")).unwrap();
    let group = &fixture["pairing"]["groups"][0];
    let now = Snapshot::fixture_now();
    app.pairing.window = Some(
        ck_ui::pairing::PairingState::new(
            fixture["pairing"]["payload"].as_str().unwrap(),
            group[0].as_str().unwrap().into(),
            group[1].as_u64(),
            now.add_millis(-1_000),
            now.add_millis(599_000),
        )
        .unwrap(),
    );
    check("pair-120x36", &app, &Snapshot::fixture());
}

#[test]
fn palette_120x36() {
    let mut app = app();
    app.overlay = Some(Overlay::Palette);
    check("palette-120x36", &app, &Snapshot::fixture());
}

#[test]
fn help_120x36() {
    let mut app = app();
    app.overlay = Some(Overlay::Help);
    check("help-120x36", &app, &Snapshot::fixture());
}

#[test]
fn down_120x36() {
    check("down-120x36", &app(), &Snapshot::fixture_daemon_down());
}

#[test]
fn down_not_set_up_120x36() {
    let mut snap = Snapshot::fixture_daemon_down();
    let Daemon::Down(down) = &mut snap.daemon.data else {
        panic!("expected a stopped daemon");
    };
    down.service = ServiceStatus::NotInstalled;
    check("down-not-set-up-120x36", &app(), &snap);
}

#[test]
fn down_installed_not_loaded_120x36() {
    let mut snap = Snapshot::fixture_daemon_down();
    let Daemon::Down(down) = &mut snap.daemon.data else {
        panic!("expected a stopped daemon");
    };
    down.service = ServiceStatus::NotLoaded;
    check("down-installed-not-loaded-120x36", &app(), &snap);
}

#[test]
fn logs_120x36() {
    let mut app = app();
    app.tab = Tab::Modules;
    app.log = Some(LogState {
        query: "429".to_string(),
        ..LogState::default()
    });
    check("logs-120x36", &app, &Snapshot::fixture_logs());
}

fn log_wrap_frame(name: &str) {
    let mut snap = Snapshot::fixture_logs();
    let now = Snapshot::fixture_now();
    let path = format!(
        "/var/log/service/{}/output.txt",
        "diagnostic-record-".repeat(7)
    );
    let stages: String = (1..=24)
        .map(|i| format!("stage {i:02} has more diagnostic details to inspect; "))
        .collect();
    snap.log_view.as_mut().unwrap().data.lines = [
        (LogLevel::Error, "The service could not open the captured diagnostic record after its most recent restart; see the full path and details below.".into()),
        (LogLevel::Warn, format!("Read {path} before restarting.")),
        (LogLevel::Info, format!("Diagnostic labels: 東京 大阪 京都 札幌 横浜 神戸 福岡 仙台 名古屋 広島 長崎 那覇. {stages}End of record.")),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (level, message))| LogLine {
        at: Some(now.add_millis(i as i64 * 1234)),
        level,
        message,
    })
    .collect();

    let mut app = app();
    app.tab = Tab::Modules;
    app.size = frame_size(name);
    for ch in ['l', 'w', 'g'] {
        assert!(app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &snap));
    }
    check(name, &app, &snap);
}

#[test]
fn log_wrap_narrow_80x24() {
    log_wrap_frame("log-wrap-80x24");
}

#[test]
fn log_wrap_wide_120x28() {
    log_wrap_frame("log-wrap-120x28");
}

/// The Activity frame's machine is two hours east of UTC: its pane reads
/// "18:20:36 local · UTC+2" while its clock and list read the fixture's
/// times. The fixture holds those times as UTC, so here the host gets the
/// frame's offset, and the entries and the moment drawn move two hours
/// earlier, which leaves every wall-clock reading the frame shows as it is.
fn east_of_utc(mut snap: Snapshot) -> (Snapshot, Timestamp) {
    const OFFSET_SECS: i32 = 2 * 3600;
    let shift = -i64::from(OFFSET_SECS) * 1000;
    snap.host.data.utc_offset = UtcOffset(OFFSET_SECS);
    for row in &mut snap.activity_log.data.rows {
        row.at = row.at.add_millis(shift);
    }
    (snap, Snapshot::fixture_now().add_millis(shift))
}

#[test]
fn activity_120x36() {
    let mut app = app();
    app.tab = Tab::Activity;
    let (snap, now) = east_of_utc(Snapshot::fixture());
    check_at("activity-120x36", &app, &snap, now);
}

fn wire_activity(
    seq: u64,
    at: Timestamp,
    module: &str,
    kind: &str,
    summary: &str,
    subject: Option<&str>,
    actor: serde_json::Value,
) -> subc_control::ActivityEntry {
    let mut value = serde_json::json!({
        "seq": seq,
        "at_ms": at.unix_millis(),
        "daemon_incarnation": "golden",
        "module": module,
        "kind": kind,
        "summary": summary,
        "details": {},
        "actor": actor
    });
    if let Some(id) = subject {
        value["subject"] = serde_json::json!({"type": "module", "id": id});
    }
    serde_json::from_value(value).unwrap()
}

/// Sends real wire entries through the live mapper, then places only the
/// resulting Activity panel on the otherwise stable design fixture.
fn activity_snapshot(entries: Vec<subc_control::ActivityEntry>) -> Snapshot {
    let now = Snapshot::fixture_now();
    let head = entries.first().map_or(0, |e| e.seq);
    let mut state = ck_ui::live::State::empty("This computer");
    let mut refill = state.ledger.begin_refill(true);
    state.record_refill_page(
        &mut refill,
        subc_control::ActivityQueryResponse {
            entries,
            cursor: None,
            head: subc_control::ActivityCursor {
                daemon_incarnation: "golden".into(),
                seq: head,
            },
        },
        now,
    );
    let live = ck_ui::live::assemble(&state, now);
    let mut snap = Snapshot::fixture();
    snap.activity_log = live.activity_log;
    snap
}

fn grouped_activity_snapshot() -> Snapshot {
    let now = Snapshot::fixture_now();
    let mut entries = Vec::new();
    // Twenty starts, one per second, newest first. A rescan and settings
    // change immediately precede them, as in a fresh installation.
    for i in (0..20).rev() {
        entries.push(wire_activity(
            3 + i,
            now.add_millis(-28_000 + i as i64 * 1_000),
            "subc",
            "subc.module_started",
            "module started",
            Some(&format!("module-{:02}", i + 1)),
            serde_json::json!({"principal": {"kind": "direct"}}),
        ));
    }
    entries.push(wire_activity(
        2,
        now.add_millis(-29_000),
        "subc",
        "subc.module_rescanned",
        "module rescanned",
        None,
        serde_json::json!({"principal": {"kind": "direct"}}),
    ));
    entries.push(wire_activity(
        1,
        now.add_millis(-30_000),
        "subc",
        "subc.config_changed",
        "settings changed",
        None,
        serde_json::json!({"principal": {"kind": "direct"}}),
    ));
    activity_snapshot(entries)
}

#[test]
fn activity_groups_an_install_run() {
    let mut app = app();
    app.tab = Tab::Activity;
    check(
        "activity-grouped-120x36",
        &app,
        &grouped_activity_snapshot(),
    );
}

#[test]
fn activity_group_expands_to_its_entries() {
    let mut app = app();
    app.tab = Tab::Activity;
    let snap = grouped_activity_snapshot();
    app.handle_key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ),
        &snap,
    );
    check("activity-grouped-expanded-120x36", &app, &snap);
}

fn actor_activity_snapshot() -> Snapshot {
    let now = Snapshot::fixture_now();
    let entries = vec![
        wire_activity(
            4,
            now.add_secs(-60.0),
            "broca",
            "broca.run_ended",
            "run ended",
            Some("broca"),
            serde_json::json!({"principal": {"kind": "direct"}}),
        ),
        wire_activity(
            3,
            now.add_secs(-90.0),
            "subc",
            "subc.module_restarted",
            "module restarted",
            Some("subc"),
            serde_json::json!({"principal": {"kind": "reserved", "module_id": "subc"}}),
        ),
        wire_activity(
            2,
            now.add_secs(-120.0),
            "broca",
            "broca.run_ended",
            "run ended",
            Some("broca"),
            serde_json::json!({"principal": {"kind": "reserved", "module_id": "broca"}}),
        ),
        wire_activity(
            1,
            now.add_secs(-150.0),
            "cingulate",
            "cingulate.consent_answered",
            "approved a tool permission",
            Some("cingulate"),
            serde_json::json!({"principal": {"kind": "unverified"}}),
        ),
    ];
    activity_snapshot(entries)
}

#[test]
fn activity_actor_labels() {
    let mut app = app();
    app.tab = Tab::Activity;
    check("activity-actors-120x36", &app, &actor_activity_snapshot());
}

/// The Usage frame's heading reads "refreshed 4s ago": the mock draws the
/// reading four seconds old at clock tick 0, a time `fixture.json` doesn't
/// carry, so it is set here. Claude, the first provider, is selected.
#[test]
fn usage_120x36() {
    let mut app = app();
    app.tab = Tab::Usage;
    let mut snap = Snapshot::fixture();
    snap.usage.received_at = Snapshot::fixture_now().add_millis(-4_000);
    check("usage-120x36", &app, &snap);
}

#[test]
fn point_1_and_3_two_stored_keys_usage_frame() {
    let mut app = app();
    app.tab = Tab::Usage;
    let mut snap = Snapshot::fixture();
    let now = Snapshot::fixture_now();
    let reply: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/quota-wire-v6/usage-get-two-keys.json"
    ))
    .unwrap();
    snap.usage.data.providers = ck_ui::live::map::usage(&reply, now).unwrap();
    check_at("usage-two-keys-120x36", &app, &snap, now);
}

#[test]
fn point_3_mixed_usage_counts_only_verified_accounts() {
    let mut app = app();
    app.tab = Tab::Usage;
    let mut snap = Snapshot::fixture();
    let now = Snapshot::fixture_now();
    let mut reply: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/quota-wire-v6/usage-get-two-keys.json"
    ))
    .unwrap();
    reply["result"].as_array_mut().unwrap().push(serde_json::json!({"provider":"deepseek", "account":"verified", "usage":{"primary":{"usedPercent":20,"windowMinutes":60}}}));
    snap.usage.data.providers = ck_ui::live::map::usage(&reply, now).unwrap();
    let text = glyph_rows(&render_at(&app, &snap, 120, 36, now)).join("\n");
    assert!(text.contains("DeepSeek · 1 account, 2 keys · 1h"), "{text}");
    assert!(text.contains("0.2 of 1 account used"), "{text}");
}

#[test]
fn usage_failed_account_shows_its_credential_label_until_redacted() {
    let mut app = app();
    app.tab = Tab::Usage;
    let mut snap = Snapshot::fixture();
    let now = Snapshot::fixture_now();
    let reply = serde_json::json!({"result": [{
        "provider": "codex", "account": "01234567-aaaa-bbbb-cccc-000000000001",
        "credentialRef": "chatgpt:openai:work", "errorClass": "credential_unusable",
        "error": "Sign in again."
    }]});
    snap.usage.data.providers = ck_ui::live::map::usage(&reply, now).unwrap();

    let text = glyph_rows(&render_at(&app, &snap, 120, 36, now)).join("\n");
    assert!(text.contains("│  chatgpt:openai:work"), "{text}");
    assert!(!text.contains("01234567"), "{text}");

    app.redact = true;
    let text = glyph_rows(&render_at(&app, &snap, 120, 36, now)).join("\n");
    assert!(text.contains("│  account "), "{text}");
    assert!(!text.contains("chatgpt:openai:work"), "{text}");
}

/// Settings → Updates as the Upgrade frame draws it, before an upgrade
/// runs: the fixture's plan rows, checked twelve minutes before the
/// fixture's moment.
#[test]
fn upgrade_120x36() {
    let mut app = app();
    app.tab = Tab::Settings;
    app.settings.section = 2;
    check("upgrade-120x36", &app, &Snapshot::fixture());
}

/// The module list for the older Windows console, with one module in each
/// state, so every status mark's replacement shows.
#[test]
fn modules_in_the_plain_set() {
    use ck_ui::model::Status;
    let _plain = use_on_this_thread(Glyphs::Plain);
    let mut app = app();
    app.tab = Tab::Modules;
    let mut snap = Snapshot::fixture();
    let states = [
        Status::Ok,
        Status::Degraded,
        Status::Failed,
        Status::Starting,
        Status::Stopped,
        Status::Unknown,
    ];
    for (module, status) in snap.modules.data.iter_mut().zip(states) {
        module.status = status;
    }
    check("plain-modules-80x24", &app, &snap);
    check("plain-modules-120x36", &app, &snap);
}

/// Settings → Updates for the older Windows console, before an upgrade and
/// after one that stopped.
#[test]
fn upgrade_in_the_plain_set() {
    use ck_ui::upgrade::{Run, StageRef, StageState, UpgradeOutcome};
    let _plain = use_on_this_thread(Glyphs::Plain);
    let mut app = app();
    app.tab = Tab::Settings;
    app.settings.section = 2;
    let mut snap = Snapshot::fixture();
    check("plain-upgrade-80x24", &app, &snap);
    check("plain-upgrade-120x36", &app, &snap);

    let now = Snapshot::fixture_now();
    let stage = |stage: &str| StageRef {
        target: "ck".into(),
        stage: stage.into(),
    };
    let stages = [
        stage("download-and-verify"),
        stage("rollback-copy"),
        stage("destination-replacement"),
        stage("warm-execution"),
    ];
    let mut run = Run::new(now.add_secs(-12.0), &stages);
    run.stages[0].state = StageState::Done(String::new());
    run.stages[1].state = StageState::Running;
    snap.upgrade.run = Some(run.clone());
    check("plain-upgrade-running-120x36", &app, &snap);

    use ck_ui::upgrade::DrainAction;
    let mut accepting = run.clone();
    accepting.stages[1].state = StageState::Draining {
        line: "Model Runner finishes 1 consultation before it restarts. It has been running for 9 minutes; 3 minutes are left at most.".into(),
        action: Some(DrainAction {
            module_id: "example-runner".into(),
            hint: "Press R to restart it now.".into(),
            restarting: "Restarting Model Runner now. Only what it is writing is written again.".into(),
        }),
    };
    snap.upgrade.run = Some(accepting);
    check("plain-upgrade-drain-wait-120x36", &app, &snap);

    run.stages[1].state = StageState::Failed("The disk is full.".into());
    run.outcome = Some((
        now,
        UpgradeOutcome {
            error: Some("The disk is full.".into()),
            ..UpgradeOutcome::default()
        },
    ));
    snap.upgrade.run = Some(run);
    check("plain-upgrade-stopped-120x36", &app, &snap);
}

/// Settings → Updates when the check is refused before anything is checked:
/// ck setup didn't install the programs it found. The refusal is the mock's
/// `UPGRADE_REFUSAL` (`mock/data.js`), which `fixture.json` doesn't carry.
#[test]
fn updates_refused_120x36() {
    let mut app = app();
    app.tab = Tab::Settings;
    app.settings.section = 2;
    let mut snap = Snapshot::fixture();
    let refusal = "ck upgrade manages only what ck setup installed. ck setup did not install these, so ck upgrade won't replace them:\n  ~/.local/share/cortexkit/bin/ck-subc\n  ~/.local/share/cortexkit/bin/ck-subc-mcp\nMove them aside and run ck setup again. Nothing was changed.";
    snap.upgrade.check = Some(ck_ui::upgrade::Checked {
        at: Snapshot::fixture_now().add_secs(-7.0),
        result: Ok(ck_ui::upgrade::UpgradeCheck {
            rows: Vec::new(),
            refusal: Some(refusal.into()),
            stages: Vec::new(),
        }),
    });
    check("updates-refused-120x36", &app, &snap);
}

/// The Agents frame: nothing selected, so no row is highlighted.
#[test]
fn agents_120x36() {
    let mut app = app();
    app.tab = Tab::Agents;
    check("agents-120x36", &app, &Snapshot::fixture());
}

fn fresh_computer_agents(state_error: Option<ck_ui::model::Fault>) -> Snapshot {
    use ck_ui::live::{assemble, schedule::Source, State};
    use serde_json::json;

    let now = Snapshot::fixture_now();
    let mut state = State::empty("This computer");
    state.record_module_reply(Source::Identity, Ok(json!({"agents": []})), now);
    let reply = state_error.map_or_else(|| Ok(json!({"agents": [], "unchanged": false})), Err);
    state.record_module_reply(Source::Residence, reply, now);
    state.record_module_reply(
        Source::Counts,
        Ok(json!({"workspaces": 0, "projects": 0})),
        now,
    );
    let mut snap = Snapshot::fixture();
    snap.agents = assemble(&state, now).agents;
    snap
}

#[test]
fn fresh_computer_agents_on_home() {
    check("fresh-home-160x48", &app(), &fresh_computer_agents(None));
}

#[test]
fn fresh_computer_agents_on_agents_screen() {
    let mut app = app();
    app.tab = Tab::Agents;
    check("fresh-agents-120x36", &app, &fresh_computer_agents(None));
}

#[test]
fn agent_state_source_unavailable_on_agents_screen() {
    let mut app = app();
    app.tab = Tab::Agents;
    check(
        "agents-states-unavailable-120x36",
        &app,
        &fresh_computer_agents(Some(ck_ui::model::Fault::code("unknown_method"))),
    );
}

fn computer_frame(name: &str) -> (App, Snapshot) {
    use ck_ui::computer::{self, Opened, Session, Watch};
    use serde_json::Value;
    let fixture: Value = serde_json::from_str(include_str!("golden/fixture.json")).unwrap();
    let cp = &fixture["computer_pairing"];
    let mut app = app();
    app.tab = Tab::Devices;
    app.tick = 3;
    let mut snap = Snapshot::fixture();
    app.devices.sel = Some(1);
    let now = Snapshot::fixture_now().unix_millis();
    if name.starts_with("picker") {
        app.computer.picker = true;
        app.computer.rendezvous = match name {
            "picker-account-check" => None,
            "picker-not-enrolled" => Some(computer::Rendezvous::NotEnrolled),
            "picker-waiting-for-approval" => Some(computer::Rendezvous::WaitingForApproval),
            "picker-account-unreachable" => Some(computer::Rendezvous::Unreachable),
            _ => Some(computer::Rendezvous::Connected),
        };
        let key = match name {
            "picker-empty" => "candidates_empty",
            "picker-list-waiting" => "candidates_waiting",
            "picker-refused" => "candidates_after_refusal",
            _ => "candidates",
        };
        let (waiting, list) = computer::candidates(&cp[key]).unwrap();
        app.computer.waiting = waiting;
        app.computer.candidates = list;
        app.computer.selected = Some(cp["target"].as_str().unwrap().into());
        if name == "picker-refused" {
            app.computer.refreshed = Some(
                "Studio PC on Windows can't be paired right now, so the list was read again."
                    .into(),
            );
        }
    } else if [
        "waiting",
        "connecting",
        "code",
        "code-prompt",
        "waiting-for-other",
        "paired",
        "paired-typed",
        "declined",
        "declined-peer",
        "expired",
        "expired-peer",
        "failed",
    ]
    .contains(&name)
    {
        let target = computer::candidates(&cp["candidates"])
            .unwrap()
            .1
            .into_iter()
            .find(|d| d.fingerprint == cp["target"])
            .unwrap();
        let seconds = match name {
            "waiting" => 252,
            "connecting" => 220,
            "code" => 107,
            "code-prompt" => 98,
            "waiting-for-other" => 91,
            _ => 0,
        };
        let state = match name {
            "waiting" => Watch::Waiting,
            "connecting" => Watch::Connecting,
            "code" | "code-prompt" | "waiting-for-other" => Watch::Code {
                code: "082917".into(),
                confirm_by_ms: now + seconds * 1000,
            },
            "paired" | "paired-typed" => Watch::Paired {
                name: "Studio PC".into(),
                typed: name == "paired-typed",
            },
            "declined" | "declined-peer" => Watch::Declined {
                peer: name.ends_with("-peer"),
            },
            "expired" | "expired-peer" => Watch::Expired {
                peer: name.ends_with("-peer"),
            },
            _ => Watch::Failed {
                reason: "commit_mismatch".into(),
            },
        };
        app.computer.session = Some(Session {
            target,
            opened: Opened {
                window_id: 1,
                expires_at_ms: now + seconds * 1000,
            },
            state,
            confirming: name == "code-prompt",
            answered: name == "waiting-for-other",
            retry_at: None,
        });
    } else if name == "forgotten" || name == "forget-already" {
        app.computer.notice = Some(format!(
            "✓ {}. Studio PC still lists this computer until you forget it there too.",
            if name == "forgotten" {
                "Studio PC forgotten"
            } else {
                "Already forgotten"
            }
        ));
    } else {
        let d = &fixture["paired_computer"];
        let id = d["fingerprint"].as_str().unwrap().to_string();
        app.computer.detail = Some(id.clone());
        snap.devices.data.list.push(ck_ui::model::Device {
            name: "Studio PC".into(),
            short_name: "Studio PC".into(),
            kind: "computer".into(),
            status: ck_ui::model::Status::Ok,
            path: "direct · LAN".into(),
            seen: "now".into(),
            feeds: "—".into(),
            fingerprint: Some(id.clone()),
            trust: Some("paired".into()),
        });
        let mut info = computer::Details {
            platform: Some("windows".into()),
            pairing: Some(
                if name == "details-one-sided" {
                    "granted_here"
                } else {
                    "confirmed_both"
                }
                .into(),
            ),
            since: Some(now + 3 * 60 * 1000),
            shares: Some(serde_json::from_value(d["shares"].clone()).unwrap()),
        };
        if name == "needs-review" {
            info.shares.as_mut().unwrap()[0].needs_review = true;
        }
        if name == "switch-prompt" || name == "switch-refused" {
            app.computer.share_selected = Some(("motor".into(), "builds".into()));
            let call = computer::ShareCall {
                fingerprint: id.clone(),
                module: "motor".into(),
                share: "builds".into(),
                label: "Run builds on this computer".into(),
                enabled: true,
            };
            if name == "switch-prompt" {
                app.computer.share_pending = Some((1, call));
            } else {
                app.computer.share_error = Some((
                    call,
                    ck_ui::pairing::flow::Refusal::code("fed_operator_confirmation_refused"),
                    0,
                ));
            }
        }
        app.computer.forget = name == "forget-confirm" || name == "forget-partial";
        app.computer.partial = name == "forget-partial";
        snap.devices.data.inventory.computers.insert(id, info);
    }
    (app, snap)
}

macro_rules! computer_golden {
    ($test:ident, $name:literal) => {
        #[test]
        fn $test() {
            let (app, snap) = computer_frame($name);
            check(concat!("pair-", $name, "-120x36"), &app, &snap);
        }
    };
}
computer_golden!(computer_picker, "picker");
computer_golden!(computer_picker_account_check, "picker-account-check");
computer_golden!(computer_picker_not_enrolled, "picker-not-enrolled");
computer_golden!(
    computer_picker_waiting_for_approval,
    "picker-waiting-for-approval"
);
computer_golden!(
    computer_picker_account_unreachable,
    "picker-account-unreachable"
);
computer_golden!(computer_picker_waiting, "picker-list-waiting");
computer_golden!(computer_picker_empty, "picker-empty");
computer_golden!(computer_picker_refused, "picker-refused");
computer_golden!(computer_waiting, "waiting");
computer_golden!(computer_connecting, "connecting");
computer_golden!(computer_code, "code");
computer_golden!(computer_code_prompt, "code-prompt");
computer_golden!(computer_waiting_for_other, "waiting-for-other");
computer_golden!(computer_paired, "paired");
computer_golden!(computer_paired_typed, "paired-typed");
computer_golden!(computer_declined, "declined");
computer_golden!(computer_declined_peer, "declined-peer");
computer_golden!(computer_expired, "expired");
computer_golden!(computer_expired_peer, "expired-peer");
computer_golden!(computer_failed, "failed");
computer_golden!(computer_details, "details-with-switches");
computer_golden!(computer_details_one_sided, "details-one-sided");
computer_golden!(computer_needs_review, "needs-review");
computer_golden!(computer_switch_prompt, "switch-prompt");
computer_golden!(computer_switch_refused, "switch-refused");
computer_golden!(computer_forget_confirm, "forget-confirm");
computer_golden!(computer_forget_partial, "forget-partial");
computer_golden!(computer_forgotten, "forgotten");
computer_golden!(computer_forget_already, "forget-already");

/// Older inventories do not report a system or which computers finished pairing.
/// This frame is the approved details frame with those lines and mock-only recent
/// activity removed, not an app-generated replacement for an approved golden.
#[test]
fn computer_details_unknown_omits_unreported_facts() {
    let (app, mut snap) = computer_frame("details-with-switches");
    let info = snap
        .devices
        .data
        .inventory
        .computers
        .values_mut()
        .next()
        .unwrap();
    info.platform = None;
    info.pairing = None;
    snap.serves = ck_ui::model::Serves::LIVE;
    check("pair-details-unknown-120x36", &app, &snap);
}

/// The mock's r key changes only the reason line. These frames preserve the
/// failure layout and carry one sentence for each supported failure reason.
#[test]
fn computer_failure_reasons() {
    for reason in [
        "protocol",
        "device_changed",
        "confirm_failed",
        "peer_failed",
        "interrupted",
    ] {
        let (mut app, snap) = computer_frame("failed");
        app.computer.session.as_mut().unwrap().state = ck_ui::computer::Watch::Failed {
            reason: reason.into(),
        };
        check(
            &format!("pair-failed-{}-120x36", reason.replace('_', "-")),
            &app,
            &snap,
        );
    }
    assert!(ck_ui::screens::computer::failure_reason("future_reason", "Studio PC").is_none());
}

/// The `ck setup` screen: the confirmation, parts working, the hub
/// question, the approval panel, a limited part, a failed part and the
/// summary. Each frame's view is in `fixtures/setup_views.rs`.
#[test]
fn setup_frames() {
    for name in setup_views::FRAMES {
        compare(name, &render_setup(name, Theme::test()));
    }
}

fn render_setup(name: &str, theme: Theme) -> Buffer {
    let (w, h) = frame_size(name);
    let view = setup_views::view(name);
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|f| ck_ui::screens::setup::render(f.buffer_mut(), &view, theme))
        .unwrap();
    terminal.backend().buffer().clone()
}

#[test]
fn setup_selected_rows_and_footer_keys_have_explicit_foregrounds() {
    // The question to install, and the field that takes a password.
    for (name, selected, keys) in [
        ("setup-confirm-120x36", "I", &["↑", "↓", "⏎"][..]),
        ("setup-password-120x36", "•", &["⏎"]),
    ] {
        for (theme, ink) in [
            (Theme::light(), Color::Rgb(0, 0, 0)),
            (Theme::dark(), Color::Rgb(255, 255, 255)),
        ] {
            let buf = render_setup(name, theme);
            for cell in buf.content().iter().filter(|cell| cell.bg != Color::Reset) {
                assert_ne!(cell.fg, Color::Reset, "{:?}: {cell:?}", theme.mode());
            }
            let keys = keys.iter().map(|key| (Bg::Key, *key));
            for (bg, glyph) in keys.chain([(Bg::Sel, selected)]) {
                assert!(
                    buf.content().iter().any(|cell| {
                        cell.bg == theme.bg(bg) && cell.fg == ink && cell.symbol() == glyph
                    }),
                    "{name}, {:?}: {glyph} must use palette ink on {bg:?}",
                    theme.mode()
                );
            }

            let colorless = render_setup(name, Theme::no_color(theme.mode()));
            assert!(colorless
                .content()
                .iter()
                .all(|cell| { cell.fg == Color::Reset && cell.bg == Color::Reset }));
        }
    }
}

/// Even a window that is too short for the text shows both fields and what was
/// wrong with the entry.
#[test]
fn a_short_window_keeps_the_password_fields() {
    let view = setup_views::view("setup-password-short-80x24");
    let mut terminal = Terminal::new(TestBackend::new(80, 13)).unwrap();
    terminal
        .draw(|f| ck_ui::screens::setup::render(f.buffer_mut(), &view, Theme::test()))
        .unwrap();
    let rows = glyph_rows(terminal.backend().buffer()).join("\n");
    for needed in ["Password: •••••••", "Again:", "Use at least 12 characters."] {
        assert!(rows.contains(needed), "{needed}:\n{rows}");
    }
}

fn setup_rows(name: &str, columns: u16, rows: u16) -> Vec<String> {
    let view = setup_views::view(name);
    let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
    terminal
        .draw(|f| ck_ui::screens::setup::render(f.buffer_mut(), &view, Theme::test()))
        .unwrap();
    glyph_rows(terminal.backend().buffer())
}

/// What is still open stands under its heading at every size, or isn't there at all.
#[test]
fn no_part_stands_between_the_heading_and_the_open_points() {
    let name = "setup-open-points-80x24";
    let view = setup_views::view(name);
    let header: Vec<&str> = view.header.lines().collect();
    for rows in 10..=44 {
        let shown = setup_rows(name, 80, rows);
        let shown: Vec<&str> = shown.iter().map(|line| line.trim()).collect();
        assert!(shown.contains(&header[0]) || rows < 20, "{shown:#?}");
        if let Some(heading) = shown.iter().position(|line| *line == header[0]) {
            assert_eq!(shown[heading..][..header.len()], header, "{rows} rows");
            assert_eq!(shown[heading + header.len()], "", "{rows} rows");
        }
        let fits = ck_ui::screens::setup::header_fits(
            &view.header,
            view.question.as_ref().unwrap(),
            80,
            rows,
        );
        assert_eq!(fits, shown.contains(&header[0]), "{rows} rows");
        for needed in ["Continue setup?", "❯ Continue", "Cancel"] {
            assert!(
                shown.iter().any(|line| line.contains(needed)),
                "{needed}, {rows} rows: {shown:#?}"
            );
        }
    }
}

/// A person can only answer with the choices they see.
#[test]
fn a_short_window_keeps_every_choice_of_a_question() {
    for rows in [19, 16, 12] {
        let shown = setup_rows("setup-model-question-80x24", 80, rows).join("\n");
        for needed in [
            "Search by meaning",
            "Any language (recommended)",
            "English only, smaller — about",
            "Not now",
            "select",
        ] {
            assert!(shown.contains(needed), "{rows} rows, {needed}:\n{shown}");
        }
    }
}

#[test]
fn a_summary_that_is_too_long_says_so_and_leaves_the_keys_alone() {
    let shown = setup_rows("setup-summary-120x36", 120, 12);
    let page = shown.join("\n");
    assert!(page.contains("The rest shows in the terminal"), "{page}");
    assert!(
        page.contains('╰'),
        "the panel has its lower border:\n{page}"
    );
    let keys = shown.last().unwrap().trim();
    assert!(keys.ends_with("close"), "{page}");
}
