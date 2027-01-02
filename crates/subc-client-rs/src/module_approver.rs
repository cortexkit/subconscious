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
        self.shared().supports_list_change(LIST_START_ANEW_V1)
    }

    /// Whether a question on the current connection can also let the computer or phone that
    /// adds this one approve what it asks for. See [`OperatorQuestion::place_adder`].
    ///
    /// [`OperatorQuestion::place_adder`]: crate::OperatorQuestion::place_adder
    pub fn supports_approver_list_place_adder(&self) -> bool {
        self.shared().supports_list_change(LIST_PLACE_ADDER_V1)
    }

    /// Whether this service advertised [`PLACE_OP`] in its hello answer.
    pub fn supports_approver_place(&self) -> bool {
        self.shared().supports_approver_place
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
        self.offer(OfferRequest::new(device)).await
    }

    /// Like [`Self::approver_offer`] for the key of an app, with the static public key of the
    /// computer that vouches for it. See [`OfferRequest::added_by`]. An older service
    /// ignores that, so the key waits there.
    pub async fn approver_offer_added_by(
        &self,
        device: ApproverKey,
        added_by: String,
    ) -> Result<ListedState, ScopeCallError> {
        self.offer(OfferRequest::new(device).with_added_by(added_by))
            .await
    }

    async fn offer(&self, request: OfferRequest) -> Result<ListedState, ScopeCallError> {
        let reply: OfferReply = self.approver_call(OFFER_OP, &request).await?;
        Ok(reply.result)
    }

    /// Open the place for the first key of the device that adds this computer with a code.
    /// See [`PlaceRequest`] for when the service refuses it with [`NOT_CONFIRMED`].
    pub async fn approver_place(
        &self,
        device_key: String,
        may_add: Vec<String>,
    ) -> Result<(), ScopeCallError> {
        if !self.supports_approver_place() {
            return Err(ScopeCallError::NotSupported { op: PLACE_OP });
        }
        let _: PlaceRequest = self
            .machine_call(&PlaceRequest::new(device_key, may_add))
            .await?;
        Ok(())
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
    fn supports_list_change(&self, feature: &str) -> bool {
        self.daemon_capabilities
            .iter()
            .any(|capability| capability == feature)
    }

    /// Whether a question may carry this change of the list to this service.
    pub(crate) fn understands_list_change(&self, change: &ApproverListChange) -> bool {
        match change {
            ApproverListChange::StartAnew => self.supports_list_change(LIST_START_ANEW_V1),
            ApproverListChange::PlaceAdder => self.supports_list_change(LIST_PLACE_ADDER_V1),
            _ => false,
        }
    }
}
