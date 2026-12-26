use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::model::LogLine;

use super::{first_shown, matches, rows, visible, Layout, LogState};

impl LogState {
    /// Keys common to the module and service logs. Leaving the view and
    /// switching modules are handled by the app that opened it.
    pub(crate) fn key(
        &mut self,
        key: KeyEvent,
        lines: &[LogLine],
        size: (u16, u16),
        full: &mut bool,
    ) -> Option<bool> {
        if self.typing {
            match key.code {
                KeyCode::Esc => {
                    self.typing = false;
                    self.query.clear();
                }
                KeyCode::Enter => self.typing = false,
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.query.push(ch);
                }
                _ => return Some(false),
            }
            return Some(true);
        }

        let w = i32::from(size.0);
        let page = rows(i32::from(size.1));
        match key.code {
            KeyCode::Esc if !self.query.is_empty() => self.query.clear(),
            KeyCode::Char('/') => {
                self.typing = true;
                self.query.clear();
            }
            KeyCode::Char('f') => {
                self.paused = !self.paused;
                if !self.paused {
                    self.reset_scroll();
                }
            }
            KeyCode::Tab => {
                self.levels = self.levels.next();
                self.reset_scroll();
            }
            KeyCode::Char('w') => {
                if self.paused {
                    let lines = visible(lines, self);
                    let old = Layout::new(&lines, w, *full);
                    let top = first_shown(old.len(), page, *self.scroll_for(*full));
                    let new = Layout::new(&lines, w, !*full);
                    // Re-anchor on the logical line, not the old row number.
                    *self.scroll_for(!*full) =
                        first_shown(new.len(), page, new.row_at(old.line_at(top), 0));
                } else {
                    self.reset_scroll();
                }
                *full = !*full;
            }
            KeyCode::Char('n') => {
                let lines = visible(lines, self);
                let layout = Layout::new(&lines, w, *full);
                let first = first_shown(layout.len(), page, *self.scroll_for(*full));
                let mut hits = matches(&lines, &self.query).into_iter().map(|line| {
                    let byte = lines[line].message.find(&self.query).unwrap_or(0);
                    layout.row_at(line, byte)
                });
                let Some(head) = hits.next() else {
                    return Some(false);
                };
                let next = if head > first {
                    head
                } else {
                    hits.find(|&row| row > first).unwrap_or(head)
                };
                self.paused = true;
                *self.scroll_for(*full) = first_shown(layout.len(), page, next);
            }
            code @ (KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Char('k' | 'j' | 'g')) => {
                let lines = visible(lines, self);
                let end = Layout::new(&lines, w, *full).len().saturating_sub(page);
                let older = !matches!(code, KeyCode::Down | KeyCode::PageDown | KeyCode::Char('j'));
                self.paused |= older;
                let step = match code {
                    KeyCode::Char('g') => end,
                    KeyCode::PageUp | KeyCode::PageDown => page,
                    _ => 1,
                };
                let scroll = self.scroll_for(*full);
                *scroll = if older {
                    scroll.saturating_add(step).min(end)
                } else {
                    (*scroll).min(end).saturating_sub(step)
                };
            }
            KeyCode::Char('G') => {
                self.paused = false;
                self.reset_scroll();
            }
            _ => return None,
        }
        Some(true)
    }
}
