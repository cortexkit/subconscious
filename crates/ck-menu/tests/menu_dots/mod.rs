//! A menu with a module for each dot, and what its rows must show natively.

use std::time::Duration;

use ck_menu::model::{
    build_menu, LoginStart, ManagerState, MenuInput, MenuItem, ModuleList, ModuleRow, StackStatus,
    StatusRead, StatusSource, UpdateState,
};

pub struct Row {
    pub name: &'static str,
    pub line: &'static str,
    /// The state and health that `ck` reports.
    wire: (&'static str, &'static str),
    /// For screen readers.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub word: &'static str,
    ink: [u8; 3],
    /// Whether the dot is filled left of its center, at the center and right of it.
    filled: [bool; 3],
}

pub const ROWS: [Row; 4] = [
    Row {
        name: "Bits & Pieces",
        line: "Running",
        wire: ("running", "ok"),
        word: "Running",
        ink: [31, 157, 69],
        filled: [true, true, true],
    },
    Row {
        name: "Broken",
        line: "Needs attention",
        wire: ("failed", "ok"),
        word: "Not working",
        ink: [229, 53, 43],
        filled: [true, false, true],
    },
    Row {
        name: "Degraded",
        line: "Needs attention",
        wire: ("running", "degraded"),
        word: "Has a problem",
        ink: [245, 185, 0],
        filled: [true, true, false],
    },
    Row {
        name: "Off",
        line: "Stopped",
        wire: ("disabled", "ok"),
        word: "Stopped",
        ink: [138, 138, 138],
        filled: [false, false, false],
    },
];

pub fn items() -> Vec<MenuItem> {
    let rows = ROWS.map(|row| ModuleRow {
        id: row.name.into(),
        display_name: None,
        state: row.wire.0.into(),
        enabled: true,
        configured_enabled: None,
        health: row.wire.1.into(),
    });
    build_menu(MenuInput {
        status: StatusRead::Current {
            status: &StackStatus {
                source: StatusSource::Daemon,
                manager: ManagerState::Running,
                login_start: LoginStart::On,
                stopped_by_person: Some(false),
                lasting_stop_supported: true,
            },
            daemon_unreachable_for: Duration::ZERO,
        },
        modules: ModuleList::Current(&rows),
        update: UpdateState::UpToDate,
        pending: None,
        login_entry_present: false,
    })
    .items
}

impl Row {
    /// Checks the shape and color of a square RGBA picture, top row first.
    pub fn check_picture(&self, rgba: &[u8], scale: usize) {
        let (pixels, []) = rgba.as_chunks::<4>() else {
            panic!("incomplete RGBA pixel");
        };
        let side = pixels.len().isqrt();
        // The pixel at a place in points from the center.
        let at = |x: f64, y: f64| {
            let index = |place: f64| ((place * scale as f64) + side as f64 / 2.0) as usize;
            pixels[index(y) * side + index(x)]
        };
        let name = self.name;
        for (x, filled) in [-2.5, -0.5, 2.5].into_iter().zip(self.filled) {
            let alpha = if filled { 255 } else { 0 };
            assert_eq!(at(x, -0.5)[3], alpha, "{name} at {x}");
        }
        // The dot is ten points wide, on a clear ground.
        for (x, y) in [(-4.5, -0.5), (4.5, -0.5), (-0.5, -4.5), (-0.5, 4.5)] {
            assert!(at(x, y)[3] > 200, "{name} at {x}, {y}");
        }
        for (x, y) in [(-5.5, -0.5), (5.5, -0.5), (-0.5, -5.5), (-0.5, 5.5)] {
            assert_eq!(at(x, y)[3], 0, "{name} at {x}, {y}");
        }
        let inked = at(if self.filled[0] { -2.5 } else { -4.5 }, -0.5);
        for (seen, ink) in inked.into_iter().zip(self.ink) {
            assert!(seen.abs_diff(ink) <= 4, "{name}: {inked:?}");
        }
    }
}
