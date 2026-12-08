//! The `ck setup` screen: the title, the line saying what setup does, a row
//! per part that changes in place, the messages under it, and one panel at
//! a time (a question, the approval notice, or the summary), with the key
//! hints at the bottom like the app's other screens.
//!
//! When the window is too short, the panel keeps its room first, then the
//! part list shows a window around the part being worked on, ending "+N
//! more"; messages keep their newest lines in what is left.

use ratatui::buffer::Buffer;

use crate::draw::{frame_end, trunc, width, Canvas};
use crate::screens::upgrade::wrap_verbatim;
use crate::setup::{
    Mark, Question, Row, SafetyQuestion, SetupView, Tone, CLOSE_LINE, SAFETY_QUESTION,
    SENTENCE_COLUMN, TITLE,
};
use crate::theme::{Bg, St, Theme};

/// The sentence under the title before setup knows what it will do.
pub const LOOKING: &str = "Looking at this computer…";

/// The title of the panel shown while a system prompt is up.
pub const APPROVAL: &str = "Waiting for your approval";

/// The title of the panel at the end.
pub const SUMMARY: &str = "Summary";

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The first row of the part list.
const LIST_Y: i32 = 5;

/// Draws the whole frame into `buf`.
pub fn render(buf: &mut Buffer, view: &SetupView, theme: Theme) {
    let mut c = Canvas::new(buf, theme);
    draw(&mut c, view);
}

/// One panel's contents.
struct Panel {
    title: String,
    lines: Vec<(String, St)>,
    choices: Option<(Vec<String>, usize)>,
}

impl Panel {
    /// Rows the panel takes: its border, a blank row inside each edge, the
    /// lines, and the choices after a blank row.
    fn height(&self) -> usize {
        let choices = self.choices.as_ref().map_or(0, |(c, _)| c.len());
        let gap = usize::from(!self.lines.is_empty() && choices > 0);
        self.lines.len() + gap + choices + 4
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
    let x = 2;
    let w = (c.w - 4).max(1);
    if view.header.is_empty() {
        // A run that ended before it planned anything has nothing to say here.
        if view.summary.is_none() {
            c.put(x, 3, &trunc(LOOKING, w as usize), St::D);
        }
    } else {
        c.put(x, 3, &trunc(&view.header, w as usize), St::NONE);
    }

    let panel = panel(view, (w - 6).max(1) as usize);
    let messages: Vec<String> = view
        .messages
        .iter()
        .flat_map(|m| wrap_verbatim(m, w as usize))
        .collect();
    let room = (c.h - 2 - LIST_Y).max(0) as usize;
    let panel_rows = panel.as_ref().map_or(0, |p| p.height() + 1);
    let left = room.saturating_sub(panel_rows);
    let (window, shown_messages) = fit(&view.rows, messages.len(), left);

    let mut y = LIST_Y;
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
        let gap = i32::from(panel.height() < room);
        draw_panel(c, x, y + gap, w, panel);
    }

    let hints: &[(&str, &str)] = if view.question.is_some() {
        &[("↑↓", "choose"), ("⏎", "select")]
    } else if view.summary.is_some() {
        &[("⏎", "close")]
    } else {
        &[]
    };
    let status = if view.working() { "Working…" } else { "" };
    frame_end(c, hints, status, St::D);
}

fn draw_safety(c: &mut Canvas, question: &SafetyQuestion, selected: usize) {
    let Some(choice) = question.choices.get(selected) else {
        return;
    };
    c.put(1, 0, "◆", St::A.bold());
    let title = if question.detail_offset.is_some() {
        "Safety level"
    } else {
        SAFETY_QUESTION
    };
    c.put(3, 0, title, St::B);
    c.hline(0, 1, c.w);
    let inner = (c.w - 6).max(0) as usize;
    let mut highlights;
    let (top, lines, offset, hints) = if let Some(offset) = question.detail_offset {
        c.put(3, 3, &format!("{} — all settings", choice.label), St::B);
        (
            5,
            &choice.details,
            offset,
            [("↑↓", "scroll"), ("?", "levels")],
        )
    } else {
        let mut y = 3;
        let sentence_x = 3 + SENTENCE_COLUMN as i32;
        let sentence_width = inner.min(80).saturating_sub(SENTENCE_COLUMN);
        for (index, choice) in question.choices.iter().enumerate() {
            let lines = choice.sentence_lines(sentence_width);
            if selected == index {
                c.put(3, y, "›", St::A.bold());
                for row in y..y + lines.len() as i32 {
                    c.paint(2, row, (c.w - 4).max(0), St::bg(Bg::Sel));
                }
            }
            c.put(5, y, &(index + 1).to_string(), St::D);
            c.put(
                8,
                y,
                &choice.label,
                if selected == index { St::B } else { St::NONE },
            );
            for line in lines {
                c.put(sentence_x, y, line.trim_end(), St::NONE);
                y += 1;
            }
        }
        highlights = choice.highlights.clone();
        if choice.more_highlights > 0 {
            highlights.push(format!("+ {} more", choice.more_highlights));
        }
        (y + 1, &highlights, 0, [("↑↓", "choose"), ("?", "details")])
    };
    let room = (c.h - top - 3).max(0) as usize;
    let offset = offset.min(lines.len().saturating_sub(room));
    for (index, line) in lines.iter().skip(offset).take(room).enumerate() {
        c.put(3, top + index as i32, &trunc(line, inner), St::NONE);
    }
    if question.detail_offset.is_some() && lines.len() > room && room > 0 {
        c.put(
            3,
            c.h - 3,
            &format!("{}–{} of {}", offset + 1, offset + room, lines.len()),
            St::D,
        );
    }
    frame_end(
        c,
        &[hints[0], hints[1], ("⏎", "apply"), ("esc/q", "skip")],
        "",
        St::D,
    );
}

/// The panel that shows now: a question first, then the approval notice,
/// then the summary.
fn panel(view: &SetupView, inner: usize) -> Option<Panel> {
    let wrapped = |text: &str, st: St| -> Vec<(String, St)> {
        wrap_verbatim(text, inner)
            .into_iter()
            .map(|line| (line, st))
            .collect()
    };
    if let Some(Question {
        title,
        body,
        choices,
        selected,
        ..
    }) = &view.question
    {
        return Some(Panel {
            title: title.clone(),
            lines: body.iter().flat_map(|l| wrapped(l, St::NONE)).collect(),
            choices: Some((choices.clone(), *selected)),
        });
    }
    if let Some(sentence) = &view.prompt {
        return Some(Panel {
            title: APPROVAL.into(),
            lines: wrapped(sentence, St::NONE),
            choices: None,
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
    })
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
    let start = current.saturating_sub(1).min(n - keep);
    (start..start + keep, 0)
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

fn draw_panel(c: &mut Canvas, x: i32, y: i32, w: i32, panel: &Panel) {
    c.boxed(x, y, w, panel.height() as i32, &panel.title);
    let mut row = y + 2;
    for (line, st) in &panel.lines {
        c.put(x + 3, row, line, *st);
        row += 1;
    }
    if let Some((choices, selected)) = &panel.choices {
        if !panel.lines.is_empty() {
            row += 1;
        }
        for (i, choice) in choices.iter().enumerate() {
            if i == *selected {
                c.put(x + 3, row, "❯", St::A.bold());
                c.put(x + 5, row, &trunc(choice, (w - 8).max(0) as usize), St::B);
                c.paint(x + 1, row, w - 2, St::bg(Bg::Sel));
            } else {
                c.put(
                    x + 5,
                    row,
                    &trunc(choice, (w - 8).max(0) as usize),
                    St::NONE,
                );
            }
            row += 1;
        }
    }
}
