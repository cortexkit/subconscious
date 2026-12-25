//! The two sets of characters the app can draw with.
//!
//! The older Windows console (`conhost.exe`, the only one on Windows 10) draws
//! a box with a question mark for a character its font doesn't have; it never
//! takes the character from another font. Its usual font, Consolas, has every
//! character of WGL4, Microsoft's list of about 650 characters that a Windows
//! font for European languages should have. So for that console every character
//! outside that list gets a replacement from it. Every other terminal shows the
//! characters as the screens name them.
//!
//! Screens don't ask which set is in use. They name the usual character, and
//! [`crate::draw`] replaces it both when it measures and when it draws, so a
//! replacement that takes more columns (`⏎` becomes `Enter`) still lines up.

use std::borrow::Cow;
use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::OnceLock;

/// Which characters the terminal can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyphs {
    /// Every character as the screens name it.
    Full,
    /// Only characters that Consolas has.
    Plain,
}

/// The replacement for a character that the older Windows console can't show,
/// or `None` for one that is drawn as it is.
///
/// Characters that tell states apart must stay different from each other here:
/// `●`, `○` and `▲` are in WGL4 and stand for themselves, so nothing may be
/// replaced by them.
pub fn plain(ch: char) -> Option<&'static str> {
    Some(match ch {
        '⏎' => "Enter",
        '✓' => "√",
        '✕' | '✗' => "×",
        '◐' => "»",
        '◉' => "■",
        '◌' => "◊",
        '◆' => "♦",
        '⚠' => "!",
        '✦' => "*",
        '↻' => "↔",
        '↳' => "└",
        '▸' | '❯' => "►",
        '▾' => "▼",
        // The only use is a setup part that can't be left out.
        '🔒' => "(always installed)",
        '╭' => "┌",
        '╮' => "┐",
        '╰' => "└",
        '╯' => "┘",
        '━' => "═",
        // The text cursor.
        '▏' => "│",
        // The partial cell of a gauge, to the nearest half that still shows.
        '▎' | '▍' | '▋' => "▌",
        '▊' | '▉' => "█",
        // The steps of a sparkline.
        '▁' | '▂' => "_",
        '▃' | '▅' => "▄",
        '▆' | '▇' => "█",
        // The spinner's frames in their order: each differs from the one before.
        '⠋' | '⠼' | '⠇' => "|",
        '⠙' | '⠴' | '⠏' => "/",
        '⠹' | '⠦' => "-",
        '⠸' | '⠧' => "\\",
        _ => return None,
    })
}

/// The set for a terminal, from the environment it gave this process.
///
/// Only Windows has a console that needs the plain set. Windows Terminal says
/// it is there with `WT_SESSION`, other terminals with `TERM_PROGRAM` or a
/// `TERM`. `dumb` promises nothing, and `cygwin` is the name that Unix tools
/// on Windows give to the older console itself.
pub fn choose(
    windows: bool,
    wt_session: Option<&str>,
    term_program: Option<&str>,
    term: Option<&str>,
) -> Glyphs {
    let says = |value: Option<&str>| value.is_some_and(|v| !v.trim().is_empty());
    let capable_term = says(term)
        && !term.is_some_and(|t| {
            let t = t.trim();
            t.eq_ignore_ascii_case("dumb") || t.eq_ignore_ascii_case("cygwin")
        });
    if !windows || says(wt_session) || says(term_program) || capable_term {
        Glyphs::Full
    } else {
        Glyphs::Plain
    }
}

static CHOSEN: OnceLock<Glyphs> = OnceLock::new();

thread_local! {
    static OVERRIDE: Cell<Option<Glyphs>> = const { Cell::new(None) };
}

/// Chooses the set for the terminal this process writes to. Call it when the
/// process starts to draw on a terminal; the first call decides, and until
/// then the full set is in use, so output to a file or a pipe never changes.
pub fn choose_for_terminal() -> Glyphs {
    *CHOSEN.get_or_init(|| {
        let var = |name| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
        choose(
            cfg!(windows),
            var("WT_SESSION").as_deref(),
            var("TERM_PROGRAM").as_deref(),
            var("TERM").as_deref(),
        )
    })
}

/// The set in use.
pub fn current() -> Glyphs {
    OVERRIDE
        .get()
        .or_else(|| CHOSEN.get().copied())
        .unwrap_or(Glyphs::Full)
}

/// Uses `glyphs` on this thread until the returned value is dropped, so a test
/// can draw with either set beside other tests.
#[must_use = "the set is in use only while this value lives"]
pub fn use_on_this_thread(glyphs: Glyphs) -> OnThisThread {
    OnThisThread {
        before: OVERRIDE.replace(Some(glyphs)),
        _this_thread: PhantomData,
    }
}

/// See [`use_on_this_thread`].
pub struct OnThisThread {
    before: Option<Glyphs>,
    // Dropping it on another thread would change that thread's set.
    _this_thread: PhantomData<*const ()>,
}

impl Drop for OnThisThread {
    fn drop(&mut self) {
        OVERRIDE.set(self.before);
    }
}

/// What the set in use draws instead of `ch`, or `None` for `ch` itself.
pub(crate) fn replacement(ch: char) -> Option<&'static str> {
    // Nothing in ASCII is ever replaced, and most text is ASCII.
    if ch.is_ascii() || current() == Glyphs::Full {
        return None;
    }
    plain(ch)
}

/// `text` as the set in use draws it, for lines that are printed rather than
/// drawn on a [`crate::draw::Canvas`].
pub fn text(text: &str) -> Cow<'_, str> {
    if !text.chars().any(|ch| replacement(ch).is_some()) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match replacement(ch) {
            Some(instead) => out.push_str(instead),
            None => out.push(ch),
        }
    }
    Cow::Owned(out)
}
