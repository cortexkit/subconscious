//! Standalone channel-0 operations; they are not part of either request enum.

use serde::de::{IgnoredAny, MapAccess, Visitor};
use subc_control::ops;

use super::{
    advertised_ops::SETUP_OPS, control_error_frame, ControlHandler, Frame, RouteCtx, RouterError,
};

#[cfg(any(test, target_os = "macos"))]
mod service;
#[cfg(any(test, target_os = "macos"))]
pub(super) use service::Service;

#[derive(Clone, Copy)]
enum SetupOp {
    Show,
    Withdraw,
    Inventory,
    Resolve,
    Watch,
}

impl SetupOp {
    fn from_wire(op: &str) -> Option<Self> {
        Some(match op {
            ops::PERMISSION_SETUP_SHOW => Self::Show,
            ops::PERMISSION_SETUP_WITHDRAW => Self::Withdraw,
            ops::PERMISSION_SETUP_INVENTORY => Self::Inventory,
            ops::PERMISSION_SETUP_RESOLVE => Self::Resolve,
            ops::PERMISSION_SETUP_WATCH => Self::Watch,
            _ => return None,
        })
    }
}

impl ControlHandler {
    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn close_setup_connection(&self, connection: crate::ConnectionId) {
        if let Some(setup) = &self.setup {
            setup.disconnected(connection);
        }
    }

    pub(super) fn dispatch_setup(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        probed_op: Option<&str>,
    ) -> Option<Result<Vec<Frame>, RouterError>> {
        use subc_protocol::FrameType;

        #[cfg(not(any(test, target_os = "macos")))]
        let _ = ctx;
        #[cfg(any(test, target_os = "macos"))]
        if frame.header.ty == FrameType::Cancel
            && self
                .setup
                .as_ref()
                .is_some_and(|setup| setup.cancel(ctx.connection_id, frame.header.corr))
        {
            return Some(Ok(Vec::new()));
        }
        if frame.header.ty != FrameType::Request {
            return None;
        }
        let op = match probed_op {
            Some(op) => SetupOp::from_wire(op)?,
            // The ordinary probe rejects a repeated `op` before dispatch. Look
            // for any setup tag without accepting it as a valid request body.
            None => malformed_setup_op(&frame.body)?,
        };
        #[cfg(any(test, target_os = "macos"))]
        if let Some(setup) = &self.setup {
            return Some(self.dispatch_setup_enabled(setup, ctx, frame, op));
        }
        let _ = op;
        Some(setup_error(frame, "unknown_control_op").map(|frame| vec![frame]))
    }
}

fn malformed_setup_op(body: &[u8]) -> Option<SetupOp> {
    struct Probe;

    impl<'de> Visitor<'de> for Probe {
        type Value = Option<SetupOp>;

        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("a setup operation object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut found = None;
            while let Some(key) = map.next_key::<String>()? {
                if key == "op" {
                    let value = map.next_value::<&serde_json::value::RawValue>()?;
                    if let Ok(tag) = serde_json::from_str::<String>(value.get()) {
                        if SETUP_OPS.contains(&tag.as_str()) {
                            found = SetupOp::from_wire(&tag);
                        }
                    }
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found)
        }
    }

    use serde::Deserializer;
    serde_json::Deserializer::from_slice(body)
        .deserialize_map(Probe)
        .ok()
        .flatten()
}

fn setup_error(frame: &Frame, code: &'static str) -> Result<Frame, RouterError> {
    let message = match code {
        "not_authorized" => "This connection is not authorized for permission setup.",
        "busy" => "Permission setup is busy.",
        "invalid_params" => "Invalid permission setup parameters.",
        "desktop_unavailable" => "No trusted Desktop is watching for permission setup requests.",
        "target_changed" => "The permission setup target changed.",
        "installation_unverified" => "The permission setup installation could not be verified.",
        _ => "Unsupported channel-0 operation.",
    };
    control_error_frame(frame, code, message)
}
