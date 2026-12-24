//! A refused route.open: what the caller learns of it, and which of several
//! refusals says most.

use super::*;

/// The answer to a refused route.open.
#[derive(Debug, Clone)]
pub(super) struct OpenRefusal {
    pub(super) body: ErrorBody,
    /// Whether the daemon wrote it itself, or passed on the module's answer.
    /// None when this daemon doesn't say so reliably.
    pub(super) by_service: Option<bool>,
}

/// A route.open the daemon refused, kept typed inside [`CallError::NotSent`]
/// so the refusal's code and `detail` survive. Read it through
/// [`CallError::route_open_refusal`].
#[derive(Debug, Clone)]
pub(super) struct RouteOpenRefused {
    pub(super) target: String,
    pub(super) refusal: OpenRefusal,
    /// The last refusal of a retry loop, when it is not `body`: kept so the
    /// message still says what the daemon answered most recently.
    pub(super) most_recent: Option<ErrorBody>,
}

impl fmt::Display for RouteOpenRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "route.open failed for target {}: {}",
            self.target,
            DescribeRefusal(&self.refusal.body)
        )?;
        if let Some(most_recent) = &self.most_recent {
            write!(
                f,
                "; the most recent refusal was {}",
                DescribeRefusal(most_recent)
            )?;
        }
        Ok(())
    }
}

impl Error for RouteOpenRefused {}

/// A refusal as `code (reason r) (message)`, the reason read from
/// `detail.reason` and omitted when the daemon sent none.
struct DescribeRefusal<'a>(&'a ErrorBody);

impl fmt::Display for DescribeRefusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.code)?;
        if let Some(reason) = refusal_reason(self.0) {
            write!(f, " (reason {reason})")?;
        }
        write!(f, " ({})", self.0.message)
    }
}

fn refusal_reason(body: &ErrorBody) -> Option<&str> {
    body.detail.as_ref()?.get("reason")?.as_str()
}

/// The daemon's reasons for refusing a route.open because too many binds are
/// already in flight, on the consumer's connection or towards the target module
/// (`crates/subc-daemon/src/control/route_open.rs`, `route_open_capacity_refusal`
/// and `route_open_target_capacity_refusal`). Both are sent as `target_unavailable`.
const ADMISSION_PRESSURE_REASONS: [&str; 2] = ["open_admission_full", "target_binds_full"];
/// Markers in the messages of those same admission-pressure refusals. The
/// daemon currently logs the reason but leaves it out of the refusal's detail,
/// so the message is the only way to recognise them.
const ADMISSION_PRESSURE_MESSAGES: [&str; 2] =
    ["route.open binds in flight", "route.bind relays in flight"];

/// How much a route.open refusal says about why the target was unreachable,
/// highest first: the module was changing state (reloading or warming); a
/// delegation was not registered; admission pressure; anything else.
fn route_open_refusal_rank(body: &ErrorBody) -> u8 {
    if body.code == error_codes::MODULE_RELOADING || body.code == error_codes::MODULE_WARMING {
        return 3;
    }
    let reason = refusal_reason(body);
    if body.code == "delegation_not_registered" || reason == Some("delegation_not_registered") {
        return 2;
    }
    if body.code == error_codes::TARGET_UNAVAILABLE {
        let admission_pressure = match reason {
            Some(reason) => ADMISSION_PRESSURE_REASONS.contains(&reason),
            None => ADMISSION_PRESSURE_MESSAGES
                .iter()
                .any(|marker| body.message.contains(marker)),
        };
        if admission_pressure {
            return 1;
        }
    }
    0
}

/// The route.open refusals one retry loop has seen. When the deadline runs out,
/// the error is built from the best-ranked one: after a module restart the most
/// recent refusal is often admission pressure ("8 binds in flight"), which
/// points a reader at the consumer's concurrency when the module was simply down.
#[derive(Default)]
pub(super) struct RouteOpenRefusals {
    best: Option<OpenRefusal>,
    /// Set only while the latest refusal ranked below `best`.
    pub(super) most_recent: Option<ErrorBody>,
}

impl RouteOpenRefusals {
    pub(super) fn record(&mut self, refusal: OpenRefusal) {
        // At equal rank the newer refusal wins: it describes the target's latest state.
        let outranks = self.best.as_ref().is_none_or(|best| {
            route_open_refusal_rank(&refusal.body) >= route_open_refusal_rank(&best.body)
        });
        if outranks {
            self.best = Some(refusal);
            self.most_recent = None;
        } else {
            self.most_recent = Some(refusal.body);
        }
    }

    pub(super) fn into_error(self, target: String) -> Option<CallError> {
        let refusal = self.best?;
        Some(CallError::from_route_open_refusal(RouteOpenRefused {
            target,
            refusal,
            most_recent: self.most_recent,
        }))
    }
}
