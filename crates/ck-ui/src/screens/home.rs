//! Home: is everything fine, and what needs me?
//!
//! Three layouts. Below 120×36 the answer and the essentials; from 120
//! columns the full set of panels; from 150 columns the same panels with
//! more facts in them (CPU beside every module, account totals, this computer's
//! memory, disk and load). Activity and Fonso lists run to the footer at any
//! height. A list with more entries than rows ends in a "+N more" note, so
//! nothing is dropped without saying so.

use crate::draw::{
    bar, chrome, frame_end, heading_st, live_dot, pad_left, pad_right, spark, status_glyph, trunc,
    use_fg, width, Canvas, USAGE_MAX_W,
};
use crate::model::{ActivityEntry, Agent, Daemon, FaultKind, Panel, Provider, Status, Tab};
use crate::theme::{Bg, Fg, St};
use crate::time::{ago, ago_short, js_round, locale_number, thousands, to_fixed};

use super::modules::MISSING;
use super::{count, fmt_cpu, pct, spark_window, Meta, View, UNKNOWN};

const HINTS: [(&str, &str); 4] = [
    ("⏎", "open"),
    ("↑↓", "move"),
    (":", "commands"),
    ("?", "help"),
];

pub fn draw(c: &mut Canvas, v: &View) {
    match layout(c.w, c.h) {
        Layout::Small => draw_small(c, v),
        Layout::Regular => draw_regular(c, v),
        Layout::Large => draw_large(c, v),
    }
}

fn ok_count(v: &View) -> usize {
    v.snap
        .modules
        .data
        .iter()
        .filter(|m| m.status == Status::Ok)
        .count()
}

/// "23 ok · 2 degraded": the healthy count, then each other status present.
fn module_tally(v: &View) -> String {
    let mut out = format!("{} ok", ok_count(v));
    for status in [
        Status::Degraded,
        Status::Failed,
        Status::Starting,
        Status::Stopped,
        Status::Unknown,
    ] {
        let n = v
            .snap
            .modules
            .data
            .iter()
            .filter(|m| m.status == status)
            .count();
        if n > 0 {
            out += &format!(" · {n} {}", crate::draw::status_word(status));
        }
    }
    out
}

fn attention_line(n: usize) -> String {
    if n == 1 {
        "1 thing needs attention".to_string()
    } else {
        format!("{n} things need attention")
    }
}

/// A stopped part can say what is still needed before the computer can run.
fn held<'a>(v: &'a View) -> Option<&'a str> {
    use subc_control::machine::{
        COMPUTER_NEEDS_SIGN_IN_SENTENCE, COPIED_COMPUTER_SENTENCE, REPLACED_COMPUTER_SENTENCE,
    };
    let mut lines = v
        .snap
        .modules
        .data
        .iter()
        .map(|module| &*module.health_line);
    lines.find(|line| {
        [
            COPIED_COMPUTER_SENTENCE,
            REPLACED_COMPUTER_SENTENCE,
            COMPUTER_NEEDS_SIGN_IN_SENTENCE,
        ]
        .contains(line)
    })
}

/// The answer line at row 3. When something needs attention, returns the
/// column after the bold part so the caller can add counts; otherwise None.
fn answer(c: &mut Canvas, v: &View) -> Option<i32> {
    if let Some(line) = held(v) {
        c.put(2, 3, "▲", St::W.bold());
        let room = (c.w - 6).max(1) as usize;
        // On a narrow screen, what to do matters more than why.
        let line = match line.split_once(". ") {
            _ if line.len() > room
                && line == subc_control::machine::COMPUTER_NEEDS_SIGN_IN_SENTENCE =>
            {
                "Sign in with ck account login --pair"
            }
            Some((_, what_to_do)) if width(line) > room => what_to_do,
            _ => line,
        };
        c.put(4, 3, &trunc(line, room), St::B);
        return None;
    }
    let n = v.snap.attention().len();
    if n == 0 {
        c.put(2, 3, "●", St::O);
        c.put(4, 3, "Everything is running.", St::B);
        return None;
    }
    c.put(2, 3, "▲", St::W.bold());
    Some(c.put(4, 3, &attention_line(n), St::B))
}

fn daemon_line(v: &View) -> (String, String) {
    match &v.snap.daemon.data {
        Daemon::Running(d) => (
            format!(
                "{} · up {}",
                d.version,
                d.started_at
                    .map_or_else(|| UNKNOWN.to_string(), |t| ago(v.age(t)))
            ),
            d.clients
                .map_or_else(|| UNKNOWN.to_string(), |n| format!("{n} connected")),
        ),
        Daemon::Down(_) => ("not running".to_string(), UNKNOWN.to_string()),
    }
}

fn approvals_text(v: &View) -> (String, St) {
    match v.snap.approvals.data.waiting {
        None => (UNKNOWN.to_string(), St::D),
        Some(0) => ("none waiting".to_string(), St::D),
        Some(n) => (format!("{n} waiting"), St::W),
    }
}

/// Whether an error is a machine code rather than a sentence for people.
/// The source's own typing decides when it gave one (a `code`, `reason` or
/// `state` field against a `message` or `detail`). Only for a string it gave
/// no type does the fallback guess: one word, no spaces, is a code.
pub fn is_code(err: &str, kind: FaultKind) -> bool {
    match kind {
        FaultKind::Code => true,
        FaultKind::Sentence => false,
        FaultKind::Untyped => !err.trim().contains(' '),
    }
}

/// An error as a value cell `room` columns wide shows it: a machine code
/// becomes a muted "couldn't read {what}", or just "couldn't read" when
/// that doesn't fit (the code stays in the model); a sentence shows as it
/// is, in amber.
pub(super) fn error_cell(err: &str, kind: FaultKind, what: &str, room: usize) -> (String, St) {
    if is_code(err, kind) {
        let full = format!("couldn't read {what}");
        let text = if width(&full) <= room {
            full
        } else {
            "couldn't read".to_string()
        };
        (text, St::D)
    } else {
        (err.to_string(), St::W)
    }
}

/// One fact row of This computer: its label, then the value, or the source's
/// error in amber while it is failing without a reading to show. A row
/// whose source is only a last good reading draws dimmed.
fn fact_row<T>(
    c: &mut Canvas,
    v: &View,
    (x, y, w): (i32, i32, i32),
    k: &str,
    panel: &Panel<T>,
    value: &str,
    st: St,
) {
    c.put(x, y, k, St::D);
    let room = (w - 13).max(0) as usize;
    match (&panel.error, panel.loaded) {
        (Some(err), false) => {
            let (text, st) = error_cell(err, panel.error_kind, &k.to_lowercase(), room);
            c.put(x + 13, y, &trunc(&text, room), st);
        }
        _ => {
            c.put(x + 13, y, &trunc(value, room), st);
        }
    }
    if v.meta(panel, "").dim {
        c.dim_rect(x + 13, y, w - 13, 1);
    }
}

fn backups(c: &mut Canvas, v: &View, x: i32, y: i32, w: i32) {
    let panel = &v.snap.backups;
    let b = &panel.data;
    c.put(x, y, "Backups", St::D);
    if let (Some(err), false) = (&panel.error, panel.loaded) {
        let (text, st) = error_cell(err, panel.error_kind, "backups", (w - 13).max(0) as usize);
        c.put(x + 13, y, &trunc(&text, (w - 13).max(0) as usize), st);
        return;
    }
    let neutral = match (b.enrolled, b.last_upload_at) {
        (Some(false), _) => Some("not set up"),
        (Some(true), None) => Some("no backup uploaded yet"),
        _ => None,
    };
    if let Some(text) = neutral {
        c.put(x + 13, y, &trunc(text, (w - 13).max(0) as usize), St::NONE);
    } else {
        let (g, st) = status_glyph(b.status);
        c.put(x + 13, y, g, st);
        let last = b.last_upload_at.map_or_else(
            || format!("last upload {UNKNOWN}"),
            |t| format!("last upload {} ago", ago_short(v.age(t))),
        );
        c.put(x + 15, y, &trunc(&last, (w - 15).max(0) as usize), St::NONE);
    }
    if b.enrolled != Some(false) {
        if b.uploading {
            c.put(x + 13, y + 1, "uploading now", St::D);
        } else if let Some(detail) = &b.detail {
            c.put(
                x + 13,
                y + 1,
                &trunc(detail, (w - 13).max(0) as usize),
                St::D,
            );
        }
    }
    if v.meta(panel, "").dim {
        c.dim_rect(x + 13, y, w - 13, 2);
    }
}

/// Draws a heading with the panel's meta, and returns whether the panel's
/// values should then be dimmed as a last good reading.
fn panel_heading<T>(
    c: &mut Canvas,
    v: &View,
    (x, y, w): (i32, i32, i32),
    title: &str,
    panel: &Panel<T>,
    normal: &str,
) -> bool {
    let meta = v.meta(panel, normal);
    heading_st(c, x, y, w, title, &meta.text, meta.st);
    meta.dim
}

/// Paired devices in one row, as many as fit before `end`.
fn devices(c: &mut Canvas, v: &View, x: i32, y: i32, end: i32) {
    c.put(x, y, "Devices", St::D);
    let panel = &v.snap.devices;
    if !panel.loaded {
        let (text, st) = match panel.error.as_deref() {
            Some(err) => error_cell(
                err,
                panel.error_kind,
                "devices",
                (end - x - 13).max(0) as usize,
            ),
            None => (UNKNOWN.to_string(), St::D),
        };
        c.put(x + 13, y, &trunc(&text, (end - x - 13).max(0) as usize), st);
        return;
    }
    // Online devices first, so the row agrees with the online count; chips
    // two spaces apart; when they don't all fit, the last ones give way to a
    // dim "+N" one space after the last chip shown.
    let mut list: Vec<_> = panel.data.list.iter().collect();
    list.sort_by_key(|d| d.status != Status::Ok);
    let start = x + 13;
    let online = list.iter().filter(|d| d.status == Status::Ok).count();
    let (names, shown) = device_chips(
        &list
            .iter()
            .map(|d| d.short_name.as_str())
            .collect::<Vec<_>>(),
        online,
        end - start,
    );
    let mut dx = start;
    for (d, name) in list.iter().zip(&names).take(shown) {
        let (g, st) = status_glyph(d.status);
        c.put(dx, y, g, st);
        let name_st = if d.status == Status::Ok {
            St::NONE
        } else {
            St::D
        };
        dx = c.put(dx + 2, y, name, name_st) + 2;
    }
    if shown < list.len() {
        let at = if shown == 0 { start } else { dx - 1 };
        c.put(at, y, &format!("+{}", list.len() - shown), St::D);
    }
    if v.meta(panel, "").dim {
        c.dim_rect(x + 13, y, end - x - 13, 1);
    }
}

/// The names to draw and how many chips fit in `room` columns, for devices
/// listed online first (`online` of them). Each chip is a glyph, a space and
/// the name, two spaces from the next; chips that don't fit give way to "+N"
/// one space after the last one shown. When long names would keep an online
/// device out, every name is cut, shorter step by step (to no fewer than
/// nine columns, the ellipsis included), keeping the cut that shows the most
/// devices; in a row too narrow even then, some online devices stay out.
pub fn device_chips(names: &[&str], online: usize, room: i32) -> (Vec<String>, usize) {
    // How many chips of these names fit, leaving room for the "+N" note when
    // some are left out.
    let fit = |names: &[String]| -> usize {
        let mut ends = Vec::new();
        let mut at = 0;
        for n in names {
            let end = at + 2 + width(n) as i32;
            ends.push(end);
            at = end + 2;
        }
        if ends.last().is_none_or(|e| *e <= room) {
            return names.len();
        }
        (0..names.len())
            .rev()
            .find(|&k| {
                let after = if k == 0 { 0 } else { ends[k - 1] + 1 };
                after + width(&format!("+{}", names.len() - k)) as i32 <= room
            })
            .unwrap_or(0)
    };
    let full: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    let longest = names.iter().map(|n| width(n)).max().unwrap_or(0);
    let mut best = (full.clone(), fit(&full));
    // Nine columns at the shortest, the ellipsis included.
    for cap in (9..longest).rev() {
        if best.1 >= online {
            break;
        }
        let cut: Vec<String> = names.iter().map(|n| trunc(n, cap)).collect();
        let shown = fit(&cut);
        if shown > best.1 {
            best = (cut, shown);
        }
    }
    best
}

enum Row<'a> {
    Entry(&'a ActivityEntry),
    Day(String),
}

/// Activity newest first, with a divider where the day changes.
fn activity_rows<'a>(v: &View<'a>) -> Vec<Row<'a>> {
    let today = v.civil(v.now).days;
    let mut rows = Vec::new();
    let mut day = today;
    for a in &v.snap.activity.data {
        let d = v.civil(a.at).days;
        if d != day {
            day = d;
            let label = if today - d == 1 {
                "Yesterday".to_string()
            } else {
                let c = v.civil(a.at);
                format!("{:04}-{:02}-{:02}", c.year, c.month, c.day)
            };
            rows.push(Row::Day(label));
        }
        rows.push(Row::Entry(a));
    }
    rows
}

fn live(c: &mut Canvas, v: &View, x: i32, y: i32, w: i32) {
    let (g, st) = live_dot(v.tick);
    c.right(x + w - 5, y, "live", St::D);
    c.put(x + w - 2, y, g, st);
}

pub(crate) fn agent_glyph(a: &Agent) -> (&'static str, St) {
    if a.working() {
        ("●", St::A)
    } else if !a.state_known() {
        ("◌", St::D)
    } else {
        ("○", St::F)
    }
}

/// Which of Home's three layouts a window gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Small,
    Regular,
    Large,
}

fn layout(w: i32, h: i32) -> Layout {
    if w < 120 || h < 36 {
        Layout::Small
    } else if w < 150 {
        Layout::Regular
    } else {
        Layout::Large
    }
}

/// The window height from which the attention list grows past two rows.
pub const TALL_ATTENTION_H: i32 = 44;

/// The most problems the attention list shows in a tall window before a
/// "+N more" row stands for the rest.
const TALL_ATTENTION_PROBLEMS: usize = 4;

/// How many problems the attention list shows at a window size, and
/// whether a "+N more" row follows them. Below [`TALL_ATTENTION_H`] rows
/// (and in the small layout) the list takes at most two rows: up to two
/// problems, or one problem and the note when there are more. In a taller
/// window it takes up to four problems, with the note only past four.
/// Either way a blank row follows it, so the panels below never sit
/// directly under the list.
pub fn attention_band(w: i32, h: i32, problems: usize) -> (usize, bool) {
    let tall = h >= TALL_ATTENTION_H && layout(w, h) != Layout::Small;
    let cap = if tall { TALL_ATTENTION_PROBLEMS } else { 2 };
    if problems <= cap {
        (problems, false)
    } else if tall {
        (cap, true)
    } else {
        (cap - 1, true)
    }
}

/// How many rows the attention list has at a window size for `problems`
/// problems, counting the "+N more" row. Selection moves over these rows;
/// the "+N more" row opens the first problem it stands for.
pub fn attention_rows(w: i32, h: i32, problems: usize) -> usize {
    let (shown, note) = attention_band(w, h, problems);
    shown + usize::from(note)
}

/// How many rows the panels below the attention list move down: the rows
/// the list takes beyond its usual two.
fn band_shift(c: &Canvas, v: &View) -> i32 {
    attention_rows(c.w, c.h, v.snap.attention().len()).saturating_sub(2) as i32
}

/// What a problem row says: the module's own sentence, or, when it gave
/// none, where it is in its lifecycle ("Restarting") or its status, in
/// muted words.
fn problem_text(m: &crate::model::Module) -> (String, St) {
    if !m.summary.is_empty() {
        return (m.summary.clone(), St::NONE);
    }
    let words = match (&m.lifecycle, m.status) {
        (Some(word), _) => word.clone(),
        (None, Status::Unknown) => "Health unknown".to_string(),
        (None, status) => {
            let w = crate::draw::status_word(status);
            let mut chars = w.chars();
            chars
                .next()
                .map(|f| f.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
    };
    (words, St::D)
}

/// The attention list from row 5. When the problems outnumber the rows, the
/// last row says how many are left out instead of dropping them silently.
fn attention_list(c: &mut Canvas, v: &View, lay: Layout) {
    let att = v.snap.attention();
    let (shown, overflow) = attention_band(c.w, c.h, att.len());
    let rows = shown + usize::from(overflow);
    let sel = v.home_sel.min(rows.saturating_sub(1));
    let mark = |c: &mut Canvas, y: i32| {
        if lay != Layout::Small {
            c.right(c.w - 3, y, "⏎", St::A);
        }
        c.paint(2, y, c.w - 4, St::bg(Bg::Sel));
    };
    for (i, m) in att.iter().take(shown).enumerate() {
        let y = 5 + i as i32;
        let (g, st) = status_glyph(m.status);
        c.put(3, y, g, st);
        let (text, text_st) = problem_text(m);
        match lay {
            Layout::Small => {
                c.put(5, y, &pad_right(&m.id, 17), St::B);
                c.put(22, y, &trunc(&text, (c.w - 24).max(0) as usize), text_st);
            }
            Layout::Regular => {
                c.put(5, y, &pad_right(&m.id, 18), St::B);
                c.put(24, y, &trunc(&text, 70), text_st);
                if let Some(t) = m.status_since {
                    c.right(c.w - 10, y, &format!("since {}", v.civil(t).hm()), St::D);
                }
            }
            Layout::Large => {
                // The selected row ends in the key that opens it; the text
                // before it leaves that key's columns free.
                let r = c.w - 1 - width("⏎") as i32;
                c.put(5, y, &pad_right(&m.id, 18), St::B);
                c.put(24, y, &trunc(&text, (r - 24 - 30).max(0) as usize), text_st);
                if let Some(t) = m.status_since {
                    let text = format!("since {} · {}", v.civil(t).hm(), ago(v.age(t)));
                    c.right(r - 4, y, &text, St::D);
                }
            }
        }
        if i == sel {
            mark(c, y);
        }
    }
    if overflow {
        let y = 5 + shown as i32;
        let more = format!("+{} more · ⏎ opens Modules", att.len() - shown);
        c.put(3, y, &more, St::D);
        if sel == shown {
            mark(c, y);
        }
    }
}

/// The module grid: two columns of 13 from row 10. A 27th module or more
/// turns the last slot into "+N more".
fn module_grid(c: &mut Canvas, v: &View, (x0, top): (i32, i32), col_w: i32, with_cpu: bool) {
    const SLOTS: usize = 26;
    let mods = &v.snap.modules.data;
    let overflow = mods.len() > SLOTS;
    let shown = if overflow { SLOTS - 1 } else { mods.len() };
    let slot = |i: usize| (x0 + (i as i32 / 13) * col_w, top + (i as i32 % 13));
    for (i, m) in mods.iter().take(shown).enumerate() {
        let (x, y) = slot(i);
        let (g, st) = status_glyph(m.status);
        c.put(x, y, g, st);
        let name_st = if m.status == Status::Ok {
            St::NONE
        } else {
            St::B
        };
        c.put(x + 2, y, &trunc(&m.id, 18), name_st);
        // The CPU cell is the five columns before x + 27, after a space; a
        // missing reading is a dim dash.
        if with_cpu {
            match m.cpu_percent {
                Some(cpu) => {
                    let cpu_st = if cpu >= 10.0 { St::NONE } else { St::F };
                    c.right(x + 27, y, &trunc(&fmt_cpu(cpu), 5), cpu_st);
                }
                None => {
                    c.right(x + 27, y, MISSING, St::D);
                }
            }
        }
    }
    if overflow {
        let (x, y) = slot(shown);
        c.put(x, y, &format!("+{} more", mods.len() - shown), St::D);
    }
}

/// The line that replaces the providers that didn't fit, e.g. "+ 2 more
/// providers on 4 Usage", pointing at the tab that lists them all when the
/// app has that tab, else just "+ 2 more providers".
fn more_providers(n: usize, usage_tab: bool) -> String {
    let more = count(n, "more provider", "more providers");
    if usage_tab {
        format!("+ {more} on 4 Usage")
    } else {
        format!("+ {more}")
    }
}

/// A provider's share used, or the text that stands in its place: its
/// error (never a bar at 0%), what is left of a credit pool, or "unknown".
/// While account identifiers are hidden, any identifier in the error is
/// replaced with its account's pseudonym.
fn provider_frac(v: &View, q: &Provider) -> Result<f64, (String, St)> {
    match (q.used, &q.error, &q.balance) {
        (Some(used), None, _) => Ok(used / f64::from(q.of.max(1))),
        // The usage cell always has room for the whole sentence.
        (_, Some(err), _) => Err(error_cell(
            &super::usage::provider_text(v, q, err),
            q.error_kind,
            "usage",
            usize::MAX,
        )),
        (None, None, Some(left)) => Err((left.clone(), St::NONE)),
        (None, None, None) => Err((UNKNOWN.to_string(), St::D)),
    }
}

/// A credit balance with its soonest expiry, " · expires Oct 25", when the
/// whole of it fits in `room` columns.
pub(super) fn with_expiry(v: &View, q: &Provider, text: String, room: usize) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (Some(_), Some(t)) = (&q.balance, q.balance_expires) else {
        return text;
    };
    let d = v.civil(t);
    let month = MONTHS[(d.month as usize).clamp(1, 12) - 1];
    let full = format!("{text} · expires {month} {}", d.day);
    if width(&full) <= room {
        full
    } else {
        text
    }
}

/// The width of the provider name column: the longest name shown, plus a
/// space, between 12 and 17 columns (a name longer than 16 is cut).
fn name_col(providers: &[&Provider]) -> i32 {
    let longest = providers.iter().map(|q| width(&q.name)).max().unwrap_or(0) as i32;
    (longest + 1).clamp(12, 17)
}

/// A provider's name in its column: cut to leave a space before what
/// follows.
fn provider_name(name: &str, col: i32) -> String {
    pad_right(&trunc(name, (col - 1).max(0) as usize), col.max(0) as usize)
}

pub(super) fn resets_text(v: &View, q: &Provider) -> String {
    q.resets_at.map_or_else(
        || format!("resets {UNKNOWN}"),
        |t| format!("resets in {}", ago(-v.age(t))),
    )
}

/// Providers two rows each from row 10, at most `max` of them; past that the
/// last slot says how many more there are. `totals` adds each provider's
/// accounts used and puts the reset on the right.
fn usage_list(
    c: &mut Canvas,
    v: &View,
    (bx, top, bw, bar_w): (i32, i32, i32, i32),
    max: usize,
    totals: bool,
) {
    let providers = &v.snap.usage.data.providers;
    let overflow = providers.len() > max;
    let shown = if overflow { max - 1 } else { providers.len() };
    let col = name_col(&providers.iter().take(shown).collect::<Vec<_>>());
    // A wider name column takes its extra width from the bar.
    let bar_w = bar_w - (col - 12);
    for (i, q) in providers.iter().take(shown).enumerate() {
        let y = top + i as i32 * 2;
        c.put(bx, y, &provider_name(&q.name, col), St::NONE);
        let f = match provider_frac(v, q) {
            Ok(f) => f,
            Err((text, st)) => {
                let room = (bw - col).max(0) as usize;
                let text = with_expiry(v, q, text, room);
                c.put(bx + col, y, &trunc(&text, room), st);
                continue;
            }
        };
        bar(c, bx + col, y, bar_w, f, use_fg(f));
        let pst = if f >= 0.85 { St::fg(use_fg(f)) } else { St::D };
        c.right(bx + bw, y, &pct(f), pst);
        let reset = resets_text(v, q);
        if totals {
            let total = if q.of == 1 {
                format!("{} {}", q.of, q.unit)
            } else {
                format!(
                    "{} of {} {}",
                    to_fixed(q.used.unwrap_or_default(), 1),
                    q.of,
                    q.unit
                )
            };
            c.put(bx + col, y + 1, &total, St::D);
            c.right(bx + bw, y + 1, &reset, St::D);
        } else {
            c.put(
                bx + col,
                y + 1,
                &trunc(&reset, (bw - col).max(0) as usize),
                St::D,
            );
        }
    }
    if overflow {
        let y = top + shown as i32 * 2;
        c.put(
            bx,
            y,
            &more_providers(
                providers.len() - shown,
                v.snap.visible_tabs().contains(Tab::Usage),
            ),
            St::F,
        );
    }
}

/// Activity rows from `top` down to `last`: time, subject, what happened
/// (cut to `what_w`), optionally its kind, and who did it at the right edge
/// `x + dw`.
fn activity_list(
    c: &mut Canvas,
    v: &View,
    (x, top, dw, last): (i32, i32, i32, i32),
    what_w: i32,
    with_kind: bool,
) {
    for (y, row) in (top..=last).zip(activity_rows(v)) {
        match row {
            Row::Day(label) => {
                c.put(x, y, &label, St::F);
            }
            Row::Entry(a) => {
                // Each column is cut to its own width so none runs into the
                // next: what happened, then (when shown) the kind, then who.
                c.put(x, y, &v.civil(a.at).hm(), St::D);
                c.put(x + 7, y, &pad_right(&a.subject, 17), St::B);
                c.put(x + 25, y, &trunc(&a.what, what_w.max(0) as usize), St::NONE);
                let who = if with_kind {
                    let who = trunc(&a.who, 12);
                    let kind_w = (18 - width(&who) as i32 - 1).max(0) as usize;
                    c.put(x + dw - 18, y, &trunc(&a.kind, kind_w), St::F);
                    who
                } else {
                    trunc(&a.who, (dw - 25 - what_w - 1).max(0) as usize)
                };
                c.right(x + dw, y, &who, St::D);
            }
        }
    }
}

/// Fonsos from `top` down to `last`. With `project`, a dim project column
/// follows each name.
fn agent_list(c: &mut Canvas, v: &View, (cx, top, cw, last): (i32, i32, i32, i32), project: bool) {
    let rows = (last - top + 1).max(0) as usize;
    let list = &v.snap.agents.data.list;
    if rows > 0 && v.snap.agents.loaded && list.is_empty() {
        c.put(cx, top, "No Fonsos yet", St::D);
        return;
    }
    // Like every list here: when the agents outnumber the rows, the last row
    // says how many are left out.
    let overflow = list.len() > rows;
    let shown = if overflow {
        rows.saturating_sub(1)
    } else {
        list.len()
    };
    if overflow && rows > 0 {
        let y = top + shown as i32;
        c.put(cx, y, &format!("+{} more", list.len() - shown), St::D);
    }
    for (i, a) in list.iter().take(shown).enumerate() {
        let y = top + i as i32;
        let working = a.working();
        let (g, st) = agent_glyph(a);
        c.put(cx, y, g, st);
        let name_st = if working { St::B } else { St::NONE };
        if project {
            c.put(cx + 2, y, &pad_right(&a.name, 9), name_st);
            c.put(cx + 12, y, &pad_right(&a.project, 16), St::D);
        } else {
            c.put(cx + 2, y, &pad_right(&a.name, 12), name_st);
        }
        let state_st = if working { St::NONE } else { St::D };
        let name_w = if project { 29 } else { 15 };
        let state = trunc(&a.state, (cw - name_w).max(0) as usize);
        c.right(cx + cw, y, &state, state_st);
    }
}

fn agents_heading(c: &mut Canvas, v: &View, (x, y, w): (i32, i32, i32)) -> bool {
    let panel = &v.snap.agents;
    let state = &panel.data.sources.state;
    let normal = if panel.loaded && !panel.data.list.is_empty() && state.loaded {
        format!("{} working", panel.data.working)
    } else {
        String::new()
    };
    let mut meta = v.meta(panel, &normal);
    if panel.error.is_some() {
        meta.text = "Fonsos unavailable".into();
    } else if state.error.is_some() {
        meta = v.meta(state, "");
        meta.text = "Fonso states unavailable".into();
    }
    heading_st(c, x, y, w, "Fonsos", &meta.text, meta.st);
    meta.dim
}

// ---- 120 columns -------------------------------------------------------------

fn draw_regular(c: &mut Canvas, v: &View) {
    let snap = v.snap;
    chrome(
        c,
        Tab::Home,
        snap.visible_tabs(),
        &v.clock(),
        &snap.host.data.label,
    );
    let total = snap.modules.data.len();
    let last = c.h - 4;

    if let Some(x) = answer(c, v) {
        c.put(
            x,
            3,
            &format!(
                "   ·   {} of {} healthy   ·   {} working",
                ok_count(v),
                count(total, "module", "modules"),
                count(snap.agents.data.working as usize, "Fonso", "Fonsos")
            ),
            St::D,
        );
    }
    attention_list(c, v, Layout::Regular);
    // A taller window gives the attention list more rows; the panels below
    // move down by as many, and Activity and Agents give them up.
    let dy = band_shift(c, v);

    // Modules
    let (ax, aw, bx, bw, cx) = (2, 40, 45, 37, 85);
    let cw = c.w - 2 - cx;
    let dim = panel_heading(
        c,
        v,
        (ax, 8 + dy, aw),
        "Modules",
        &snap.modules,
        &module_tally(v),
    );
    module_grid(c, v, (ax, 10 + dy), 20, false);
    if dim {
        c.dim_rect(ax, 10 + dy, aw, 13);
    }

    // Usage
    usage_panel(c, v, (bx, 8 + dy, bw, 18), 6, false);

    // This computer
    this_computer_heading(c, v, (cx, 8 + dy), cw);
    let (daemon, clients) = daemon_line(v);
    fact_row(
        c,
        v,
        (cx, 10 + dy, cw),
        "Service",
        &snap.daemon,
        &daemon,
        St::NONE,
    );
    fact_row(
        c,
        v,
        (cx, 11 + dy, cw),
        "Clients",
        &snap.daemon,
        &clients,
        St::NONE,
    );
    let bs = &snap.build_server.data;
    let build_server = shows_build_server(v);
    if build_server {
        fact_row(
            c,
            v,
            (cx, 13 + dy, cw),
            "Build server",
            &snap.build_server,
            &busy_text(bs.busy, bs.slots),
            St::NONE,
        );
        if snap.build_server.loaded || snap.build_server.error.is_none() {
            c.put(
                cx + 13,
                14 + dy,
                &trunc(
                    &queue_text(bs.queued, bs.wait_secs),
                    (cw - 13).max(0) as usize,
                ),
                St::D,
            );
            spark(
                c,
                cx + 13,
                15 + dy,
                spark_window(&bs.load_history, v.spark_offset(), 16),
                Fg::Acc,
                Some(100.0),
                0.0,
            );
            c.put(cx + 30, 15 + dy, "1h", St::D);
            if v.meta(&snap.build_server, "").dim {
                c.dim_rect(cx + 13, 14 + dy, cw - 13, 2);
            }
        }
    }
    // Without the optional build server its rows collapse away instead of
    // leaving an installation warning or an empty labelled row.
    let below_build = if build_server { 0 } else { -4 };
    backups(c, v, cx, 17 + dy + below_build, cw);
    devices(c, v, cx, 20 + dy + below_build, cx + cw);
    // The Approvals row appears only when the snapshot has a source for the
    // number of waiting approvals (`serves.approvals`); the live app has none
    // yet, so the row stays hidden rather than showing a guess.
    if snap.serves.approvals {
        let (appr, appr_st) = approvals_text(v);
        fact_row(
            c,
            v,
            (cx, 21 + dy + below_build, cw),
            "Approvals",
            &snap.approvals,
            &appr,
            appr_st,
        );
    }

    // Activity
    let dw = 80;
    activity_heading(c, v, ax, 24 + dy, dw);
    activity_list(c, v, (ax, 26 + dy, dw, last), 46, false);

    // Agents, with each one's project once the panel has room for it.
    let dim = agents_heading(c, v, (cx, 24 + dy, cw));
    agent_list(c, v, (cx, 26 + dy, cw, last), cw >= 44);
    if dim {
        c.dim_rect(cx, 26 + dy, cw, last - 25 - dy);
    }

    frame_end(c, &HINTS, &v.updated(&snap.modules), St::D);
}

/// Gigabytes of memory: one decimal under 100, none from 100 ("82.6",
/// "128").
fn memory_gb(gb: f64) -> String {
    if gb < 100.0 {
        locale_number(js_round(gb * 10.0) / 10.0)
    } else {
        locale_number(js_round(gb))
    }
}

/// Gigabytes of disk as a whole number with separators ("3,922").
fn disk_gb(gb: f64) -> String {
    locale_number(js_round(gb))
}

/// "80 of 80 busy", with "unknown" for whichever count is missing.
/// A missing count makes the whole figure one "unknown", so an unknown
/// never spreads across a row.
fn busy_text(busy: Option<u32>, slots: Option<u32>) -> String {
    match (busy, slots) {
        (Some(b), Some(s)) => format!("{b} of {s} busy"),
        _ => UNKNOWN.to_string(),
    }
}

/// "21 queued · wait 3m", with whichever part is unknown left out, or one
/// "unknown" when both are.
fn queue_text(queued: Option<u32>, wait_secs: Option<f64>) -> String {
    match (queued, wait_secs) {
        (Some(q), Some(w)) => format!("{q} queued · wait {}", ago(w)),
        (Some(q), None) => format!("{q} queued"),
        (None, Some(w)) => format!("wait {}", ago(w)),
        (None, None) => UNKNOWN.to_string(),
    }
}

/// Motor is an optional developer tool. Until the roster answers, its panel
/// keeps its usual waiting/error presentation; only confirmed absence hides it.
fn shows_build_server(v: &View) -> bool {
    v.snap.build_server.data.installed != Some(false)
}

/// This computer's heading. Its rows come from several sources; while any of
/// them is aging or failing, the heading's meta names one of those (a
/// last good reading first) instead of the machine id, so the panel never
/// looks current when part of it isn't.
fn this_computer_heading(c: &mut Canvas, v: &View, (cx, y): (i32, i32), cw: i32) {
    let snap = v.snap;
    let id = snap
        .host
        .data
        .machine_id
        .as_deref()
        .map_or_else(|| UNKNOWN.to_string(), short_id);
    let sources: [(&str, Meta); 5] = [
        ("daemon", v.meta(&snap.daemon, "")),
        ("build server", v.meta(&snap.build_server, "")),
        ("backups", v.meta(&snap.backups, "")),
        ("devices", v.meta(&snap.devices, "")),
        ("host", v.meta(&snap.host, "")),
    ];
    let worst = sources
        .iter()
        .filter(|(name, _)| *name != "build server" || shows_build_server(v))
        .filter(|(_, m)| m.st == St::W)
        .max_by_key(|(_, m)| m.dim);
    match worst {
        Some((name, m)) => heading_st(
            c,
            cx,
            y,
            cw,
            "This computer",
            &format!("{name} {}", m.text),
            St::W,
        ),
        None => heading_st(c, cx, y, cw, "This computer", &id, St::D),
    }
}

fn activity_heading(c: &mut Canvas, v: &View, x: i32, y: i32, w: i32) {
    let meta = v.meta(&v.snap.activity, "");
    if meta.text.is_empty() {
        heading_st(c, x, y, w, "Activity", "", St::D);
        live(c, v, x, y, w);
    } else {
        heading_st(c, x, y, w, "Activity", &meta.text, meta.st);
    }
}

/// The Usage panel: its heading (with the source's age or error), then the
/// providers, or "unknown" while nothing has been read yet.
fn usage_panel(
    c: &mut Canvas,
    v: &View,
    (bx, top, bw, bar_w): (i32, i32, i32, i32),
    max: usize,
    totals: bool,
) {
    let usage = &v.snap.usage;
    let dim = panel_heading(c, v, (bx, top, bw), "Usage", usage, "this week");
    if !usage.loaded {
        c.put(bx, top + 2, UNKNOWN, St::D);
        return;
    }
    usage_list(c, v, (bx, top + 2, bw, bar_w), max, totals);
    if dim {
        c.dim_rect(bx, top + 2, bw, 12);
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

// ---- 150 columns and up ------------------------------------------------------

fn draw_large(c: &mut Canvas, v: &View) {
    let snap = v.snap;
    chrome(
        c,
        Tab::Home,
        snap.visible_tabs(),
        &v.clock(),
        &snap.host.data.label,
    );
    let total = snap.modules.data.len();
    let r = c.w - 2; // right edge of content

    if let Some(x) = answer(c, v) {
        c.put(
            x,
            3,
            &format!(
                "   ·   {} of {} healthy   ·   {} working   ·   {}",
                ok_count(v),
                count(total, "module", "modules"),
                count(snap.agents.data.working as usize, "Fonso", "Fonsos"),
                count(
                    snap.devices.data.online as usize,
                    "device online",
                    "devices online"
                ),
            ),
            St::D,
        );
    }
    attention_list(c, v, Layout::Large);
    // A taller window gives the attention list more rows; the panels below
    // move down by as many, and Activity and Agents give them up.
    let dy = band_shift(c, v);

    // Three panels: modules with CPU, usage with totals, this computer with host
    // facts. This computer is at least 46 wide and takes whatever Usage leaves.
    let (ax, aw) = (2, 56);
    let bx = ax + aw + 3;
    let bw = (r - 46 - 3 - bx).min(USAGE_MAX_W);
    let cx = bx + bw + 3;
    let cw = r - cx;
    let dim = panel_heading(
        c,
        v,
        (ax, 8 + dy, aw),
        "Modules",
        &snap.modules,
        &format!("{} · CPU now", module_tally(v)),
    );
    module_grid(c, v, (ax, 10 + dy), 29, true);
    if dim {
        c.dim_rect(ax, 10 + dy, aw, 13);
    }

    usage_panel(c, v, (bx, 8 + dy, bw, bw - 18), 5, true);
    let usage = &snap.usage.data;
    c.put(bx, 21 + dy, "Models", St::D);
    let priced = usage
        .models_priced
        .map_or_else(|| UNKNOWN.to_string(), thousands);
    let checked = usage
        .models_checked_at
        .map_or_else(|| UNKNOWN.to_string(), |t| format!("{} ago", ago(v.age(t))));
    let models = format!("{priced} priced · checked {checked}");
    c.put(
        bx + 12,
        21 + dy,
        &trunc(&models, (bw - 12).max(0) as usize),
        St::NONE,
    );

    let host_panel = &snap.host;
    let host = &host_panel.data;
    this_computer_heading(c, v, (cx, 8 + dy), cw);
    let (daemon, clients) = daemon_line(v);
    fact_row(
        c,
        v,
        (cx, 10 + dy, cw),
        "Service",
        &snap.daemon,
        &daemon,
        St::NONE,
    );
    fact_row(
        c,
        v,
        (cx, 11 + dy, cw),
        "Clients",
        &snap.daemon,
        &clients,
        St::NONE,
    );
    let bs = &snap.build_server.data;
    let build_server = shows_build_server(v);
    if build_server {
        fact_row(
            c,
            v,
            (cx, 13 + dy, cw),
            "Build server",
            &snap.build_server,
            &match (bs.busy, bs.slots, bs.queued) {
                (Some(_), Some(_), Some(q)) => {
                    format!("{} · {q} queued", busy_text(bs.busy, bs.slots))
                }
                _ => busy_text(bs.busy, bs.slots),
            },
            St::NONE,
        );
        if snap.build_server.loaded || snap.build_server.error.is_none() {
            // The sparkline takes the panel's width, less its span label and the
            // queue wait after it, and never more samples than the history holds.
            let wait = bs
                .wait_secs
                .map_or_else(|| format!("wait {UNKNOWN}"), |w| format!("wait {}", ago(w)));
            let n =
                ((cw - 13 - 6 - width(&wait) as i32).max(0) as usize).min(bs.load_history.len());
            spark(
                c,
                cx + 13,
                14 + dy,
                spark_window(&bs.load_history, v.spark_offset(), n),
                Fg::Acc,
                Some(100.0),
                0.0,
            );
            let end = cx + 13 + n as i32;
            c.put(end + 1, 14 + dy, "3h", St::D);
            c.put(end + 6, 14 + dy, &wait, St::D);
            if v.meta(&snap.build_server, "").dim {
                c.dim_rect(cx + 13, 14 + dy, cw - 13, 1);
            }
        }
    }
    let below_build = if build_server { 0 } else { -3 };
    backups(c, v, cx, 16 + dy + below_build, cw);
    devices(c, v, cx, 18 + dy + below_build, cx + cw);
    // The Approvals row appears only when the snapshot has a source for the
    // number of waiting approvals (`serves.approvals`); the live app has none
    // yet, so the row stays hidden rather than showing a guess.
    if snap.serves.approvals {
        let (appr, appr_st) = approvals_text(v);
        fact_row(
            c,
            v,
            (cx, 19 + dy + below_build, cw),
            "Approvals",
            &snap.approvals,
            &appr,
            appr_st,
        );
    }
    let right = cx + cw;
    let gauge = |c: &mut Canvas,
                 y: i32,
                 k: &str,
                 used: Option<f64>,
                 total: Option<f64>,
                 fmt: fn(f64) -> String| {
        c.put(cx, y, k, St::D);
        let (Some(used), Some(total)) = (used, total) else {
            c.put(cx + 13, y, UNKNOWN, St::D);
            return;
        };
        let f = if total > 0.0 { used / total } else { 0.0 };
        let text = format!("{} of {} GB", fmt(used), fmt(total));
        // The gauge is 16 wide, narrowing (to no less than 6) so the figures
        // after it fit the panel.
        let bar_w = (right - cx - 13 - 2 - width(&text) as i32).clamp(6, 16);
        bar(c, cx + 13, y, bar_w, f, use_fg(f));
        let tx = cx + 13 + bar_w + 2;
        c.put(tx, y, &trunc(&text, (right - tx).max(0) as usize), St::NONE);
    };
    gauge(
        c,
        20 + dy,
        "Memory",
        host.memory_used_gb,
        host.memory_total_gb,
        memory_gb,
    );
    gauge(
        c,
        21 + dy,
        "Disk",
        host.disk_used_gb,
        host.disk_total_gb,
        disk_gb,
    );
    c.put(cx, 22 + dy, "Load", St::D);
    match host.load {
        Some(load) => {
            let loads = load
                .iter()
                .map(|l| to_fixed(*l, 1))
                .collect::<Vec<_>>()
                .join(" · ");
            let end = c.put(
                cx + 13,
                22 + dy,
                &trunc(&loads, (right - cx - 13).max(0) as usize),
                St::NONE,
            );
            // The label only when it fits whole.
            const SPAN: &str = "1, 5 and 15 min";
            if end + 3 + width(SPAN) as i32 <= right {
                c.put(end + 3, 22 + dy, SPAN, St::F);
            }
        }
        None => {
            c.put(cx + 13, 22 + dy, UNKNOWN, St::D);
        }
    }
    if v.meta(host_panel, "").dim {
        c.dim_rect(cx + 13, 20 + dy, cw - 13, 3);
    }

    // Activity fills the height; older entries follow a day divider.
    let (top, last) = (25 + dy, c.h - 4);
    let dw = cx - 3 - ax;
    activity_heading(c, v, ax, top, dw);
    activity_list(c, v, (ax, top + 2, dw, last), dw - 25 - 20, true);

    let agents = &snap.agents.data;
    let dim = agents_heading(c, v, (cx, top, cw));
    // The agents leave a blank row and then the summary line above the
    // footer.
    let room = (last - top - 3).max(0) as usize;
    let shown = agents.list.len().min(room);
    agent_list(c, v, (cx, top + 2, cw, top + 1 + room as i32), true);
    if !agents.list.is_empty() {
        let summary = [
            (agents.machines, "machine", "machines"),
            (agents.workspaces, "workspace", "workspaces"),
            (agents.projects, "project", "projects"),
        ]
        .into_iter()
        .filter_map(|(n, one, many)| n.map(|n| count(n as usize, one, many)))
        .collect::<Vec<_>>()
        .join(" · ");
        c.put(cx, top + 3 + shown as i32, &summary, St::F);
    }
    if dim {
        c.dim_rect(cx, top + 2, cw, last - top - 1);
    }

    frame_end(c, &HINTS, &v.updated(&snap.modules), St::D);
}

// ---- below 120×36 ------------------------------------------------------------

fn draw_small(c: &mut Canvas, v: &View) {
    let snap = v.snap;
    chrome(
        c,
        Tab::Home,
        snap.visible_tabs(),
        &v.clock(),
        &snap.host.data.label,
    );
    let total = snap.modules.data.len();
    let last = c.h - 4;

    if let Some(x) = answer(c, v) {
        c.put(
            x,
            3,
            &format!(" · {} of {total} healthy", ok_count(v)),
            St::D,
        );
    }
    attention_list(c, v, Layout::Small);

    // Modules as a row of status glyphs. When they don't all fit, the row
    // ends in "+N more".
    let modules_dim = panel_heading(
        c,
        v,
        (2, 8, c.w - 4),
        "Modules",
        &snap.modules,
        &module_tally(v),
    );
    let mods = &snap.modules.data;
    let room = (c.w - 4).max(0) as usize / 2;
    let shown = if mods.len() <= room {
        mods.len()
    } else {
        let note = width(&format!("+{} more", mods.len())) as i32;
        ((c.w - 4 - note).max(0) / 2) as usize
    };
    let mut x = 2;
    for m in mods.iter().take(shown) {
        let (g, st) = status_glyph(m.status);
        c.put(x, 10, g, st);
        x += 2;
    }
    if shown < mods.len() {
        c.put(x, 10, &format!("+{} more", mods.len() - shown), St::D);
    } else {
        let hint = "⏎ to list them";
        if x + 2 + width(hint) as i32 <= c.w - 2 {
            c.put(x + 2, 10, hint, St::F);
        }
    }

    // Usage gets rows 14 to h - 7. That leaves a blank row and at least two
    // rows for recent activity between it and the footer.
    if modules_dim {
        c.dim_rect(2, 10, c.w - 4, 1);
    }

    let usage_dim = panel_heading(c, v, (2, 12, c.w - 4), "Usage", &snap.usage, "this week");
    let providers: &[Provider] = if snap.usage.loaded {
        &snap.usage.data.providers
    } else {
        c.put(2, 14, UNKNOWN, St::D);
        &[]
    };
    let fit = (c.h - 20).max(0) as usize;
    let overflow = providers.len() > fit;
    let shown = if overflow {
        fit.saturating_sub(1)
    } else {
        providers.len()
    };
    let col = name_col(&providers.iter().take(shown).collect::<Vec<_>>());
    for (i, q) in providers.iter().take(shown).enumerate() {
        let y = 14 + i as i32;
        c.put(2, y, &provider_name(&q.name, col), St::NONE);
        let f = match provider_frac(v, q) {
            Ok(f) => f,
            Err((text, st)) => {
                let room = (c.w - 4 - col).max(0) as usize;
                let text = with_expiry(v, q, text, room);
                c.put(2 + col, y, &trunc(&text, room), st);
                continue;
            }
        };
        // A wider name column takes its extra width from the bar.
        bar(c, 2 + col, y, 30 - (col - 12), f, use_fg(f));
        let pst = if f >= 0.85 { St::fg(use_fg(f)) } else { St::D };
        c.put(46, y, &pad_left(&pct(f), 4), pst);
        c.put(52, y, &resets_text(v, q), St::D);
    }
    let mut usage_end = 13 + shown.max(usize::from(!snap.usage.loaded)) as i32;
    if usage_dim {
        c.dim_rect(2, 14, c.w - 4, usage_end - 13);
    }
    if overflow {
        usage_end += 1;
        c.put(
            2,
            usage_end,
            &more_providers(
                providers.len() - shown,
                v.snap.visible_tabs().contains(Tab::Usage),
            ),
            St::F,
        );
    }

    // Below a blank row: an Activity section when it gets at least one row
    // under its heading, else just the latest entry.
    let top = usage_end + 2;
    if last - top + 1 >= 3 {
        let dw = c.w - 4;
        activity_heading(c, v, 2, top, dw);
        activity_list(c, v, (2, top + 2, dw, last), dw - 34, false);
    } else {
        c.put(2, top, "Latest", St::D);
        if let Some(a) = snap.activity.data.first() {
            let text = format!("{}  {} {}", v.civil(a.at).hm(), a.subject, a.what);
            c.put(10, top, &trunc(&text, (c.w - 12).max(0) as usize), St::NONE);
        }
    }

    frame_end(
        c,
        &[("⏎", "open"), (":", "commands"), ("?", "help")],
        "live",
        St::D,
    );
}
