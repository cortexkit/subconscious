use tokio::time::Instant;

use subc_protocol::session::TrustKeysGet;

use crate::{
    consumer::{SubcConsumer, TerminalFrame},
    trust_keys::{read_reply, TrustKeysError, TrustKeysReply, REFRESH_TIMEOUT},
};

impl SubcConsumer {
    /// Read the daemon's stored list of CortexKit signing keys, or have the
    /// daemon refresh it first. Verify the envelope before you use its keys: the
    /// daemon only delivers it.
    ///
    /// Any program may read the stored list. The daemon refreshes it only for
    /// the desktop app and refuses everyone else with
    /// `operator_carrier_required`. A refresh can take 45 seconds; it doesn't
    /// hold up other calls.
    ///
    /// [`TrustKeysError::Unsupported`] means that the daemon doesn't know the
    /// operation. Released daemons don't serve it yet.
    pub async fn trust_keys_get(&self, refresh: bool) -> Result<TrustKeysReply, TrustKeysError> {
        let body =
            serde_json::to_vec(&TrustKeysGet::new(refresh)).map_err(TrustKeysError::malformed)?;
        let limit = if refresh {
            REFRESH_TIMEOUT
        } else {
            self.shared.opts.call_timeout
        };
        let deadline = Instant::now() + limit;
        match self.shared.control_call(body, deadline).await {
            Ok(TerminalFrame::Response { body, .. }) => read_reply(&body, refresh),
            Ok(TerminalFrame::Error { body, .. }) if body.code == "unknown_control_op" => {
                Err(TrustKeysError::Unsupported)
            }
            Ok(TerminalFrame::Error { body, .. }) => Err(TrustKeysError::Refused(Box::new(body))),
            Ok(TerminalFrame::StreamEnd) => Err(TrustKeysError::Protocol(
                "trust.keys_get returned StreamEnd".into(),
            )),
            Err(_) if Instant::now() >= deadline => Err(TrustKeysError::Timeout),
            Err(_) => Err(TrustKeysError::ConnectionClosed),
        }
    }
}

#[cfg(test)]
mod tests;
