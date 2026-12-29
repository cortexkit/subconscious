//! Interprets an inventory without acting on any running app. A failed look
//! is not the same observation as a successful look with no windows.

use super::{entries::App, protocol::Refusal};

pub(super) struct Candidate {
    pub(super) app: App,
    pub(super) supported: bool,
    pub(super) already_connected: bool,
    pub(super) aft: bool,
    pub(super) magic_context: bool,
}

pub(super) struct Selection {
    pub(super) apps: Vec<App>,
    pub(super) waits_for_closed: bool,
    pub(super) moves_data: bool,
    pub(super) old_plugin_stays: bool,
}

pub(super) fn select(candidates: &[Candidate], requested: &[App]) -> Result<Selection, Refusal> {
    let active = candidates.iter().filter(|row| !row.already_connected);
    let mut apps = Vec::new();
    let available = [App::OpenCode, App::Pi];
    for app in available {
        let is_requested = requested.contains(&app);
        let mut rows = active.clone().filter(|row| row.app == app);
        let row = rows.next();
        if rows.next().is_some() {
            return Err(Refusal::new(
                "duplicate_app",
                "CortexKit received more than one profile for an app.",
            ));
        }
        if (is_requested || requested.is_empty()) && row.is_some_and(|row| row.supported) {
            apps.push(app);
        } else if is_requested
            && !candidates
                .iter()
                .any(|row| row.app == app && row.already_connected)
        {
            return Err(Refusal::new(
                "app_unavailable",
                "CortexKit couldn't prepare that app.",
            ));
        }
    }
    let selected = active.clone().filter(|row| apps.contains(&row.app));
    let moves_data = selected.clone().any(|row| row.magic_context);
    let selected_any_old = selected.clone().any(|row| row.aft || row.magic_context);
    let mut other = active.filter(|row| !apps.contains(&row.app));
    if moves_data && other.clone().next().is_some()
        || !apps.is_empty() && other.clone().any(|row| row.magic_context)
    {
        return Err(Refusal::new("apps_move_together", "OpenCode and Pi have to move together when you use Magic Context. Run `ck connect opencode pi`."));
    }
    let old_plugin_stays = other.any(|row| row.aft || row.magic_context);
    Ok(Selection {
        apps,
        waits_for_closed: selected_any_old,
        moves_data,
        old_plugin_stays,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Running {
    Unknown,
    Open,
    Closed,
}

impl Running {
    pub(super) fn observe<T>(rows: Option<&[T]>) -> Self {
        match rows {
            None => Self::Unknown,
            Some([]) => Self::Closed,
            Some(_) => Self::Open,
        }
    }

    pub(super) fn permits(self, waits_for_closed: bool) -> bool {
        match self {
            Self::Unknown => false,
            Self::Open => !waits_for_closed,
            Self::Closed => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_old_plugins_need_no_lease_or_move_but_unknown_is_never_permission() {
        let row = Candidate {
            app: App::Pi,
            supported: true,
            already_connected: false,
            aft: false,
            magic_context: false,
        };
        let new = select(&[row], &[App::Pi]).unwrap();
        assert!(!new.waits_for_closed);
        assert!(!new.moves_data);
        assert!(Running::observe(Some(&[1])).permits(new.waits_for_closed));
        assert!(!Running::observe::<u32>(None).permits(new.waits_for_closed));
        assert!(!Running::observe::<u32>(None).permits(true));
        assert!(Running::observe(Some(&[] as &[u32])).permits(true));
    }

    #[test]
    fn aft_may_move_one_app_but_magic_context_moves_both() {
        let mut candidates = [
            Candidate {
                app: App::OpenCode,
                supported: true,
                already_connected: false,
                aft: true,
                magic_context: false,
            },
            Candidate {
                app: App::Pi,
                supported: true,
                already_connected: false,
                aft: true,
                magic_context: false,
            },
        ];
        let only_pi = select(&candidates, &[App::Pi]).unwrap();
        assert_eq!(only_pi.apps, [App::Pi]);
        assert!(only_pi.waits_for_closed);
        assert!(!only_pi.moves_data);
        assert!(only_pi.old_plugin_stays);
        candidates[0].magic_context = true;
        for app in [App::Pi, App::OpenCode] {
            assert!(
                matches!(select(&candidates, &[app]), Err(error) if error.code == "apps_move_together")
            );
        }
        let both = select(&candidates, &[App::OpenCode, App::Pi]).unwrap();
        assert!(both.moves_data);
        assert!(both.waits_for_closed);
        assert!(!both.old_plugin_stays);
    }
}
