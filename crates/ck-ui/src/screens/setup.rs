//! The `ck setup` screen: the title, what setup does, a row
//! per part that changes in place, the messages under it, and one panel at
//! a time (a question, the approval notice, or the summary), with the key
//! hints at the bottom like the app's other screens.
//!
//! When the window is too short, the panel keeps its room first, then the
//! part list shows a window around the part being worked on, ending "+N
//! more"; messages keep their newest lines in what is left.

mod page;

pub use page::code_as_text;

use ratatui::buffer::Buffer;

use crate::draw::{footer_fit, frame_end, keys, trunc, width, Canvas};
use crate::screens::upgrade::wrap_verbatim;
use crate::setup::{
    KeyOutcome, Mark, PasswordPage, Question, Row, SafetyChoice, SafetyQuestion, SetupView, Tone,
    CLOSE_LINE, PREVIEW_LIMIT, SAFETY_QUESTION, SENTENCE_COLUMN, TITLE,
};
use crate::theme::{Bg, St, Theme};

/// The sentence under the title before setup knows what it will do.
pub const LOOKING: &str = "Looking at this computer…";

/// The title of the panel shown while a system prompt is up.
pub const APPROVAL: &str = "Waiting for your approval";

/// The title of the panel at the end.
pub const SUMMARY: &str = "Summary";

/// Ends a summary that is too long for the window.
const MORE_AFTER_CLOSING: &str = "The rest shows in the terminal when you close this.";

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The first row of the part list under a header with one line.
const LIST_Y: i32 = 5;
/// The rows of the part list that a longer header leaves visible.
const LEAST_PARTS: usize = 3;
const PANEL_X: i32 = 2;
const FULL_BODY_Y: i32 = 2;
const FOOTER_ROWS: i32 = 2;

fn panel_width(columns: i32) -> i32 {
    (columns - 2 * PANEL_X).max(1)
}

fn panel_inner_width(w: i32) -> usize {
    (w - 6).max(1) as usize
}

/// Whether the paragraph question can show all its text and choices above the footer.
pub fn paragraph_question_fits(question: &Question, columns: u16, rows: u16) -> bool {
    let w = panel_width(i32::from(columns));
    width(&question.title) as i32 + 5 <= w
        && question
            .choices
            .iter()
            .all(|choice| width(choice) as i32 + 8 <= w)
        && question_panel(question, panel_inner_width(w)).height(true) as i32
            <= i32::from(rows) - FULL_BODY_Y - FOOTER_ROWS
}

/// Whether a page with parts shows the whole `header` above them while it asks
/// `question`. Where it doesn't, the question itself has to say what the header says.
pub fn header_fits(header: &str, question: &Question, columns: u16, rows: u16) -> bool {
    let w = panel_width(i32::from(columns));
    let room = (i32::from(rows) - FOOTER_ROWS - LIST_Y).max(0) as usize;
    let panel = question_panel(question, panel_inner_width(w));
    header_has_room(
        &header_lines(header, w as usize),
        LEAST_PARTS,
        Some(&panel),
        room,
    )
}

fn header_lines(header: &str, w: usize) -> Vec<String> {
    let mut lines = header.lines();
    let first = lines.next().map(|line| trunc(line, w));
    first
        .into_iter()
        .chain(lines.flat_map(|line| wrap_verbatim(line, w)))
        .collect()
}

fn header_has_room(lines: &[String], parts: usize, panel: Option<&Panel>, room: usize) -> bool {
    lines.len() <= 1
        || lines.len() - 1 + parts.min(LEAST_PARTS) + panel.map_or(0, |p| p.height(false) + 1)
            <= room
}

/// Draws the whole frame into `buf`.
pub fn render(buf: &mut Buffer, view: &SetupView, theme: Theme) {
    let mut c = Canvas::new(buf, theme);
    draw(&mut c, view);
}

/// One panel's contents.
struct Panel {
    title: String,
    lines: Vec<(String, St)>,
    choices: Option<(Vec<PanelChoice>, usize)>,
    /// A line under the choices that has its place also while it is empty.
    status: Option<(String, St)>,
}

struct PanelChoice {
    lines: Vec<String>,
    note: Option<String>,
}

impl Panel {
    /// The compact panel leaves out the padding just inside the borders.
    fn height(&self, compact: bool) -> usize {
        let choices = self.choices.as_ref().map_or(0, |(choices, _)| {
            choices.iter().map(|choice| choice.lines.len()).sum()
        });
        let gap = usize::from(!self.lines.is_empty() && choices > 0);
        let status = 2 * usize::from(self.status.is_some());
        self.lines.len() + gap + choices + status + 2 + 2 * usize::from(!compact)
    }

    /// Leaves out text until the compact panel has `rows` rows. Choices and
    /// fields always stay, and the text nearest to them. Without any, the panel
    /// is a summary, which is printed whole after it closes.
    fn shorten(&mut self, rows: usize) {
        let excess = self.height(true).saturating_sub(rows);
        if excess == 0 {
            return;
        }
        if self.choices.is_some() {
            self.lines.drain(..excess.min(self.lines.len()));
        } else {
            let kept = self.lines.len().saturating_sub(excess + 1);
            self.lines.truncate(kept);
            self.lines.push((MORE_AFTER_CLOSING.into(), St::D));
        }
    }
}

pub fn draw(c: &mut Canvas, view: &SetupView) {
    if let Some(question) = &view.question {
        if let Some(safety) = &question.safety {
            draw_safety(c, safety, question.selected);
            return;
        }
    }
    c.put(1, 0, "◆", St::A.bold());
    c.put(3, 0, TITLE, St::B);
    c.hline(0, 1, c.w);
    if let (Some(page), None, None) = (&view.page, &view.question, &view.password) {
        page::draw(c, page);
        return;
    }
    let x = PANEL_X;
    let w = panel_width(c.w);
    let mut room = (c.h - FOOTER_ROWS - LIST_Y).max(0) as usize;
    let mut panel = panel(view, panel_inner_width(w), room);
    if let Some(panel) = &mut panel {
        let parts_rows = view.rows.len() + usize::from(!view.rows.is_empty());
        let takes_the_parts_list = view.password.is_some()
            || view
                .question
                .as_ref()
                .is_some_and(Question::uses_paragraph_layout);
        // The checklist shows a window of its rows, so it always fits.
        let too_tall = view.checklist.is_none() && panel.height(false) > room;
        if too_tall || (takes_the_parts_list && panel.height(false) + parts_rows > room) {
            let rows = (c.h - FOOTER_ROWS - FULL_BODY_Y).max(0) as usize;
            panel.shorten(rows);
            // Give the prose and choices the space normally used by the parts list.
            draw_panel(c, x, FULL_BODY_Y, w, panel, true);
            draw_footer(c, view);
            return;
        }
    }
    let mut y = LIST_Y;
    if let Some(checklist) = &view.checklist {
        c.put(x, 3, &trunc(&checklist.status, w as usize), St::D);
    } else if view.header.is_empty() {
        // A run that ended before it planned anything has nothing to say here.
        if view.summary.is_none() {
            c.put(x, 3, &trunc(LOOKING, w as usize), St::D);
        }
    } else {
        let header = header_lines(&view.header, w as usize);
        // A heading without the lines under it would seem to stand for the parts.
        if header_has_room(&header, view.rows.len(), panel.as_ref(), room) {
            for (row, line) in header.iter().enumerate() {
                c.put(x, 3 + row as i32, line.trim_end(), St::NONE);
            }
            let more = header.len().saturating_sub(1);
            y += more as i32;
            room -= more;
        }
    }

    let messages: Vec<String> = view
        .messages
        .iter()
        .flat_map(|m| wrap_verbatim(m, w as usize))
        .collect();
    let panel_rows = panel.as_ref().map_or(0, |p| p.height(false) + 1);
    let left = room.saturating_sub(panel_rows);
    let (window, shown_messages) = fit(&view.rows, messages.len(), left);

    let name_w = view
        .rows
        .iter()
        .map(|r| width(&r.name))
        .max()
        .unwrap_or(0)
        .min((w / 2).max(1) as usize) as i32;
    for row in &view.rows[window.clone()] {
        draw_row(c, x, y, w, name_w, row, view.tick);
        y += 1;
    }
    let hidden = view.rows.len() - window.len();
    if hidden > 0 && window.len() < left {
        c.put(x, y, &format!("+{hidden} more"), St::F);
        y += 1;
    }
    if shown_messages > 0 {
        y += 1;
        for line in &messages[messages.len() - shown_messages..] {
            c.put(x, y, &trunc(line, w as usize), St::NONE);
            y += 1;
        }
    }
    if let Some(panel) = &panel {
        // Keep the choices and border above the footer when the panel needs the full list area.
        let gap = i32::from(panel.height(false) < room);
        draw_panel(c, x, y + gap, w, panel, false);
    }

    draw_footer(c, view);
}

fn draw_footer(c: &mut Canvas, view: &SetupView) {
    let hints: &[(&str, &str)] = if view.checklist.is_some() {
        &[
            ("↑↓", "move"),
            ("space", "toggle"),
            ("⏎", "continue"),
            ("esc", "leave"),
        ]
    } else if view.password.is_some() {
        &[("⏎", "continue"), ("ctrl-c", "stop")]
    } else if view.question.is_some() {
        &[("↑↓", "choose"), ("⏎", "select")]
    } else if view.summary.is_some() {
        &[("⏎", "close")]
    } else {
        &[]
    };
    let status = if view.working() { "Working…" } else { "" };
    frame_end(c, hints, status, St::D);
}

const SAFETY_HINTS: &[(&str, &str)] = &[
    ("↑↓", "choose"),
    ("PgUp/PgDn", "scroll"),
    ("?", "every setting"),
    ("⏎", "apply"),
    ("esc/q", "keep current settings"),
];
const STACKED_HINTS: &[(&str, &str)] = &[
    SAFETY_HINTS[0],
    SAFETY_HINTS[2],
    SAFETY_HINTS[3],
    SAFETY_HINTS[4],
];
const DETAILS_HINTS: &[(&str, &str)] = &[
    ("↑↓", "scroll"),
    ("?/esc", "levels"),
    SAFETY_HINTS[3],
    ("q", "keep current settings"),
];

fn safety_footer_top(columns: i32, rows: i32, hints: &[(&str, &str)]) -> i32 {
    rows - 2 - i32::from(footer_fit(columns, hints, "").0 < hints.len())
}

fn safety_footer(c: &mut Canvas, hints: &[(&str, &str)]) {
    let rule = safety_footer_top(c.w, c.h, hints);
    if rule == c.h - 2 {
        frame_end(c, hints, "", St::D);
    } else {
        let (navigation, answers) = hints.split_at(hints.len() - 2);
        c.hline(0, rule, c.w);
        for (row, group) in [(rule + 1, navigation), (rule + 2, answers)] {
            let (count, _) = footer_fit(c.w, group, "");
            keys(c, 1, row, &group[..count]);
        }
    }
}

fn draw_safety(c: &mut Canvas, question: &SafetyQuestion, selected: usize) {
    let Some(choice) = question.choices.get(selected) else {
        return;
    };
    c.put(1, 0, "◆", St::A.bold());
    c.hline(0, 1, c.w);
    let hints = if let Some(offset) = question.detail_offset {
        c.put(3, 0, "Safety level", St::B);
        c.put(3, 3, &format!("{} — all settings", choice.label), St::B);
        let inner = (c.w - 6).max(0) as usize;
        let footer = safety_footer_top(c.w, c.h, DETAILS_HINTS);
        let room = (footer - 6).max(0) as usize;
        let offset = offset.min(choice.details.len().saturating_sub(room));
        for (index, line) in choice.details.iter().skip(offset).take(room).enumerate() {
            c.put(3, 5 + index as i32, &trunc(line, inner), St::NONE);
        }
        if choice.details.len() > room && room > 0 {
            c.put(
                3,
                footer - 1,
                &format!(
                    "{}–{} of {}",
                    offset + 1,
                    offset + room,
                    choice.details.len()
                ),
                St::D,
            );
        }
        DETAILS_HINTS
    } else if let Some(preview) = SafetyPreview::new(question, choice, c.w, c.h) {
        c.put(3, 0, "Safety level", St::B);
        preview.draw(c, question, selected);
        SAFETY_HINTS
    } else {
        c.put(3, 0, TITLE, St::B);
        let x = 2;
        let w = (c.w - 4).max(1);
        let inner = (w - 6).max(0) as usize;
        let sentence_width = inner.min(80).saturating_sub(SENTENCE_COLUMN);
        let indent = " ".repeat(SENTENCE_COLUMN - 2);
        let choices = question
            .choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let mut lines = choice.sentence_lines(sentence_width);
                lines[0] = format!("{}  {:<8}   {}", index + 1, choice.label, lines[0]);
                for line in &mut lines[1..] {
                    line.insert_str(0, &indent);
                }
                PanelChoice { lines, note: None }
            })
            .collect();
        let panel = Panel {
            title: trunc(SAFETY_QUESTION, (w - 6).max(0) as usize),
            lines: Vec::new(),
            choices: Some((choices, selected)),
            status: None,
        };
        let height = panel.height(false) as i32;
        let footer = safety_footer_top(c.w, c.h, STACKED_HINTS);
        let y = (footer - height).clamp(2, LIST_Y + 1);
        draw_panel(c, x, y, w, &panel, false);

        let top = y + height + 1;
        let room = (footer - top).max(0) as usize;
        let highlights = choice
            .highlight_groups(PREVIEW_LIMIT)
            .flat_map(|(heading, lines)| {
                std::iter::once(heading.to_string())
                    .chain(lines.into_iter().map(|line| format!("  {line}")))
            });
        let more = choice.highlights.len().saturating_sub(PREVIEW_LIMIT);
        let more_line = (more > 0).then(|| format!("+ {more} more"));
        for (index, line) in highlights.chain(more_line).take(room).enumerate() {
            c.put(x + 3, top + index as i32, &trunc(&line, inner), St::NONE);
        }
        STACKED_HINTS
    };
    let leave = question.status.leave().to_lowercase();
    let mut hints: Vec<(&str, &str)> = hints.to_vec();
    if let Some(last) = hints.last_mut() {
        last.1 = &leave;
    }
    safety_footer(c, &hints);
}

const LEVEL_WIDTH: i32 = 24;
const PANE_GAP: i32 = 2;
const MAX_PREVIEW_INNER: i32 = 84;
// Two borders and a blank row below the content.
const PANE_FRAME_ROWS: i32 = 3;

struct SafetyPreview {
    x: i32,
    top: i32,
    height: i32,
    right_width: i32,
    status: Vec<String>,
    lines: Vec<(String, St)>,
}

impl SafetyPreview {
    fn new(
        question: &SafetyQuestion,
        choice: &SafetyChoice,
        columns: i32,
        rows: i32,
    ) -> Option<Self> {
        if columns < 72 || rows < 20 {
            return None;
        }
        let w = (columns - 4).min(LEVEL_WIDTH + PANE_GAP + MAX_PREVIEW_INNER + 4);
        let right_width = w - LEVEL_WIDTH - PANE_GAP;
        let inner = (right_width - 4) as usize;
        let now = question.status.sentence(&question.choices);
        let status = wrap_verbatim(
            &format!("{now} You can change this later with ck safety."),
            w as usize,
        );
        let top = 4 + status.len() as i32;
        let mut lines: Vec<_> = wrap_verbatim(&choice.sentence, inner)
            .into_iter()
            .map(|line| (line, St::NONE))
            .collect();
        for (index, (heading, items)) in choice.highlight_groups(usize::MAX).enumerate() {
            if index == 0 {
                lines.push((String::new(), St::NONE));
            }
            lines.extend(
                wrap_verbatim(heading, inner)
                    .into_iter()
                    .map(|line| (line, St::B)),
            );
            for item in items {
                lines.extend(wrap_verbatim(item, inner - 4).into_iter().enumerate().map(
                    |(line_index, line)| {
                        let prefix = if line_index == 0 { "  · " } else { "    " };
                        (format!("{prefix}{line}"), St::NONE)
                    },
                ));
            }
        }
        lines.push((String::new(), St::NONE));
        lines.extend(
            wrap_verbatim(&choice.summary(), inner)
                .into_iter()
                .map(|line| (line, St::D)),
        );
        // The level list also has a blank row above its first choice.
        let content_rows = lines.len().max(question.choices.len() + 1);
        let height = (content_rows as i32 + PANE_FRAME_ROWS)
            .min(safety_footer_top(columns, rows, SAFETY_HINTS) - top);
        Some(Self {
            x: (columns - w) / 2,
            top,
            height,
            right_width,
            status,
            lines,
        })
    }

    fn room(&self) -> usize {
        (self.height - PANE_FRAME_ROWS).max(0) as usize
    }

    fn last_offset(&self) -> usize {
        self.lines.len().saturating_sub(self.room())
    }

    fn draw(&self, c: &mut Canvas, question: &SafetyQuestion, selected: usize) {
        c.put(self.x, 2, SAFETY_QUESTION, St::NONE);
        for (index, line) in self.status.iter().enumerate() {
            c.put(self.x, 3 + index as i32, line.trim_end(), St::D);
        }

        c.boxed(self.x, self.top, LEVEL_WIDTH, self.height, "Level");
        for (index, choice) in question.choices.iter().enumerate() {
            let row = self.top + 2 + index as i32;
            let tag = match question.status.mark() {
                Some((marked, tag)) if index == marked => tag,
                _ => "",
            };
            c.put(self.x + 7 + width(&choice.label) as i32, row, tag, St::D);
            draw_choice_line(
                c,
                self.x,
                row,
                LEVEL_WIDTH,
                &choice.label,
                index == selected,
                true,
            );
        }

        let choice = &question.choices[selected];
        let x = self.x + LEVEL_WIDTH + PANE_GAP;
        let right = x + self.right_width - 2;
        c.boxed(x, self.top, self.right_width, self.height, &choice.label);
        let recommendation = if choice.recommended {
            " recommended "
        } else {
            ""
        };
        c.right(right, self.top, recommendation, St::D);
        let offset = question.preview_offset.min(self.last_offset());
        if offset > 0 {
            c.right(
                right - width(recommendation) as i32,
                self.top,
                " ↑ more ",
                St::D,
            );
        }
        if offset + self.room() < self.lines.len() {
            c.right(right, self.top + self.height - 1, " ↓ more ", St::D);
        }
        for (index, (line, style)) in self.lines.iter().skip(offset).take(self.room()).enumerate() {
            c.put(x + 2, self.top + 1 + index as i32, line.trim_end(), *style);
        }
    }
}

pub(crate) fn page_safety(
    question: &mut SafetyQuestion,
    selected: usize,
    columns: i32,
    rows: i32,
    down: bool,
) -> KeyOutcome {
    let Some(preview) = question
        .choices
        .get(selected)
        .and_then(|choice| SafetyPreview::new(question, choice, columns, rows))
    else {
        return KeyOutcome::Ignored;
    };
    let previous = question.preview_offset.min(preview.last_offset());
    let next = if down {
        (previous + preview.room()).min(preview.last_offset())
    } else {
        previous.saturating_sub(preview.room())
    };
    question.preview_offset = next;
    if next == previous {
        KeyOutcome::Ignored
    } else {
        KeyOutcome::Moved
    }
}

/// The panel that shows now: a question first, then the approval notice,
/// then the summary.
fn panel(view: &SetupView, inner: usize, room: usize) -> Option<Panel> {
    let wrapped = |text: &str, st: St| -> Vec<(String, St)> {
        wrap_verbatim(text, inner)
            .into_iter()
            .map(|line| (line, st))
            .collect()
    };
    if let Some(checklist) = &view.checklist {
        let rows = checklist.rows();
        let lines: Vec<_> = checklist
            .body
            .iter()
            .flat_map(|line| wrapped(line, St::NONE))
            .take(room.saturating_sub(6))
            .collect();
        let room = room.saturating_sub(4 + lines.len() + usize::from(!lines.is_empty()));
        let keep = if rows.len() > room && room > 1 {
            room - 1
        } else {
            room
        };
        let visible = checklist.selected().min(rows.len().saturating_sub(1));
        let mut window = list_window(rows.len(), visible, keep);
        let details = |index| choice_details(checklist.detail_lines(index), inner);
        let extra =
            |window: std::ops::Range<usize>| window.map(|i| details(i).len()).sum::<usize>();
        while window.len() > 1 && window.len() + extra(window.clone()) > keep {
            if visible - window.start > window.end - 1 - visible {
                window.start += 1;
            } else {
                window.end -= 1;
            }
        }
        let mut choices: Vec<_> = window
            .clone()
            .map(|index| {
                let row = &rows[index];
                let tick = if row.ticked { 'x' } else { ' ' };
                let lock = if row.locked { " 🔒" } else { "" };
                PanelChoice {
                    lines: [if row.detail.is_empty() {
                        format!("[{tick}] {}{lock}", row.name)
                    } else {
                        format!("[{tick}] {} — {}{lock}", row.name, row.detail)
                    }]
                    .into_iter()
                    .chain(details(index).into_iter().take(keep.saturating_sub(1)))
                    .collect(),
                    note: checklist.needed_by(index),
                }
            })
            .collect();
        let hidden = rows.len() - window.len();
        if hidden > 0
            && choices
                .iter()
                .map(|choice| choice.lines.len())
                .sum::<usize>()
                < room
        {
            choices.push(PanelChoice {
                lines: vec![String::new()],
                note: Some(format!("+{hidden} more")),
            });
        }
        return Some(Panel {
            title: checklist.title.clone(),
            lines,
            choices: Some((choices, checklist.selected().saturating_sub(window.start))),
            status: None,
        });
    }
    if let Some(password) = &view.password {
        return Some(password_panel(password, inner));
    }
    if let Some(question) = &view.question {
        return Some(question_panel(question, inner));
    }
    if let Some(sentence) = &view.prompt {
        return Some(Panel {
            title: APPROVAL.into(),
            lines: wrapped(sentence, St::NONE),
            choices: None,
            status: None,
        });
    }
    let summary = view.summary.as_ref()?;
    let mut lines: Vec<(String, St)> = summary
        .iter()
        .flat_map(|(line, tone)| wrapped(line, tone_style(*tone)))
        .collect();
    lines.push((String::new(), St::NONE));
    lines.push((CLOSE_LINE.into(), St::D));
    Some(Panel {
        title: SUMMARY.into(),
        lines,
        choices: None,
        status: None,
    })
}

fn question_panel(question: &Question, inner: usize) -> Panel {
    Panel {
        title: question.title.clone(),
        lines: question
            .body
            .iter()
            .flat_map(|line| wrap_verbatim(line, inner))
            .map(|line| (line, St::NONE))
            .collect(),
        choices: Some((
            question
                .choices
                .iter()
                .enumerate()
                .map(|(index, choice)| PanelChoice {
                    lines: (if question.choice_details.is_empty() {
                        vec![choice.clone()]
                    } else {
                        wrap_verbatim(choice, inner.saturating_sub(2).max(1))
                    })
                    .into_iter()
                    .chain(choice_details(question.choice_detail(index), inner))
                    .collect(),
                    note: None,
                })
                .collect(),
            question.selected,
        )),
        status: None,
    }
}

fn choice_details(lines: &[String], inner: usize) -> Vec<String> {
    lines
        .iter()
        .flat_map(|line| wrap_verbatim(line, inner.saturating_sub(4).max(1)))
        .map(|line| format!("  {line}"))
        .collect()
}

fn password_panel(page: &PasswordPage, inner: usize) -> Panel {
    let label_width = page
        .fields
        .iter()
        .map(|(label, _)| width(label) + 1)
        .max()
        .unwrap_or(0);
    // The mark of the field with the cursor takes two columns.
    let dots = inner.saturating_sub(label_width + 3);
    Panel {
        title: page.title.clone(),
        lines: page
            .body
            .iter()
            .flat_map(|line| wrap_verbatim(line, inner))
            .map(|line| (line, St::NONE))
            .collect(),
        choices: Some((
            page.fields
                .iter()
                .map(|(label, typed)| PanelChoice {
                    lines: vec![format!(
                        "{:<label_width$} {}",
                        format!("{label}:"),
                        "•".repeat((*typed).min(dots))
                    )],
                    note: None,
                })
                .collect(),
            page.focus,
        )),
        status: Some((page.status.clone(), St::W)),
    }
}

fn tone_style(tone: Tone) -> St {
    match tone {
        Tone::Plain => St::NONE,
        Tone::Good => St::O,
        Tone::Warn => St::W,
        Tone::Bad => St::E,
        Tone::Quiet => St::D,
    }
}

/// Which rows show, and how many message lines, in `room` rows. The rows
/// show whole when they fit with the messages; otherwise messages keep
/// their newest lines in whatever the rows leave, and when the rows alone
/// don't fit they show a window around the part being worked on (or the
/// next one waiting), with a "+N more" line after it.
fn fit(rows: &[Row], messages: usize, room: usize) -> (std::ops::Range<usize>, usize) {
    if room == 0 {
        return (0..0, 0);
    }
    let n = rows.len();
    if n <= room {
        // A blank row separates the messages from the list.
        let left = room - n;
        let shown = if left > 1 { messages.min(left - 1) } else { 0 };
        return (0..n, shown);
    }
    let keep = room.saturating_sub(1).max(1).min(n);
    let current = rows
        .iter()
        .position(|r| r.mark == Mark::Working)
        .or_else(|| rows.iter().position(|r| r.mark == Mark::Waiting))
        .unwrap_or(0);
    (list_window(n, current, keep), 0)
}

fn list_window(n: usize, current: usize, keep: usize) -> std::ops::Range<usize> {
    let keep = keep.min(n);
    let start = current.saturating_sub(1).min(n - keep);
    let start = start.max((current + 1).saturating_sub(keep).min(n - keep));
    start..start + keep
}

fn draw_row(c: &mut Canvas, x: i32, y: i32, w: i32, name_w: i32, row: &Row, tick: u64) {
    let (glyph, glyph_st, name_st, text_st) = match row.mark {
        Mark::Waiting => ("○", St::F, St::D, St::F),
        Mark::Planned => ("-", St::D, St::NONE, St::D),
        Mark::Working => (SPIN[(tick % 10) as usize], St::A, St::B, St::NONE),
        Mark::Done => ("✓", St::O, St::NONE, St::D),
        Mark::Skipped => ("-", St::D, St::NONE, St::NONE),
        Mark::Limited => ("!", St::W, St::NONE, St::W),
        Mark::Failed => ("✗", St::E, St::B, St::E),
    };
    c.put(x, y, glyph, glyph_st);
    c.put(x + 2, y, &trunc(&row.name, name_w as usize), name_st);
    let text_x = x + 2 + name_w + 2;
    let room = (x + w - text_x).max(0) as usize;
    c.put(text_x, y, &trunc(&row.text, room), text_st);
}

fn draw_panel(c: &mut Canvas, x: i32, y: i32, w: i32, panel: &Panel, compact: bool) {
    c.boxed(x, y, w, panel.height(compact) as i32, &panel.title);
    let mut row = y + 1 + i32::from(!compact);
    for (line, st) in &panel.lines {
        c.put(x + 3, row, line, *st);
        row += 1;
    }
    if let Some((choices, selected)) = &panel.choices {
        if !panel.lines.is_empty() {
            row += 1;
        }
        for (i, choice) in choices.iter().enumerate() {
            for (index, line) in choice.lines.iter().enumerate() {
                let end = draw_choice_line(c, x, row, w, line, i == *selected, index == 0);
                if let Some(note) = choice.note.as_ref().filter(|_| index == 0) {
                    let start = end + if line.is_empty() { 0 } else { 2 };
                    let available = (x + 5 + (w - 8).max(0) - start).max(0) as usize;
                    c.put(start, row, &trunc(note, available), St::D);
                    if i == *selected {
                        c.paint(x + 1, row, w - 2, St::bg(Bg::Sel));
                    }
                }
                row += 1;
            }
        }
    }
    if let Some((line, st)) = &panel.status {
        c.put(x + 3, row + 1, line, *st);
    }
}

fn draw_choice_line(
    c: &mut Canvas,
    x: i32,
    row: i32,
    w: i32,
    line: &str,
    selected: bool,
    first: bool,
) -> i32 {
    if selected && first {
        c.put(x + 3, row, "❯", St::A.bold());
    }
    let end = c.put(
        x + 5,
        row,
        &trunc(line.trim_end(), (w - 8).max(0) as usize),
        if !first {
            St::D
        } else if selected {
            St::B
        } else {
            St::NONE
        },
    );
    if selected {
        c.paint(x + 1, row, w - 2, St::bg(Bg::Sel));
    }
    end
}
