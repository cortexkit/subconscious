//! Fleet-wide settings: setting records signed by a person's device, applied
//! as a `fleet` layer under each module's own user settings.
//!
//! - [`subject`]: marked pointers and the values records carry.
//! - [`records`]: verifying a delivered record against the delivered device keys.
//! - [`decide`]: which record holds each subject, and every record's answer.
//! - [`layers`]: a module's fleet document and the views that carry it.
//! - [`plan`]: the unsigned record `config.plan` returns for a fleet edit.
//!
//! The runtime side (store publication, generations and delivery to modules)
//! lives in `runtime_fleet.rs`.

pub(crate) mod decide;
pub(crate) mod layers;
pub(crate) mod plan;
pub(crate) mod records;
pub(crate) mod subject;

pub use layers::FleetLayers;

/// The settings layer name that selects a fleet edit.
pub(crate) const FLEET_LAYER: &str = subc_control::config::FLEET_LAYER;

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
