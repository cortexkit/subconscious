use super::{CallError, TerminalFrame};

/// The daemon's view of this connection at the time of the query.
/// Recognition may change after revalidation or a reconnect.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionFacts {
    local: bool,
    operator_app: Option<subc_protocol::peer::OperatorApp>,
    dev_build: Option<subc_control::ConnectionDevBuild>,
    check_incomplete: bool,
}

impl ConnectionFacts {
    fn from_reply(reply: subc_control::ConnectionDescribeReply) -> Self {
        Self {
            local: reply.local,
            operator_app: reply.operator_app,
            dev_build: reply.dev_build,
            check_incomplete: reply.check_incomplete,
        }
    }

    /// Read the answer to `connection.describe`. `None` means that the service
    /// doesn't know the request.
    pub(super) fn from_terminal(terminal: TerminalFrame) -> Result<Option<Self>, CallError> {
        match terminal {
            TerminalFrame::Response { body, .. } => {
                let reply = serde_json::from_slice(&body).map_err(|err| {
                    CallError::invalid_response(format!(
                        "failed to decode connection.describe: {err}"
                    ))
                })?;
                Ok(Some(Self::from_reply(reply)))
            }
            // The client-control dispatcher uses this exact code for unknown ops.
            TerminalFrame::Error { body, .. } if body.code == "unknown_control_op" => Ok(None),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(
                "connection.describe returned StreamEnd",
            )),
        }
    }

    /// Whether this connection arrived on the Unix socket or Windows named pipe.
    pub fn local(&self) -> bool {
        self.local
    }

    /// The operator app currently recognised for this connection. `route.bind`
    /// sends it only to targets that advertise `operator-app/v1`.
    pub fn operator_app(&self) -> Option<&subc_protocol::peer::OperatorApp> {
        self.operator_app.as_ref()
    }

    /// Whether the daemon returned before it finished checking the connection.
    /// Ask again after a short pause rather than treating an unnamed app as unrecognised.
    pub fn check_incomplete(&self) -> bool {
        self.check_incomplete
    }

    /// Advisory development-build diagnostics reported by the daemon, if present.
    /// These diagnostics do not grant trust or establish operator-app identity.
    pub fn dev_build(&self) -> Option<&subc_control::ConnectionDevBuild> {
        self.dev_build.as_ref()
    }
}
