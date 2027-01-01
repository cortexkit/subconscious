//! A setup page that changes while it is open: the code that adds this computer,
//! or a few lines about what happens now.

use qrcodegen::QrCode;

use super::{draw_choice_line, draw_panel, panel_inner_width, panel_width, Panel, PanelChoice};
use super::{FOOTER_ROWS, FULL_BODY_Y, PANEL_X};
use crate::draw::{frame_end, Canvas};
use crate::pairing::QUIET;
use crate::screens::pairing::{draw_code, half_block};
use crate::screens::upgrade::wrap_verbatim;
use crate::setup::{AddCode, Page};
use crate::theme::{Mode, St};

const SCAN: &str = "Point your phone's camera at the code. Alfonso opens and asks you once.";
const TYPE: &str = "Without a phone: in Alfonso on another computer, open Computers, choose \"Add a computer…\" and type";
const LARGER: &str = "A larger window shows the picture for your phone's camera, too.";

/// The light border that the standard asks for. A phone also reads the code with
/// the narrower [`QUIET`], which is what fits a window of 80 by 24.
const FULL_QUIET: i32 = 4;
const GAP: i32 = 3;
const LEAST_TEXT: i32 = 34;
const MOST_TEXT: i32 = 50;
/// The choices, the line that asks for one, and a row to spare.
const ROWS_UNDER_TEXT: i32 = 4;

/// Where the code and the text beside it stand.
struct Beside {
    boxed: bool,
    quiet: i32,
    code_x: i32,
    code_y: i32,
    text_x: i32,
    text_w: i32,
}

fn code_rows(modules: i32, quiet: i32) -> i32 {
    (modules + 2 * quiet + 1) / 2
}

impl Beside {
    /// The first arrangement that shows the whole code with all of the text.
    fn fit(columns: i32, rows: i32, code: &QrCode) -> Option<Self> {
        let room = rows - FULL_BODY_Y - FOOTER_ROWS;
        [(true, FULL_QUIET), (false, QUIET)]
            .into_iter()
            .find_map(|(boxed, quiet)| {
                let high = code_rows(code.size(), quiet);
                let border = i32::from(boxed);
                let code_x = if boxed { PANEL_X + 3 } else { 1 };
                let text_x = code_x + code.size() + 2 * quiet + GAP;
                let right = if boxed { PANEL_X + 2 } else { 1 };
                let text_w = (columns - right - text_x).min(MOST_TEXT);
                let spare = room - high - 2 * border;
                (spare >= 0 && text_w >= LEAST_TEXT).then(|| Self {
                    boxed,
                    quiet,
                    code_x,
                    code_y: FULL_BODY_Y + border + i32::from(boxed && spare >= 2),
                    text_x,
                    text_w,
                })
            })
    }
}

fn wrapped(text: &str, w: i32, st: St) -> impl Iterator<Item = (String, St)> {
    wrap_verbatim(text, w.max(1) as usize)
        .into_iter()
        .map(move |line| (line, st))
}

pub(super) fn draw(c: &mut Canvas, page: &Page) {
    let beside = page.code.as_ref().is_some_and(|code| {
        let Some(picture) = code.picture() else {
            return false;
        };
        let Some(place) = Beside::fit(c.w, c.h, picture) else {
            return false;
        };
        draw_beside(c, page, code, picture, &place)
    });
    if !beside {
        draw_text(c, page);
    }
    let hints: &[(&str, &str)] = if page.choices.is_empty() {
        &[]
    } else {
        &[("↑↓", "choose"), ("⏎", "select")]
    };
    frame_end(c, hints, "", St::D);
}

/// Returns false, with nothing drawn, when the text needs more rows than the code.
fn draw_beside(
    c: &mut Canvas,
    page: &Page,
    code: &AddCode,
    picture: &QrCode,
    place: &Beside,
) -> bool {
    let mut lines: Vec<(String, St)> = Vec::new();
    if !place.boxed {
        lines.push((page.title.clone(), St::B));
        lines.push((String::new(), St::NONE));
    }
    lines.extend(wrapped(SCAN, place.text_w, St::NONE));
    lines.push((String::new(), St::NONE));
    lines.extend(wrapped(TYPE, place.text_w, St::NONE));
    let high = code_rows(picture.size(), place.quiet);
    // An empty row, the digits, and another one before the choices.
    let text_high = lines.len() as i32 + 3 + page.choices.len() as i32;
    if text_high > high {
        return false;
    }
    if place.boxed {
        let w = panel_width(c.w);
        let border = place.code_y - FULL_BODY_Y;
        c.boxed(PANEL_X, FULL_BODY_Y, w, high + 2 * border, &page.title);
    }
    let modules = picture.size();
    draw_code(
        c,
        place.code_x,
        place.code_y,
        modules,
        place.quiet,
        Some(picture),
    );
    let theme = c.theme();
    if theme.is_no_color() && theme.mode() == Mode::Dark {
        // Without colors the light parts would be the dark background.
        let w = modules + 2 * place.quiet;
        c.swap_colors(place.code_x, place.code_y, w, high);
    }
    let mut row = place.code_y;
    if place.boxed {
        row += (high - text_high) / 2;
    }
    for (line, st) in &lines {
        c.put(place.text_x, row, line.trim_end(), *st);
        row += 1;
    }
    c.put(place.text_x, row + 1, &code.digits(), St::B);
    row += 3;
    for (index, choice) in page.choices.iter().enumerate() {
        // The mark of the selected one starts where the text does.
        let (x, w) = (place.text_x - 3, place.text_w + 4);
        draw_choice_line(c, x, row, w, choice, index == page.selected, true);
        row += 1;
    }
    true
}

fn draw_text(c: &mut Canvas, page: &Page) {
    let w = panel_width(c.w);
    let inner = panel_inner_width(w) as i32;
    let lines = match &page.code {
        None => {
            let mut lines = Vec::new();
            if let Some(lead) = &page.lead {
                lines.extend(wrapped(lead, inner, St::B));
                if !page.lines.is_empty() {
                    lines.push((String::new(), St::NONE));
                }
            }
            for line in &page.lines {
                lines.extend(wrapped(line, inner, St::NONE));
            }
            lines
        }
        Some(code) => {
            let mut lines = Vec::new();
            if code.picture().is_some() {
                lines.extend(wrapped(LARGER, inner, St::D));
                lines.push((String::new(), St::NONE));
            }
            lines.extend(wrapped(TYPE, inner, St::NONE));
            lines.push((String::new(), St::NONE));
            lines.push((code.digits().to_string(), St::B));
            lines
        }
    };
    let choices = page
        .choices
        .iter()
        .map(|choice| PanelChoice {
            lines: vec![choice.clone()],
            note: None,
        })
        .collect::<Vec<_>>();
    let mut panel = Panel {
        title: page.title.clone(),
        lines,
        choices: (!choices.is_empty()).then_some((choices, page.selected)),
        status: None,
    };
    let room = (c.h - FOOTER_ROWS - FULL_BODY_Y).max(0) as usize;
    let compact = panel.height(false) > room;
    // The lines nearest to the choices stay, and the digits are among them.
    let excess = panel.height(true).saturating_sub(room);
    panel.lines.drain(..excess.min(panel.lines.len()));
    draw_panel(c, PANEL_X, FULL_BODY_Y, w, &panel, compact);
}

/// The same page for a terminal that only gets lines, without the choices. `size`
/// is the window's columns and rows, or `None` for a terminal without colors,
/// which can't show the picture.
pub fn code_as_text(code: &AddCode, size: Option<(u16, u16)>) -> Vec<String> {
    let picture = code.picture().zip(size).map(|(picture, (columns, rows))| {
        let fits = picture.size() + 2 * QUIET <= i32::from(columns)
            && code_rows(picture.size(), QUIET) + ROWS_UNDER_TEXT <= i32::from(rows);
        fits.then_some(picture)
    });
    let mut lines = Vec::new();
    match picture {
        Some(Some(_)) => lines.push(SCAN.to_owned()),
        Some(None) => lines.push(LARGER.to_owned()),
        None => {}
    }
    lines.push(TYPE.to_owned());
    lines.push(format!("  {}", code.digits().as_str()));
    if let Some(Some(picture)) = picture {
        let symbol = picture.size() + 2 * QUIET;
        lines.extend((0..symbol).step_by(2).map(|row| {
            let cells: String = (0..symbol)
                .map(|column| half_block(picture, QUIET, column, row))
                .collect();
            // Black on white, whatever the terminal's own colors are.
            format!("\x1b[38;5;16;48;5;231m{cells}\x1b[0m")
        }));
    }
    lines
}
