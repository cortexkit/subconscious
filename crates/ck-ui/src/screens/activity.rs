//! Activity: what happened on this computer, newest first.
//!
//! The daemon's activity ledger merged with process exits, one row each, a
//! restart and the start that followed it as one row. Dim label rows mark
//! each day ("Today", "Yesterday", then the date) and every place where the
//! daemon no longer keeps the entries between two loaded ranges; labels
//! count toward no total. Kind chips and a `/` text filter narrow the list
//! to the loaded rows they match. When the rows reach the list's last row,
//! that row says how many loaded rows are below the view, or that older
//! entries are a scroll away, or that the list reached the start of the
//! history the daemon keeps.
//!
//! From 120 columns a pane follows the selection: what happened, when in
//! local time, who asked for it, the subject, the ledger's kind and seq,
//! the build a restart ran, and the entry's details as aligned key and
//! value rows with keys in sorted order (see [`detail_rows`] and
//! [`details_view`]). From 150 columns the list adds each entry's kind and
//! seq, and "what happened" takes the rest of the list's width.

use std::borrow::Borrow;
use std::collections::BTreeSet;

use crate::draw::{chrome, frame_end, live_dot, pad_right, trunc, Canvas, Clip};
pub use crate::draw::{
    detail_rows, details_view, DetailLine, DetailRow, DetailsView, DETAIL_KEY_MAX,
};
use crate::model::{ActivityKey, ActivityLog, ActivityRow, ActivityRowKind, Tab};
use crate::theme::{Bg, St};
use crate::time::{thousands, Civil, UtcOffset};

use subc_protocol::Principal;

use super::View;

/// The kind chips, in the order the heading draws them and `tab` visits
/// them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Chip {
    #[default]
    All,
    Modules,
    Agents,
    Approvals,
    Settings,
}

impl Chip {
    pub const ALL: [Chip; 5] = [
        Chip::All,
        Chip::Modules,
        Chip::Agents,
        Chip::Approvals,
        Chip::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Chip::All => "All",
            Chip::Modules => "Modules",
            Chip::Agents => "Fonsos",
            Chip::Approvals => "Approvals",
            Chip::Settings => "Settings",
        }
    }

    /// The next chip to the right, wrapping to All after Settings.
    pub fn next(self) -> Chip {
        let i = Chip::ALL.iter().position(|c| *c == self).unwrap_or(0);
        Chip::ALL[(i + 1) % Chip::ALL.len()]
    }

    /// The next chip to the left, wrapping to Settings before All.
    pub fn prev(self) -> Chip {
        let i = Chip::ALL.iter().position(|c| *c == self).unwrap_or(0);
        Chip::ALL[(i + Chip::ALL.len() - 1) % Chip::ALL.len()]
    }

    /// Whether the chip lists `row`. Modules lists the daemon's module
    /// lifecycle kinds (`subc.module_started`, `_restarted`, `_stopped`,
    /// `_disabled`, `_swapped`, `_rescanned`) and every process exit;
    /// Fonsos lists entries whose actor carries an agent id; Approvals
    /// lists cingulate's kinds, which the daemon only accepts from
    /// cingulate as `cingulate.<name>`; Settings lists `subc.config_`
    /// kinds. A kind no chip names shows only under All.
    pub fn admits(self, row: &ActivityRow) -> bool {
        let kind = row.kind.as_deref().unwrap_or("");
        match self {
            Chip::All => true,
            Chip::Modules => row.row == ActivityRowKind::Exit || kind.starts_with("subc.module_"),
            Chip::Agents => row.by_agent,
            Chip::Approvals => kind.starts_with("cingulate."),
            Chip::Settings => kind.starts_with("subc.config_"),
        }
    }
}

/// What the person has set on the Activity screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivityState {
    /// The selected row; `None` for the first row, so the selection stays
    /// at the top as new entries arrive.
    pub sel: Option<ActivityKey>,
    pub chip: Chip,
    /// The `/` filter's text; empty for none.
    pub filter: String,
    /// Display-only daemon runs the person has expanded, by their group key.
    pub expanded: BTreeSet<ActivityKey>,
}

/// One visible Activity line. A group header borrows its newest ledger row and
/// keeps references to every entry it summarizes; expanding adds those entries
/// as nested lines without changing the loaded log.
#[derive(Clone, Debug)]
pub struct DisplayRow<'a> {
    row: &'a ActivityRow,
    group: Option<Vec<&'a ActivityRow>>,
    key: Option<ActivityKey>,
    title: Option<String>,
    expanded: bool,
    nested: bool,
}

impl<'a> DisplayRow<'a> {
    fn one(row: &'a ActivityRow) -> Self {
        Self {
            row,
            group: None,
            key: None,
            title: None,
            expanded: false,
            nested: false,
        }
    }

    fn nested(row: &'a ActivityRow) -> Self {
        Self {
            nested: true,
            ..Self::one(row)
        }
    }

    fn group(rows: Vec<&'a ActivityRow>, expanded: bool) -> Self {
        let row = rows[0];
        let title = group_title(&rows);
        let key = match &row.key {
            ActivityKey::Entry { incarnation, seq } => Some(ActivityKey::Group {
                incarnation: incarnation.clone(),
                seq: *seq,
            }),
            _ => None,
        };
        Self {
            row,
            group: Some(rows),
            key,
            title: Some(title),
            expanded,
            nested: false,
        }
    }

    pub fn key(&self) -> &ActivityKey {
        self.key.as_ref().unwrap_or(&self.row.key)
    }

    pub fn is_group(&self) -> bool {
        self.group.is_some()
    }

    pub fn subject(&self) -> &str {
        if self.is_group() {
            "Service"
        } else {
            &self.row.subject
        }
    }

    fn counts(&self) -> bool {
        self.row.counts()
    }

    fn is(&self, key: &ActivityKey) -> bool {
        self.key() == key || (self.group.is_none() && self.row.is(key))
    }

    fn what(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.row.what)
    }
}

const GROUP_WINDOW_MS: u64 = 10_000;

/// Only daemon-written setup/lifecycle entries form runs. The actor is part of
/// the predicate: identical display names (or two direct connections) must not
/// merge distinct Fonsos.
fn groupable(row: &ActivityRow) -> bool {
    row.row == ActivityRowKind::Entry
        && row.recorded_by.as_deref() == Some("subc")
        && row.actor.is_some()
        && matches!(
            row.kind.as_deref(),
            Some(
                "subc.config_changed"
                    | "subc.module_rescanned"
                    | "subc.module_started"
                    | "subc.module_stopped"
            )
        )
}

fn same_actor(a: &ActivityRow, b: &ActivityRow) -> bool {
    match (&a.actor, &b.actor) {
        (Some(a), Some(b)) => a.principal == b.principal && a.agent_id == b.agent_id,
        _ => false,
    }
}

fn near(a: &ActivityRow, b: &ActivityRow) -> bool {
    a.at.unix_millis().abs_diff(b.at.unix_millis()) <= GROUP_WINDOW_MS
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// A run's title names its lifecycle result first, then its settings/rescan
/// cause. A settings-only or rescan-only run still says how many entries it
/// contains. There is no calling-program field in the activity wire, so the
/// title never invents one.
fn group_title(rows: &[&ActivityRow]) -> String {
    let count = |kind| {
        rows.iter()
            .filter(|r| r.kind.as_deref() == Some(kind))
            .count()
    };
    let settings = count("subc.config_changed");
    let rescans = count("subc.module_rescanned");
    let started = count("subc.module_started");
    let stopped = count("subc.module_stopped");
    let mut actions = Vec::new();
    if started > 0 {
        actions.push(format!("{} started", plural(started, "module", "modules")));
    }
    if stopped > 0 {
        actions.push(format!("{} stopped", plural(stopped, "module", "modules")));
    }
    let mut title = actions.join(" · ");
    if !title.is_empty() {
        if settings > 0 {
            title += " after settings changes";
        } else if rescans > 0 {
            title += if rescans == 1 {
                " after a module rescan"
            } else {
                " after module rescans"
            };
        }
        return title;
    }
    if settings > 0 {
        title = if settings == 1 {
            "settings changed".into()
        } else {
            plural(settings, "settings change", "settings changes")
        };
    }
    if rescans > 0 {
        if !title.is_empty() {
            title += " · ";
        }
        title += &plural(rescans, "module rescan", "module rescans");
    }
    title
}

/// Whether `row` holds `query` in its subject, what happened, who did it or
/// its kind, ignoring case.
fn matches_text(row: &ActivityRow, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let query = query.to_lowercase();
    [
        Some(row.subject.as_str()),
        Some(row.what.as_str()),
        row.who.as_deref(),
        row.kind.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|text| text.to_lowercase().contains(&query))
}

/// The rows the list shows. All with no filter groups consecutive eligible
/// daemon entries before drawing. Narrowing deliberately shows individual
/// matching rows, so a hidden entry can never make two displayed rows look
/// consecutive in the underlying ledger.
pub fn shown<'a>(log: &'a ActivityLog, state: &ActivityState) -> Vec<DisplayRow<'a>> {
    let narrowed = state.chip != Chip::All || !state.filter.is_empty();
    if narrowed {
        return log
            .rows
            .iter()
            .filter(|r| r.counts() && state.chip.admits(r) && matches_text(r, &state.filter))
            .map(DisplayRow::one)
            .collect();
    }

    let mut out = Vec::new();
    let mut i = 0;
    while i < log.rows.len() {
        let row = &log.rows[i];
        if !groupable(row) {
            out.push(DisplayRow::one(row));
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < log.rows.len()
            && groupable(&log.rows[end])
            && same_actor(row, &log.rows[end])
            && near(&log.rows[end - 1], &log.rows[end])
        {
            end += 1;
        }
        if end - i == 1 {
            out.push(DisplayRow::one(row));
        } else {
            let run: Vec<&ActivityRow> = log.rows[i..end].iter().collect();
            let key = match &row.key {
                ActivityKey::Entry { incarnation, seq } => ActivityKey::Group {
                    incarnation: incarnation.clone(),
                    seq: *seq,
                },
                _ => unreachable!("groupable rows are ledger entries"),
            };
            let expanded = state.expanded.contains(&key);
            out.push(DisplayRow::group(run.clone(), expanded));
            if expanded {
                out.extend(run.into_iter().map(DisplayRow::nested));
            }
        }
        i = end;
    }
    out
}

/// The rows the selection moves over: the entries, groups and exits shown.
pub fn selectable<'a>(log: &'a ActivityLog, state: &ActivityState) -> Vec<DisplayRow<'a>> {
    shown(log, state)
        .into_iter()
        .filter(|r| r.counts())
        .collect()
}

/// Where the selection is among `rows`: the selected row, or the first
/// when nothing is selected or the selected row is no longer shown.
pub fn selected_pos<'a, R: Borrow<DisplayRow<'a>>>(rows: &[R], sel: Option<&ActivityKey>) -> usize {
    sel.and_then(|k| rows.iter().position(|r| r.borrow().is(k)))
        .unwrap_or(0)
}

/// How many loaded rows (entries and exits, whatever the chips and filter)
/// fall on today's local date.
pub fn today_count(v: &View, log: &ActivityLog) -> usize {
    let today = v.civil(v.now).days;
    log.rows
        .iter()
        .filter(|r| r.counts() && v.civil(r.at).days == today)
        .count()
}

/// The list's geometry at a window size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Right edge of the list: who did it ends just before this column.
    pub lw: i32,
    /// Whether the detail pane is drawn.
    pub pane: bool,
    /// Whether the list has the kind and seq columns.
    pub wide: bool,
    /// Width of the "what happened" column, from column 27.
    pub what_w: i32,
    pub who_w: i32,
    pub kind_x: i32,
    /// The seq column ends just before this column.
    pub seq_end: i32,
    /// The last screen row the list draws on: the row above the blank row
    /// over the footer rule.
    pub last: i32,
}

const WHAT_X: i32 = 27;
const KIND_W: i32 = 22;
const SEQ_W: i32 = 7;

pub fn layout(w: i32, h: i32) -> Layout {
    let pane = w >= 120;
    let wide = w >= 150;
    // At 120 columns the pane takes the 46 columns from the divider on;
    // from 150 it takes 30% of the window, between 46 and 70 columns.
    let pane_part = if wide {
        (f64::from(w) * 0.3).round().clamp(46.0, 70.0) as i32
    } else {
        46
    };
    let lw = if pane { w - pane_part } else { w - 2 };
    let base = Layout {
        lw,
        pane,
        wide,
        what_w: 0,
        who_w: 17,
        kind_x: 0,
        seq_end: 0,
        last: h - 4,
    };
    if !wide {
        return Layout {
            what_w: (lw - WHAT_X - 1 - base.who_w).max(0),
            ..base
        };
    }
    // Columns from 27: what happened, a gap, the kind, a gap, the seq, a
    // gap, then who did it at the list's right edge. "What happened" takes
    // every column the others leave, so the kind and seq sit just left of
    // who did it.
    let who_w = 17;
    let fixed = WHAT_X + 2 + KIND_W + 1 + SEQ_W + 1 + who_w;
    let what_w = (lw - fixed).max(0);
    let kind_x = WHAT_X + what_w + 2;
    Layout {
        what_w,
        who_w,
        kind_x,
        seq_end: kind_x + KIND_W + 1 + SEQ_W,
        ..base
    }
}

/// One line of the list: a day label or a row.
enum Line<'a, 'log> {
    Day(String),
    Row(&'a DisplayRow<'log>),
}

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The label for the local day `c` falls on: "Today", "Yesterday", or
/// "<Weekday> <d> <Mon>".
fn day_label(v: &View, c: Civil) -> String {
    match v.civil(v.now).days - c.days {
        0 => "Today".to_string(),
        1 => "Yesterday".to_string(),
        _ => {
            // 1970-01-01, day 0, was a Thursday.
            let weekday = WEEKDAYS[(c.days + 4).rem_euclid(7) as usize];
            let month = MONTHS[(c.month as usize).clamp(1, 12) - 1];
            format!("{weekday} {} {month}", c.day)
        }
    }
}

/// The list's lines: a day label above the first row and wherever the
/// local date changes, then the rows. A label marking entries no longer
/// kept starts no day.
fn lines<'a, 'log>(v: &View, rows: &'a [DisplayRow<'log>]) -> Vec<Line<'a, 'log>> {
    let mut out = Vec::with_capacity(rows.len() + 4);
    let mut day = None;
    for r in rows {
        if r.counts() {
            let c = v.civil(r.row.at);
            if day != Some(c.days) {
                day = Some(c.days);
                out.push(Line::Day(day_label(v, c)));
            }
        }
        out.push(Line::Row(r));
    }
    out
}

/// What the list's last row says when the rows reach it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    /// Loaded rows below the view.
    More(usize),
    /// Every loaded row below is in view, and older entries can be read.
    ScrollForOlder,
    /// Every loaded row below is in view, and nothing older is kept.
    StartOfHistory,
}

impl Note {
    pub fn text(&self) -> String {
        match self {
            Note::More(n) => format!("+{n} more"),
            Note::ScrollForOlder => "scroll for older entries".into(),
            Note::StartOfHistory => "start of history".into(),
        }
    }
}

/// Which lines the list shows: the first, how many, and the note on the
/// last row when the lines reach it.
struct Window {
    first: usize,
    count: usize,
    note: Option<Note>,
}

/// The lines in view for `slots` rows with the selected row on line
/// `sel_line`. Lines that end above the last row are all drawn, with
/// nothing below them; otherwise the last row is a note and the selection
/// stays in view above it.
fn window(lines: &[Line], slots: usize, sel_line: usize, exhausted: bool) -> Window {
    if lines.len() < slots {
        return Window {
            first: 0,
            count: lines.len(),
            note: None,
        };
    }
    let count = slots.saturating_sub(1);
    let first = if sel_line < count {
        0
    } else {
        sel_line + 1 - count
    }
    .min(lines.len() - count);
    let below = lines[first + count..]
        .iter()
        .filter(|l| matches!(l, Line::Row(r) if r.counts()))
        .count();
    let note = if below > 0 {
        Note::More(below)
    } else if exhausted {
        Note::StartOfHistory
    } else {
        Note::ScrollForOlder
    };
    Window {
        first,
        count,
        note: Some(note),
    }
}

/// A UTC offset as the pane's time line names it: "UTC", "UTC+2",
/// "UTC-3:30".
pub fn offset_label(offset: UtcOffset) -> String {
    let secs = offset.0;
    if secs == 0 {
        return "UTC".into();
    }
    let sign = if secs < 0 { '-' } else { '+' };
    let abs = secs.unsigned_abs();
    let (h, m) = (abs / 3600, abs % 3600 / 60);
    if m == 0 {
        format!("UTC{sign}{h}")
    } else {
        format!("UTC{sign}{h}:{m:02}")
    }
}

/// How "what happened" is coloured: approvals in the accent, settings
/// changes in amber, exits dim.
fn what_style(row: &ActivityRow) -> St {
    if row.row == ActivityRowKind::Exit {
        return St::D;
    }
    let kind = row.kind.as_deref().unwrap_or("");
    if Chip::Approvals.admits(row) {
        St::A
    } else if kind.starts_with("subc.config_") {
        St::W
    } else {
        St::NONE
    }
}

pub fn draw(c: &mut Canvas, v: &View, state: &ActivityState, typing: bool) {
    let snap = v.snap;
    chrome(
        c,
        Tab::Activity,
        snap.visible_tabs(),
        &v.clock(),
        &snap.host.data.label,
    );
    let panel = &snap.activity_log;
    let log = &panel.data;
    let l = layout(c.w, c.h);

    // The heading: the title, the kind chips, the filter, and how the feed
    // is doing.
    c.put(2, 3, "Activity", St::B);
    let mut cx = 14;
    for chip in Chip::ALL {
        let text = format!(" {} ", chip.label());
        let st = if chip == state.chip {
            St::bg(Bg::Key).bold()
        } else {
            St::D
        };
        cx = c.put(cx, 3, &text, st) + 1;
    }
    let meta = v.meta(panel, "");
    let right_start = if meta.text.is_empty() {
        if panel.loaded {
            let (dot, dot_st) = live_dot(v.tick);
            c.put(c.w - 3, 3, dot, dot_st);
            c.right(c.w - 4, 3, "live", St::D)
        } else {
            c.right(c.w - 2, 3, "reading the ledger…", St::D)
        }
    } else {
        let room = (c.w - 2 - cx - 1).max(0) as usize;
        c.right(c.w - 2, 3, &trunc(&meta.text, room), meta.st)
    };
    let rows = shown(log, state);
    if !state.filter.is_empty() || typing {
        let prev = c.clip_to(Clip {
            x0: 0,
            y0: 0,
            x1: right_start - 1,
            y1: c.h,
        });
        let sx = cx + 1;
        c.put(sx, 3, "/", St::A);
        let end = c.put(sx + 2, 3, &state.filter, St::B.underline());
        if typing {
            c.put(end, 3, "▏", St::A);
        }
        let n = rows.iter().filter(|r| r.counts()).count();
        let count = if n == 1 {
            "1 match".to_string()
        } else {
            format!("{n} matches")
        };
        c.put(end + 1, 3, &count, St::D);
        c.set_clip(prev);
    }
    c.hline(2, 4, c.w - 4);

    // The list.
    let selectable: Vec<&DisplayRow> = rows.iter().filter(|r| r.counts()).collect();
    let sel_row = selectable
        .get(selected_pos(&selectable, state.sel.as_ref()))
        .copied();
    let lines = lines(v, &rows);
    let sel_line = sel_row
        .and_then(|s| {
            lines
                .iter()
                .position(|line| matches!(line, Line::Row(r) if std::ptr::eq(*r, s)))
        })
        .unwrap_or(0);
    let slots = (l.last - 5 + 1).max(0) as usize;
    let win = window(&lines, slots, sel_line, log.history_exhausted);
    let mut y = 5;
    for line in lines.iter().skip(win.first).take(win.count) {
        match line {
            Line::Day(label) => {
                c.put(2, y, label, St::D);
            }
            Line::Row(r) if !r.counts() => {
                c.put(2, y, &trunc(&r.row.what, (l.lw - 2).max(0) as usize), St::D);
            }
            Line::Row(r) => {
                list_row(c, v, &l, y, r);
                if sel_row.is_some_and(|s| std::ptr::eq(*r, s)) {
                    c.paint(1, y, l.lw, St::bg(Bg::Sel));
                }
            }
        }
        y += 1;
    }
    if let Some(note) = &win.note {
        c.put(2, y, &note.text(), St::D);
    }
    if rows.iter().all(|r| !r.counts()) {
        let note = if !panel.loaded {
            "Reading the activity ledger…"
        } else if log.rows.iter().all(|r| !r.counts()) {
            "No activity recorded yet"
        } else {
            "No loaded entry matches"
        };
        c.put(2, 5, &trunc(note, (l.lw - 2).max(0) as usize), St::D);
    }
    if meta.dim {
        c.dim_rect(1, 5, l.lw, l.last - 4);
    }

    if l.pane {
        c.vline(l.lw + 2, 5, l.last - 4);
        if let Some(r) = sel_row {
            let prev = c.clip_to(Clip {
                x0: 0,
                y0: 0,
                x1: c.w,
                y1: l.last + 1,
            });
            pane(c, v, &l, r);
            c.set_clip(prev);
        }
    }

    let enter = match sel_row {
        Some(r) if r.is_group() && r.expanded => "collapse",
        Some(r) if r.is_group() => "expand",
        _ => "open subject",
    };
    let mut hints = vec![("↑↓", "move"), ("⏎", enter)];
    if snap.serves.list_filter.contains(Tab::Activity) {
        hints.push(("/", "filter"));
    }
    hints.push(("tab", "kind"));
    let status = format!("{} today · ledger and process events", today_count(v, log));
    frame_end(c, &hints, &status, St::D);
}

/// One entry, group or exit row of the list at screen row `y`.
fn list_row(c: &mut Canvas, v: &View, l: &Layout, y: i32, r: &DisplayRow) {
    let indent = if r.nested { 2 } else { 0 };
    c.put(2, y, &v.civil(r.row.at).hm(), St::D);
    if r.is_group() {
        c.put(7, y, if r.expanded { "▾" } else { "▸" }, St::D);
    } else if r.nested {
        c.put(7, y, "↳", St::D);
    }
    c.put(
        9 + indent,
        y,
        &pad_right(r.subject(), (17 - indent) as usize),
        St::B,
    );
    c.put(
        WHAT_X + indent,
        y,
        &trunc(r.what(), (l.what_w - indent).max(0) as usize),
        what_style(r.row),
    );
    if l.wide && !r.is_group() {
        if let Some(kind) = &r.row.kind {
            c.put(l.kind_x, y, &trunc(kind, KIND_W as usize), St::F);
        }
        if let Some(seq) = r.row.seq {
            c.right(l.seq_end, y, &trunc(&thousands(seq), SEQ_W as usize), St::D);
        }
    }
    if let Some(who) = &r.row.who {
        c.right(l.lw, y, &trunc(who, l.who_w.max(0) as usize), St::D);
    }
}

/// The rows the detail pane draws under the summary and time, as label and
/// value. An exit has no actor, seq or details: the daemon reports it.
pub fn pane_rows(r: &ActivityRow) -> Vec<(&'static str, String)> {
    let subject = if r.subject == "Service" {
        "CortexKit service".to_string()
    } else {
        format!("module {}", r.subject)
    };
    if r.row == ActivityRowKind::Exit {
        return vec![
            ("By", "CortexKit service".into()),
            ("Subject", subject),
            ("Kind", "process exit".into()),
        ];
    }
    let by =
        r.by.clone()
            .or_else(|| r.who.clone())
            .unwrap_or_else(|| super::UNKNOWN.into());
    let mut rows = vec![("By", by)];
    if let Some(actor) = &r.actor {
        rows.push(("Principal", principal_text(&actor.principal)));
    }
    rows.push(("Subject", subject));
    if let Some(kind) = &r.kind {
        rows.push(("Kind", kind.clone()));
    }
    if let Some(seq) = r.seq {
        rows.push(("Seq", thousands(seq)));
    }
    if let Some(build) = &r.build {
        rows.push(("Build", build.clone()));
    }
    rows
}

/// The raw principal is support information, never the friendly list label.
fn principal_text(principal: &Principal) -> String {
    match principal {
        Principal::Direct => "direct".into(),
        Principal::Reserved { module_id } => format!("reserved:{module_id}"),
        Principal::Unverified => "unverified".into(),
    }
}

fn visible_pane_rows(r: &DisplayRow) -> Vec<(&'static str, String)> {
    let Some(group) = &r.group else {
        return pane_rows(r.row);
    };
    let by = r
        .row
        .by
        .clone()
        .or_else(|| r.row.who.clone())
        .unwrap_or_else(|| super::UNKNOWN.into());
    let mut rows = vec![("By", by)];
    if let Some(actor) = &r.row.actor {
        rows.push(("Principal", principal_text(&actor.principal)));
    }
    rows.push(("Subject", "service activity".into()));
    rows.push(("Entries", group.len().to_string()));
    rows
}

/// The detail pane for the selected row.
fn pane(c: &mut Canvas, v: &View, l: &Layout, r: &DisplayRow) {
    let x = l.lw + 5;
    let dw = (c.w - x - 2).max(0);
    let summary = format!("{} {}", r.subject(), r.what());
    c.put(x, 5, &trunc(&summary, dw as usize), St::B);
    let when = format!(
        "{} local · {}",
        v.civil(r.row.at).hms(),
        offset_label(v.snap.host.data.utc_offset)
    );
    c.put(x, 6, &trunc(&when, dw as usize), St::D);
    let mut y = 8;
    for (label, value) in visible_pane_rows(r) {
        c.put(x, y, &pad_right(label, 10), St::D);
        c.put(
            x + 10,
            y,
            &trunc(&value, (dw - 10).max(0) as usize),
            St::NONE,
        );
        y += 1;
    }
    if r.is_group() {
        return;
    }
    let Some(details) = r.row.details.as_ref().filter(|d| !d.is_empty()) else {
        return;
    };
    y += 1;
    if y > l.last {
        return;
    }
    c.put(x, y, "Details", St::D);
    y += 1;
    let room = (l.last - y + 1).max(0) as usize;
    if room == 0 {
        return;
    }
    let rows = detail_rows(details, v.snap.host.data.home.as_deref());
    let view = details_view(&rows, (dw - 2).max(0) as usize);
    // Rows show whole. When they all fit they all show; otherwise the
    // last line says how many rows are left out.
    let total: usize = view.rows.iter().map(Vec::len).sum();
    let budget = if total > room { room - 1 } else { room };
    let (mut used, mut drawn) = (0, 0);
    for lines in &view.rows {
        if used + lines.len() > budget {
            break;
        }
        for line in lines {
            c.put(x + 2, y, &line.key, St::D);
            let st = if line.missing { St::D } else { St::NONE };
            c.put(x + 2 + view.value_col as i32, y, &line.value, st);
            y += 1;
        }
        used += lines.len();
        drawn += 1;
    }
    if drawn < view.rows.len() {
        let more = format!("+{} more", view.rows.len() - drawn);
        c.put(x + 2, y, &trunc(&more, (dw - 2).max(0) as usize), St::D);
    }
}
