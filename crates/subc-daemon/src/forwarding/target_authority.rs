//! What `route.open` reports about the spawn serving a route: its pin and the
//! reply's `target` key.

use super::{
    AuthorityPair, ClientControlResponse, ForwardingError, RouteOpenReplyExt, RouteOpenTarget,
    RouteOpenTargetKind, RouteTargetPin, TargetAuthority,
};

impl TargetAuthority {
    pub(super) fn pair(&self) -> Option<&AuthorityPair> {
        match self {
            Self::Spawn { pair, .. } => Some(pair),
            Self::Prefix | Self::Unsupervised => None,
        }
    }

    /// The pin naming the serving spawn: its launching daemon's incarnation
    /// and its spawn number, the same pair the catalog reports for it.
    pub(super) fn pin(&self) -> Option<RouteTargetPin> {
        match self {
            Self::Spawn {
                incarnation, pair, ..
            } => Some(RouteTargetPin {
                incarnation: incarnation.clone(),
                spawn: pair.key.spawn,
            }),
            Self::Prefix | Self::Unsupervised => None,
        }
    }

    /// The `target` key of the `route.open` reply. The approved set is the
    /// serving spawn record's value; the mark is the one published for it.
    /// A spawn reports its own launching incarnation; `daemon_incarnation`
    /// fills in for targets with no spawn behind them.
    fn reply_target(&self, daemon_incarnation: &str) -> Result<RouteOpenTarget, ForwardingError> {
        let incarnation = match self {
            Self::Spawn { incarnation, .. } => incarnation.as_str(),
            Self::Prefix | Self::Unsupervised => daemon_incarnation,
        };
        let (kind, spawn, epoch, first_party, approved, effective) = match self {
            Self::Prefix => (RouteOpenTargetKind::Prefix, None, None, false, None, None),
            Self::Unsupervised => (
                RouteOpenTargetKind::Unsupervised,
                None,
                None,
                false,
                None,
                None,
            ),
            Self::Spawn {
                pair,
                approved_digest,
                effective_digest,
                first_party,
                ..
            } => (
                RouteOpenTargetKind::Spawn,
                Some(pair.key.spawn),
                Some(pair.epoch),
                *first_party,
                Some(approved_digest.clone()),
                effective_digest.clone(),
            ),
        };
        RouteOpenTarget::new(incarnation, kind, spawn, epoch, first_party, approved)
            .map(|target| target.with_effective_declarations_digest(effective))
            .map_err(|err| ForwardingError::RouteOpenBuild(err.to_string()))
    }
}

/// Serialize a successful `route.open` reply with its `target` key.
pub(super) fn route_open_reply_body(
    reply: &ClientControlResponse,
    target: &TargetAuthority,
    incarnation: &str,
) -> Result<Vec<u8>, ForwardingError> {
    let build = |err: serde_json::Error| ForwardingError::RouteOpenBuild(err.to_string());
    let mut body = serde_json::to_value(reply).map_err(build)?;
    RouteOpenReplyExt::new()
        .with_target(Some(target.reply_target(incarnation)?))
        .write_to(&mut body)
        .map_err(build)?;
    serde_json::to_vec(&body).map_err(build)
}
