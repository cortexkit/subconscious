//! Connected Devices tells the service which keys may approve on this computer.

use subc_protocol::approver::*;

use crate::{ModuleHandle, ScopeCallError};

impl ModuleHandle {
    /// Whether the service of this connection keeps the list of keys that may approve. The
    /// calls below, `proof` beside a yes, and [`OperatorQuestion::approver_pairing`] and
    /// [`OperatorQuestion::approver_key`] are only for such a service.
    ///
    /// [`OperatorQuestion::approver_pairing`]: crate::OperatorQuestion::approver_pairing
    /// [`OperatorQuestion::approver_key`]: crate::OperatorQuestion::approver_key
    pub fn supports_approver_keys(&self) -> bool {
        self.shared().supports_approver_keys
    }

    /// Whether this service advertised [`READ_OP`] in its hello answer.
    pub fn supports_approver_read(&self) -> bool {
        self.shared().supports_approver_read
    }

    /// Whether a question on the current connection can also start the list anew. See
    /// [`OperatorQuestion::start_approver_list_anew`].
    ///
    /// [`OperatorQuestion::start_approver_list_anew`]: crate::OperatorQuestion::start_approver_list_anew
    pub fn supports_approver_list_start_anew(&self) -> bool {
        self.shared().supports_approver_list_start_anew()
    }

    /// The first of these calls on every registration. See [`TakeOverRequest`].
    pub async fn approver_take_over(
        &self,
        request: TakeOverRequest,
    ) -> Result<TakeOverReply, ScopeCallError> {
        self.approver_call(TAKE_OVER_OP, &request).await
    }

    /// Hand over a key that its device registers at this moment. See [`OfferRequest`].
    pub async fn approver_offer(&self, device: ApproverKey) -> Result<ListedState, ScopeCallError> {
        let reply: OfferReply = self
            .approver_call(OFFER_OP, &OfferRequest::new(device))
            .await?;
        Ok(reply.result)
    }

    /// Take a device or one key away. Returns how many keys went.
    pub async fn approver_end(&self, what: EndWhat) -> Result<u32, ScopeCallError> {
        let reply: EndReply = self.approver_call(END_OP, &EndRequest::new(what)).await?;
        Ok(reply.removed)
    }

    /// Read the current approval list without changing it. Take over first on this registration.
    pub async fn approver_read(&self) -> Result<ReadReply, ScopeCallError> {
        if !self.supports_approver_read() {
            return Err(ScopeCallError::NotSupported { op: READ_OP });
        }
        self.machine_call(&ReadRequest::new()).await
    }

    /// The person has seen the notice with this id.
    pub async fn approver_announced(&self, id: String) -> Result<(), ScopeCallError> {
        let _: AnnouncedRequest = self
            .approver_call(ANNOUNCED_OP, &AnnouncedRequest::new(id))
            .await?;
        Ok(())
    }

    async fn approver_call<T: serde::de::DeserializeOwned>(
        &self,
        op: &'static str,
        request: &impl serde::Serialize,
    ) -> Result<T, ScopeCallError> {
        if !self.supports_approver_keys() {
            return Err(ScopeCallError::NotSupported { op });
        }
        self.machine_call(request).await
    }
}

impl crate::ModuleHandleShared {
    pub(crate) fn supports_approver_list_start_anew(&self) -> bool {
        self.daemon_capabilities
            .iter()
            .any(|capability| capability == LIST_START_ANEW_V1)
    }
}
