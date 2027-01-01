//! Connecting a person's apps to CortexKit.

mod back;
mod back_pages;
mod cleanup;
mod connection;
mod discovery;
mod driver;
mod engine;
pub(crate) mod entries;
mod journal;
mod left_behind;
mod live_settings;
mod machine;
mod pages;
mod preflight;
mod protocol;
mod readout;
mod record;
mod run;
mod selection;
mod service;
mod settings;
mod still_open;
mod switch_files;
mod vault;
mod work;

pub use back::{
    back_summary, before_removal, disconnect, removal_without_apps, BackOptions, BackSummary,
    RemovalHold,
};
pub use cleanup::clean_up;
pub use connection::{Transport, WireFailure};
pub use driver::Search;
pub use engine::MODEL_PAIR_ESTIMATED_BYTES;
pub use entries::App;
pub use left_behind::LeftBehind;
pub use live_settings::legacy_small_model;
pub use pages::{Choice, Event, Presentation, Question, SearchKey};
pub use protocol::{Refusal, RunningKind};
pub(crate) use readout::{doctor, Diagnostic};
pub use readout::{report, status, AppStatus, ReportGroup, Status};
pub use run::{connect, needs_resume, pending_move_notices, Connect, ConnectOptions};
pub use still_open::{still_open, NextPlugin};
pub use work::RunningApp;

pub const NOT_OFFERED: &str = "`ck connect` isn't offered yet.";

fn offered() -> Result<(), Refusal> {
    if super::installation_use::OWN_APPS_OFFERED {
        Ok(())
    } else {
        Err(Refusal::new("connect_not_offered", NOT_OFFERED))
    }
}
