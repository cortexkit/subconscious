use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use subc_control::{
    ops, PermissionSetupModule, PermissionSetupShowRequest, PermissionSetupTarget,
    PermissionSetupWithdrawReply, PermissionSetupWithdrawRequest, RouteTargetPin,
};
use subc_protocol::FrameType;
use tokio::sync::{watch, Semaphore};

use crate::{
    clock::monotonic_now,
    control::{control_flags, control_response_body_frame, response_version},
    permission_setup::{PermissionSetupState, SetupIssuer, SetupWatchEnd, SetupWatchKey},
    spawn_authority::SpawnAuthorityRecord,
    ConnectionId,
};

use super::{setup_error, ControlHandler, Frame, RouteCtx, RouterError, SetupOp};

mod desktop;
mod installation;
#[cfg(test)]
mod tests;

type Code = &'static str;
const DENIED: Code = "not_authorized";
const INVALID: Code = "invalid_params";
const BUSY: Code = "busy";
const MAX_CONNECTION_CALLS: usize = 8;

pub(in crate::control) struct Service {
    state: Mutex<State>,
    verification: Arc<Semaphore>,
    #[cfg(test)]
    test: Option<tests::Injection>,
}

struct State {
    requests: PermissionSetupState,
    calls: HashMap<ConnectionId, HashMap<u64, Call>>,
    expiry_running: bool,
    epoch_nonce: u128,
}

struct Call {
    end: Arc<watch::Sender<Option<SetupWatchEnd>>>,
    watch: Option<SetupWatchKey>,
    egress: crate::FrameSink,
    marker: Frame,
    terminal_claimed: bool,
}

struct CallLease {
    service: Arc<Service>,
    connection: ConnectionId,
    corr: u64,
    end: Arc<watch::Sender<Option<SetupWatchEnd>>>,
}

impl Service {
    pub(in crate::control) fn native() -> Option<Arc<Self>> {
        #[cfg(not(target_os = "macos"))]
        return None;
        #[cfg(target_os = "macos")]
        {
            let mut nonce = [0; 16];
            getrandom::getrandom(&mut nonce).ok()?;
            Some(Arc::new(Self::new(u128::from_ne_bytes(nonce))))
        }
    }

    fn new(epoch_nonce: u128) -> Self {
        Self {
            state: Mutex::new(State {
                requests: PermissionSetupState::new(epoch_nonce),
                calls: HashMap::new(),
                expiry_running: false,
                epoch_nonce,
            }),
            verification: Arc::new(Semaphore::new(4)),
            #[cfg(test)]
            test: None,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn begin(self: &Arc<Self>, ctx: &RouteCtx, request: &Frame) -> Result<CallLease, Code> {
        let connection = ctx.connection_id;
        let corr = request.header.corr;
        let mut state = self.lock();
        let calls = state.calls.entry(connection).or_default();
        if calls.len() == MAX_CONNECTION_CALLS || calls.contains_key(&corr) {
            return Err(BUSY);
        }
        let end = Arc::new(watch::channel(None).0);
        calls.insert(
            corr,
            Call {
                end: end.clone(),
                watch: None,
                egress: ctx.egress.clone(),
                marker: writer_marker(request),
                terminal_claimed: false,
            },
        );
        Ok(CallLease {
            service: self.clone(),
            connection,
            corr,
            end,
        })
    }

    pub(in crate::control) fn cancel(&self, connection: ConnectionId, corr: u64) -> bool {
        self.lock().cancel(connection, corr, None)
    }

    pub(in crate::control) fn disconnected(&self, connection: ConnectionId) {
        let mut state = self.lock();
        for (_, call) in state.calls.remove(&connection).into_iter().flatten() {
            state.end_call(call, SetupWatchEnd::Closed);
        }
        state
            .requests
            .retain_issuers(|issuer| issuer.connection != connection);
    }

    pub(in crate::control) fn revoke(&self, connection: ConnectionId) {
        self.revoke_inner(connection, false);
    }

    pub(in crate::control) fn revoke_before_close(&self, connection: ConnectionId) {
        self.revoke_inner(connection, true);
    }

    fn revoke_inner(&self, connection: ConnectionId, closing: bool) {
        let mut state = self.lock();
        // Keep the correlation registered until its terminal error is sent, so
        // a cancellation or teardown can still find the delivery task.
        if let Some(calls) = state.calls.get_mut(&connection) {
            let mut terminals = Vec::new();
            let keys: Vec<_> = calls
                .values_mut()
                .filter_map(|call| {
                    call.end.send_replace(Some(SetupWatchEnd::Revoked));
                    if closing && !call.terminal_claimed {
                        call.terminal_claimed = true;
                        if let Ok(frame) = setup_error(&call.marker, DENIED) {
                            terminals.push((call.egress.clone(), frame));
                        }
                    }
                    call.watch.take()
                })
                .collect();
            for key in keys {
                state.requests.close_watch(key, SetupWatchEnd::Revoked);
            }
            for (sink, frame) in terminals {
                // Queue handoff is not a flush guarantee. Forced close still
                // proceeds if the peer's writer is blocked.
                let _ = sink.try_send(frame);
            }
        }
    }
}

impl State {
    fn end_call(&mut self, call: Call, reason: SetupWatchEnd) {
        if let Some(key) = call.watch {
            self.requests.close_watch(key, reason);
        }
        call.end.send_replace(Some(reason));
    }

    fn cancel(
        &mut self,
        connection: ConnectionId,
        corr: u64,
        expected: Option<&Arc<watch::Sender<Option<SetupWatchEnd>>>>,
    ) -> bool {
        let Some(calls) = self.calls.get_mut(&connection) else {
            return false;
        };
        if !calls
            .get(&corr)
            .is_some_and(|call| expected.is_none_or(|end| Arc::ptr_eq(&call.end, end)))
        {
            return false;
        }
        let call = calls.remove(&corr).expect("current setup call");
        if calls.is_empty() {
            self.calls.remove(&connection);
        }
        self.end_call(call, SetupWatchEnd::Closed);
        true
    }
}

impl CallLease {
    fn current<'a>(&self, state: &'a mut State) -> Option<&'a mut Call> {
        state
            .calls
            .get_mut(&self.connection)?
            .get_mut(&self.corr)
            .filter(|call| Arc::ptr_eq(&call.end, &self.end))
    }

    async fn ended(&self) -> SetupWatchEnd {
        let mut end = self.end.subscribe();
        let result = end.wait_for(Option::is_some).await;
        result
            .ok()
            .and_then(|reason| *reason)
            .unwrap_or(SetupWatchEnd::Closed)
    }

    async fn cancelled(&self) {
        let mut end = self.end.subscribe();
        let _ = end
            .wait_for(|reason| *reason == Some(SetupWatchEnd::Closed))
            .await;
    }
}

impl Drop for CallLease {
    fn drop(&mut self) {
        self.service
            .lock()
            .cancel(self.connection, self.corr, Some(&self.end));
    }
}

struct SetupRegistration {
    issuer: SetupIssuer,
    provides: Vec<String>,
    record: Arc<SpawnAuthorityRecord>,
}

impl SetupRegistration {
    fn declares(&self, feature: subc_control::PermissionSetupFeature) -> bool {
        self.provides
            .contains(&format!("permission-feature-{}/v1", feature.as_str()))
    }
}

impl ControlHandler {
    pub(super) fn dispatch_setup_enabled(
        &self,
        service: &Arc<Service>,
        ctx: &RouteCtx,
        frame: &Frame,
        op: SetupOp,
    ) -> Result<Vec<Frame>, RouterError> {
        match op {
            SetupOp::Show | SetupOp::Withdraw => {
                return self
                    .setup_module_op(service, ctx, frame, op)
                    .map(|frame| vec![frame]);
            }
            _ => {}
        }
        // Only a local, non-module carrier can start asynchronous trust work.
        if !self.setup_desktop_carrier(ctx) {
            return setup_error(frame, DENIED).map(|frame| vec![frame]);
        }
        let call = match service.begin(ctx, frame) {
            Ok(call) => call,
            Err(code) => return setup_error(frame, code).map(|frame| vec![frame]),
        };
        let (handler, ctx, frame) = (self.clone(), ctx.clone(), frame.clone());
        // This task replies after dispatch returns. Keep its correlation in use
        // so a staged daemon upgrade cannot be approved under the same one.
        let work = ctx.egress.detached_control_work(frame.header.corr);
        tokio::spawn(async move {
            let _work = work;
            handler.run_setup_desktop(call, ctx, frame, op).await;
        });
        Ok(Vec::new())
    }

    fn setup_module_op(
        &self,
        service: &Arc<Service>,
        ctx: &RouteCtx,
        frame: &Frame,
        op: SetupOp,
    ) -> Result<Frame, RouterError> {
        let mut state = service.lock();
        let Some(registration) = self
            .setup_registration()
            .filter(|reg| reg.issuer.connection == ctx.connection_id)
        else {
            return setup_error(frame, DENIED);
        };
        if frame.header.flags.is_subscription() {
            return setup_error(frame, INVALID);
        }
        let now = monotonic_now();
        match op {
            SetupOp::Show => {
                let Ok(request) = serde_json::from_slice::<PermissionSetupShowRequest>(&frame.body)
                else {
                    return setup_error(frame, INVALID);
                };
                let reply = match state.requests.show(
                    &registration.issuer,
                    &registration.provides,
                    request,
                    now,
                ) {
                    Ok(reply) => reply,
                    Err(error) => return setup_error(frame, error.code()),
                };
                if !state.expiry_running {
                    state.expiry_running = true;
                    let (handler, service) = (self.clone(), service.clone());
                    tokio::spawn(async move { handler.run_setup_expiry(service).await });
                }
                control_response_body_frame(frame, &reply, ops::PERMISSION_SETUP_SHOW)
            }
            SetupOp::Withdraw => {
                let Ok(request) =
                    serde_json::from_slice::<PermissionSetupWithdrawRequest>(&frame.body)
                else {
                    return setup_error(frame, INVALID);
                };
                state
                    .requests
                    .withdraw(&registration.issuer, &request.request_id, now);
                control_response_body_frame(
                    frame,
                    &PermissionSetupWithdrawReply::new(),
                    ops::PERMISSION_SETUP_WITHDRAW,
                )
            }
            _ => unreachable!("Desktop operation dispatched to module setup"),
        }
    }

    fn setup_registration(&self) -> Option<SetupRegistration> {
        let module = PermissionSetupModule::Cerebellum;
        let registration = self
            .registry
            .published_nonce_registration(module.as_str())
            .ok()??;
        let connection = registration.connection_id;
        let provides = registration.manifest.capabilities?.provides;
        if !provides.iter().any(|item| item == "permission-setup/v1")
            || !provides.iter().any(|item| item == "operator-app/v1")
            || self
                .forwarding
                .config_delivery_sink(module.as_str(), connection)
                .ok()?
                .is_none()
        {
            return None;
        }
        let record = self
            .forwarding
            .target_authority_for_connection(connection)
            .ok()??;
        if record.module_id() != module.as_str() || !record.first_party() {
            return None;
        }
        let target = PermissionSetupTarget::from(RouteTargetPin {
            incarnation: record.incarnation().to_owned(),
            spawn: record.spawn_number(),
        });
        Some(SetupRegistration {
            issuer: SetupIssuer {
                connection,
                module,
                target,
            },
            provides,
            record,
        })
    }

    fn prune_setup_requests(&self, state: &mut State) {
        if state.requests.next_deadline().is_none() {
            return;
        }
        let current = self.setup_registration();
        state
            .requests
            .retain_issuers(|issuer| current.as_ref().is_some_and(|reg| reg.issuer == *issuer));
    }

    pub(in crate::control) fn refresh_setup_issuer(&self) {
        if let Some(service) = &self.setup {
            self.prune_setup_requests(&mut service.lock());
        }
    }

    async fn run_setup_expiry(&self, service: Arc<Service>) {
        let mut catalog = self.registry.subscribe_catalog_changes().ok();
        loop {
            let remaining = {
                let mut state = service.lock();
                self.prune_setup_requests(&mut state);
                let now = monotonic_now();
                state.requests.expire(now);
                let Some(deadline) = state.requests.next_deadline() else {
                    state.expiry_running = false;
                    return;
                };
                deadline.saturating_sub(now)
            };
            // Tokio's timer can pause across sleep. Resample the service's
            // suspend-inclusive clock promptly after the machine resumes.
            tokio::select! {
                _ = tokio::time::sleep(remaining.min(Duration::from_secs(1))) => {}
                result = async { match catalog.as_mut() {
                    Some(changes) => changes.changed().await,
                    None => std::future::pending().await,
                }} => if result.is_err() { catalog = None; },
            }
        }
    }
}

fn writer_marker(request: &Frame) -> Frame {
    Frame::build_with_version(
        response_version(request),
        FrameType::Response,
        control_flags(),
        0,
        0,
        request.header.corr,
        Vec::new(),
    )
    .expect("empty writer marker fits")
}
