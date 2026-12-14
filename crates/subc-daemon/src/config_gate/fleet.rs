//! Fleet-wide settings: setting records signed by a person's device, applied
//! as a `fleet` layer under each module's own user settings. Each marked
//! setting takes the fleet value or this computer's own values as one unit,
//! never a mix (subc-config merges it that way).
//!
//! - [`binding`]: the fleet records a settings plan was made against.
//! - [`subject`]: marked pointers and the values records carry.
//! - [`records`]: verifying a delivered record against the delivered device keys.
//! - [`decide`]: which record holds each subject, and every record's answer.
//! - [`settle`]: settling one subject's held, pending and delivered records.
//! - [`layers`]: a module's fleet document and the views that carry it.
//! - [`plan`]: the unsigned record `config.plan` returns for a fleet edit.
//!
//! The runtime side (store publication, generations and delivery to modules)
//! lives in `runtime_fleet.rs`.

pub(crate) mod binding;
pub(crate) mod decide;
pub(crate) mod layers;
pub(crate) mod plan;
pub(crate) mod records;
mod settle;
pub(crate) mod subject;

pub use layers::FleetLayers;

/// The settings layer name that selects a fleet edit.
pub(crate) const FLEET_LAYER: &str = subc_control::config::FLEET_LAYER;

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
