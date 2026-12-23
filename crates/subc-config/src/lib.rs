//! Shared config-gate contract. Modules own merge and full JSON Schema/cross-field review;
//! the daemon uses the same policy checks before asking a module to review a proposal.
//!
//! See the crate README for the number, digest, credential and schema contracts.

mod canonical;
mod layer_parse;
mod plan_member;
mod records;
mod schema;
mod settings_coverage;

pub use canonical::*;
pub use layer_parse::{parse_layer, LayerParseError};
pub use plan_member::{plan_member, PlanMember};
pub use records::*;
pub use schema::*;
pub use settings_coverage::{settings_coverage, SettingsCoverage, SettingsCoverageError};
