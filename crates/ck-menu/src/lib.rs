//! The CortexKit menu model, sibling `ck` commands and per-user lifecycle controls.
//! The menu itself never connects to the daemon.

pub mod app;
pub mod commands;
pub mod control;
pub mod instance;
pub mod login_entry;
pub mod model;
mod outcome;
pub mod paths;
pub mod refresh;
mod state_file;
pub mod updates;
