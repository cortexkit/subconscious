//! The screen shown instead of an error when the daemon isn't running.

use crate::draw::{footer, pad_right, trunc, Canvas};
use crate::model::{DaemonDown, ServiceStatus};
use crate::theme::{Bg, Fg, St};

use super::{View, UNKNOWN};

pub fn draw(c: &mut Canvas, v: &View, d: &DaemonDown) {
    if d.service == ServiceStatus::NotInstalled {
        draw_setup(c, v);
        return;
    }
    header(c, v, "service not running");

    let (service, button, shortcut, extra_width) = match &d.service {
        ServiceStatus::NotInstalled => unreachable!(),
        ServiceStatus::NotLoaded => (
            "installed, not loaded",
            " ⏎  Repair with setup ",
            "repair",
            9,
        ),
        ServiceStatus::Other(summary) => (summary.as_str(), " ⏎  Start it ", "start", 0),
    };

    // The message is an 18-row block centered between the top bar and the
    // footer.
    let top = ((c.h - 2 - 18) / 2).max(2);
    c.center(0, c.w, top, "○", St::D.bold());
    c.center(
        0,
        c.w,
        top + 2,
        "The CortexKit service isn't running",
        St::B,
    );
    c.center(
        0,
        c.w,
        top + 4,
        "Nothing is supervising your modules right now, so Fonsos can't reach",
        St::D,
    );
    c.center(0, c.w, top + 5, "AFT, Magic Context or the vault.", St::D);

    let x = ((c.w - 44) / 2).max(0);
    let when = match d.stopped_at {
        Some(t) => format!("{} {}", v.day_word(t), v.civil(t).hms()),
        None => UNKNOWN.to_string(),
    };
    let stopped = if d.stopped_by.is_empty() {
        when
    } else {
        format!("{when} · {}", d.stopped_by)
    };
    let rows = [
        ("Stopped", stopped.as_str(), St::NONE),
        ("Last line", d.last_line.as_str(), St::F),
        ("Service", service, St::NONE),
    ];
    for (i, (k, val, st)) in rows.iter().enumerate() {
        let y = top + 8 + i as i32;
        c.put(x, y, &pad_right(k, 12), St::D);
        c.put(x + 12, y, val, *st);
    }

    let by = top + 13;
    c.put(x, by, button, St::fg(Fg::OnAcc).on(Bg::Acc).bold());
    c.put(
        x + 16 + extra_width,
        by,
        " l  Show the log ",
        St::bg(Bg::Key),
    );
    c.put(x + 36 + extra_width, by, " q  Quit ", St::bg(Bg::Key));
    if let Some(note) = &d.note {
        c.center(
            0,
            c.w,
            top + 15,
            &trunc(note, (c.w - 4).max(0) as usize),
            St::D,
        );
    }
    c.center(
        0,
        c.w,
        top + 17,
        "ck reconnects by itself as soon as the service is back.",
        St::F,
    );

    c.hline(0, c.h - 2, c.w);
    footer(
        c,
        &[("⏎", shortcut), ("l", "log"), ("q", "quit")],
        "",
        St::D,
    );
}

fn header(c: &mut Canvas, v: &View, status: &str) {
    c.put(1, 0, "◆", St::A.bold());
    c.put(3, 0, "CortexKit", St::B);
    c.right(c.w - 1, 0, &v.clock(), St::D);
    c.right(c.w - 8, 0, status, St::W);
    c.hline(0, 1, c.w);
}

fn draw_setup(c: &mut Canvas, v: &View) {
    header(c, v, "setup needed");
    let top = ((c.h - 2 - 9) / 2).max(2);
    c.center(0, c.w, top, "○", St::D.bold());
    c.center(
        0,
        c.w,
        top + 2,
        "CortexKit isn't set up on this computer yet",
        St::B,
    );
    c.center(
        0,
        c.w,
        top + 4,
        "Setup shows you the whole plan and asks before changing anything.",
        St::D,
    );

    let x = ((c.w - 27) / 2).max(0);
    c.put(
        x,
        top + 7,
        " ⏎  Set up now ",
        St::fg(Fg::OnAcc).on(Bg::Acc).bold(),
    );
    c.put(x + 18, top + 7, " q  Quit ", St::bg(Bg::Key));
    c.hline(0, c.h - 2, c.w);
    footer(c, &[("⏎", "set up"), ("q", "quit")], "", St::D);
}
