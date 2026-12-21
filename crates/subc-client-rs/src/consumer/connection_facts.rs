/// The daemon's view of this connection at the time of the query.
/// Recognition may change after revalidation or a reconnect.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionFacts {
    local: bool,
    operator_app: Option<subc_protocol::peer::OperatorApp>,
    dev_build: Option<subc_control::ConnectionDevBuild>,
}

impl ConnectionFacts {
    pub(super) fn from_reply(reply: subc_control::ConnectionDescribeReply) -> Self {
        Self {
            local: reply.local,
            operator_app: reply.operator_app,
            dev_build: reply.dev_build,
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

    /// Advisory development-build diagnostics reported by the daemon, if present.
    /// These diagnostics do not grant trust or establish operator-app identity.
    pub fn dev_build(&self) -> Option<&subc_control::ConnectionDevBuild> {
        self.dev_build.as_ref()
    }
}
