//! The Alfonso app in a setup that didn't name it, and what the last page says is
//! still missing.

use std::path::Path;

use subc_core::setup::{
    self,
    left_over::LeftOver,
    presentation::{self, SetupEvent, SetupSession},
    AppOffer, Component, SetupBackend, SetupObserved, SetupRequest,
};

use super::{ask_on_terminal, ck_hub_setup, safety_cli, setup_preflight_error, CkError};

const SIGN_IN: &str = "Nobody is signed in to a CortexKit account here. Your phone and your other computers need one: `ck account login --pair`";
const SIGN_IN_OWN_APPS: &str =
    "Nobody is signed in to a CortexKit account here. To sign in, run `ck account login`.";

pub(super) struct App {
    look: AppOffer,
    declined: bool,
}

impl App {
    /// The use question or flag already answered whether to install Alfonso.
    /// Check the desktop and release before observation so its plan has the app.
    pub(super) fn chosen(backend: &mut SetupBackend, request: &mut SetupRequest) -> Option<Self> {
        let parts = request.installation_parts.as_ref()?;
        let look = if parts.own_apps_only() {
            AppOffer::default()
        } else if parts.chose_alfonso() && !request.first_install {
            backend.app_offer_for(true)
        } else {
            return None;
        };
        if let Some(line) = &look.too_old {
            presentation::emit(SetupEvent::SummaryNote { line: line.clone() });
        }
        request.with_app = look.offer.is_some();
        Some(Self {
            look,
            declined: false,
        })
    }

    pub(super) fn missing_at_opening(&self, request: &SetupRequest) -> Option<LeftOver> {
        missing_at_opening(&self.look, request)
    }

    /// Look for the app at the start of a run whose plan is possible, and offer
    /// it if the person named no parts. The answer goes into `request`, and
    /// `observed` then fits it. The app's own setup stream never asks this.
    pub(super) fn offer(
        session: &SetupSession,
        backend: &mut SetupBackend,
        request: &mut SetupRequest,
        observed: &mut SetupObserved,
        may_ask: bool,
    ) -> Result<Self, CkError> {
        let mut app = Self {
            look: AppOffer::default(),
            declined: false,
        };
        if session.stream().is_some() || request.uninstall {
            return Ok(app);
        }
        app.look = backend.app_offer();
        let may_ask = may_ask && !request.dry_run;
        if !setup::is_bare_setup(request) || !(request.yes || may_ask) {
            return Ok(app);
        }
        if let Some(line) = &app.look.too_old {
            presentation::emit(SetupEvent::SummaryNote { line: line.clone() });
        }
        let Some(bytes) = app.look.offer else {
            return Ok(app);
        };
        request.with_app = request.yes || {
            let open = backend.begin_question().map_err(CkError::Message)?;
            let answer = ask_on_terminal(Some(session), &presentation::app_question(bytes));
            backend
                .end_question(open)
                .map_err(|error| setup_preflight_error(None, error))?;
            // A question that was closed isn't a "No", so the next run asks again.
            app.declined = answer == Some(1);
            answer == Some(0)
        };
        if request.with_app {
            backend
                .observe_chosen_app(observed)
                .map_err(CkError::Message)?;
        }
        Ok(app)
    }

    /// The same look for the list of modules, which never offers the app.
    pub(super) fn look(session: &SetupSession, backend: &mut SetupBackend) -> Self {
        Self {
            look: if session.stream().is_some() {
                AppOffer::default()
            } else {
                backend.app_offer()
            },
            declined: false,
        }
    }

    /// Remember a "No" once this run has done its work. A person who cancels the
    /// plan afterwards has changed nothing.
    pub(super) fn note_answer(&self, backend: &mut SetupBackend) {
        if self.declined {
            backend.note_app_declined();
        }
    }
}

pub(super) fn missing_at_opening(look: &AppOffer, request: &SetupRequest) -> Option<LeftOver> {
    (!look.declined).then(|| missing(look, request)).flatten()
}

fn installs_alfonso(request: &SetupRequest) -> bool {
    request.with_app
        || request
            .optional_components
            .contains(&Component::AlfonsoDesktop)
}

fn missing(look: &AppOffer, request: &SetupRequest) -> Option<LeftOver> {
    (look.installable && !installs_alfonso(request)).then_some(LeftOver::NoAlfonso)
}

/// Whether setup may send the person to Alfonso: it is on this computer, or this run
/// installs it. Otherwise setup names the terminal's way.
pub(super) fn alfonso_is_there(request: &SetupRequest) -> bool {
    installs_alfonso(request) || presentation::alfonso_is_installed()
}

/// What this run has said already.
#[derive(Default)]
pub(super) struct Told {
    /// What became of the safety level.
    pub(super) safety: bool,
    /// How to sign in to the account.
    pub(super) sign_in: bool,
}

/// Say at the end of a finished run what a person may think is there.
pub(super) async fn say_what_is_missing(
    session: &SetupSession,
    connection: Option<&Path>,
    request: &SetupRequest,
    app: &App,
    told: Told,
) {
    if session.stream().is_some() || request.dry_run || request.uninstall {
        return;
    }
    let say = |line: &str| presentation::emit(SetupEvent::SummaryNote { line: line.into() });
    if let Some(item) = missing(&app.look, request) {
        say(&format!(
            "{} To install it, run `ck setup alfonso-desktop`.",
            item.problem()
        ));
    }
    if !told.sign_in && ck_hub_setup::nobody_is_signed_in(connection).await {
        say(if super::installation_use::small(request) {
            SIGN_IN_OWN_APPS
        } else {
            SIGN_IN
        });
    }
    if !told.safety && safety_cli::nobody_was_asked(connection).await {
        say(&format!(
            "{} `ck safety set balanced` sets the recommended level.",
            LeftOver::SafetyLevel.problem()
        ));
    }
}
