//! The leaf user grant a hub-issued JWT carries, from `cortexkit-bus-naming`.

use std::collections::BTreeSet;

use cortexkit_bus_naming::federation::{leaf_user_grant, BoxId, HubName};

use crate::grants::permission_digest;

/// Include the previous names only while that box's streams are draining on this hub.
pub fn leaf_permissions(
    box_id: &BoxId,
    hub: &HubName,
    draining: &[HubName],
) -> (Vec<String>, Vec<String>) {
    let grant = leaf_user_grant(box_id, hub);
    let mut publish = grant.publish;
    for name in draining {
        for subject in leaf_user_grant(box_id, name).publish {
            if !publish.contains(&subject) {
                publish.push(subject);
            }
        }
    }
    (publish, grant.subscribe)
}

/// The digest of the grant `leaf_permissions` gives, equal to the one the leaf computer
/// derives from a JWT carrying it. A leaf grant has no deny lists.
pub fn leaf_grant_digest(box_id: &BoxId, hub: &HubName, draining: &[HubName]) -> String {
    let (publish, subscribe) = leaf_permissions(box_id, hub, draining);
    let none = BTreeSet::new();
    permission_digest(
        &publish.into_iter().collect(),
        &subscribe.into_iter().collect(),
        &none,
        &none,
    )
}
