//! Managed installation, upgrade execution and shared operator-facing text.

#![forbid(unsafe_code)]

mod apart;
#[doc(hidden)]
pub mod causes;
#[doc(hidden)]
pub mod cli_output;
mod config_plan_text;

pub mod doctor;
#[doc(hidden)]
pub mod machine;
#[doc(hidden)]
pub mod mcp_apps;
#[doc(hidden)]
pub mod prompt_words;
mod refusal_text;
pub mod restore;
#[doc(hidden)]
pub mod secret;
pub mod setup;
#[doc(hidden)]
pub use refusal_text::refusal_text;

#[doc(hidden)]
pub mod stack;
#[doc(hidden)]
pub mod terminal_text;

#[doc(hidden)]
pub mod window;
