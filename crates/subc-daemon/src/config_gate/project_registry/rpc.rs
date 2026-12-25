use super::*;
use crate::{
    forwarding::{ForwardingTable, ModuleControlRpcOutcome},
    registry::Registry,
};
use serde::de::DeserializeOwned;
use subc_protocol::{Frame, FrameType};
use tokio::time::{timeout_at, Duration, Instant};

/// How old a kept list may be. It has facts that the provider reads from the disk
/// and that its generation says nothing about.
const LIST_AGE: Duration = Duration::from_secs(5 * 60);

/// Channel-0 access uses the same correlation and cancellation machinery as
/// config.review, but requires the reserved registry principal, not a reviewer.
pub struct EntorhinalProjectRegistry {
    registry: Arc<Registry>,
    forwarding: Arc<ForwardingTable>,
    root_io: std::io::Result<RootIoPool>,
    /// The last whole list that a poll got, and when it asked for it.
    kept: std::sync::Mutex<Option<(Instant, EnumerateReply)>>,
}

/// What [`GENERATION_OP`] answers: the same two values that the list has.
#[derive(Deserialize)]
struct ListVersion {
    generation: i64,
    incarnation: String,
}

impl EntorhinalProjectRegistry {
    pub(crate) fn new(registry: Arc<Registry>, forwarding: Arc<ForwardingTable>) -> Self {
        Self {
            registry,
            forwarding,
            root_io: RootIoPool::new(),
            kept: std::sync::Mutex::default(),
        }
    }

    fn target(&self) -> Result<crate::registry::ModuleRegistration> {
        let (_, modules) = self
            .registry
            .list_modules_with_nonce_verification()
            .map_err(|_| unavailable("module registry is unavailable"))?;
        let (registration, verified) = modules
            .into_iter()
            .find(|(module, _)| module.manifest.module_id == "entorhinal")
            .ok_or_else(|| unavailable("entorhinal is not registered"))?;
        if !verified {
            return Err(unavailable(
                "entorhinal is not nonce-verified under its reserved principal",
            ));
        }
        if !registration.ready {
            return Err(unavailable("entorhinal is not ready"));
        }
        if !registration.control_ops.iter().any(|op| op == ENUMERATE_OP) {
            return Err(unavailable(
                "entorhinal has no projects.enumerate control op",
            ));
        }
        Ok(registration)
    }

    async fn enumerate(&self) -> Result<EnumerateReply> {
        self.ask(ENUMERATE_OP).await
    }

    async fn enumerate_if_changed(&self) -> Result<EnumerateReply> {
        if !self
            .target()?
            .control_ops
            .iter()
            .any(|op| op == GENERATION_OP)
        {
            return self.enumerate().await;
        }
        let kept = self.kept.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some((asked, list)) = kept.filter(|(asked, _)| asked.elapsed() < LIST_AGE) {
            let now: ListVersion = self.ask(GENERATION_OP).await?;
            if (now.generation, &now.incarnation) == (list.generation, &list.incarnation) {
                return Ok(list);
            }
            tracing::debug!(age = ?asked.elapsed(), "the project list has changed");
        }
        let asked = Instant::now();
        let list = self.enumerate().await?;
        *self.kept.lock().unwrap_or_else(|p| p.into_inner()) = Some((asked, list.clone()));
        Ok(list)
    }

    async fn ask<T: DeserializeOwned>(&self, op: &'static str) -> Result<T> {
        let registration = self.target()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let pending = self
            .forwarding
            .begin_module_control_rpc_for("entorhinal", op, deadline)
            .map_err(|_| unavailable("entorhinal is unreachable"))?;
        let mut guard = RpcGuard {
            forwarding: self.forwarding.clone(),
            endpoint: pending.endpoint,
            corr: pending.corr,
            armed: true,
        };
        if pending.endpoint.connection_id != registration.connection_id
            || self.target()?.connection_id != registration.connection_id
        {
            return Err(unavailable("entorhinal changed its registered connection"));
        }
        let frame = Frame::build_with_version(
            pending.negotiated_ver,
            FrameType::Request,
            crate::control::control_flags(),
            0,
            0,
            pending.corr,
            serde_json::to_vec(&serde_json::json!({ "op": op }))
                .map_err(|_| unavailable(format!("cannot encode {op}")))?,
        )
        .map_err(|_| unavailable(format!("cannot frame {op}")))?;
        timeout_at(deadline, pending.module_sink.send(frame))
            .await
            .map_err(|_| unavailable(format!("entorhinal {op} timed out")))?
            .map_err(|_| unavailable("entorhinal disconnected"))?;
        let outcome = timeout_at(deadline, pending.receiver)
            .await
            .map_err(|_| unavailable(format!("entorhinal {op} timed out")))?
            .map_err(|_| unavailable("entorhinal disconnected"))?;
        guard.armed = false;
        if self.target()?.connection_id != registration.connection_id {
            return Err(unavailable("entorhinal changed its registered connection"));
        }
        let bytes = match outcome {
            ModuleControlRpcOutcome::RawResponse(bytes) => bytes,
            ModuleControlRpcOutcome::Rejected(error) => {
                return Err(unavailable(format!("entorhinal: {}", error.message)))
            }
            ModuleControlRpcOutcome::DeadlineElapsed => {
                return Err(unavailable(format!("entorhinal {op} timed out")))
            }
            _ => return Err(unavailable(format!("entorhinal did not answer {op}"))),
        };
        #[derive(Deserialize)]
        struct Reply<T> {
            op: String,
            result: T,
        }
        let reply: Reply<T> = serde_json::from_slice(&bytes)
            .map_err(|_| unavailable(format!("entorhinal returned an invalid {op} reply")))?;
        if reply.op != op {
            return Err(unavailable("entorhinal returned the wrong control op"));
        }
        Ok(reply.result)
    }
}

impl ProjectRegistry for EntorhinalProjectRegistry {
    /// The provider is known by the operation that it declares. Until every
    /// enabled module has declared itself once, one of them may be it.
    fn provider_configured(&self) -> bool {
        self.registry.configured_module_offers(ENUMERATE_OP) != Some(false)
    }

    fn enumerate_live(&self) -> RegistryEnumerationFuture<'_> {
        Box::pin(self.enumerate())
    }

    fn enumerate_for_poll(&self) -> RegistryEnumerationFuture<'_> {
        Box::pin(self.enumerate_if_changed())
    }

    fn membership_for_poll(&self) -> RegistryMembershipFuture<'_> {
        Box::pin(async move { Ok(Some(self.enumerate_if_changed().await?)) })
    }

    fn snapshot_scoped<'a>(
        &'a self,
        module: &'a str,
        scope: &'a RegistryScope,
    ) -> RegistryFuture<'a> {
        Box::pin(async move {
            let reply = self.enumerate().await?;
            let pool = self
                .root_io
                .as_ref()
                .map_err(|_| layer_unavailable("registry capture worker stopped"))?;
            RegistryRevision::from_scope(pool, &reply, module, scope).await
        })
    }

    fn root_io_health(&self) -> Option<subc_control::config::ConfigRootIo> {
        self.root_io.as_ref().ok().and_then(RootIoPool::health)
    }

    fn root_io(&self) -> Option<&RootIoPool> {
        self.root_io.as_ref().ok()
    }

    fn capture_batch<'a>(
        &'a self,
        scopes: &'a BTreeMap<String, RegistryScope>,
    ) -> RegistryBatchFuture<'a> {
        Box::pin(async move {
            let reply = self.enumerate().await?;
            if scopes.is_empty() {
                return Ok((Some(reply), BTreeMap::new()));
            }
            let pool = self
                .root_io
                .as_ref()
                .map_err(|_| layer_unavailable("registry capture worker stopped"))?;
            let mut revisions = BTreeMap::new();
            for (module, scope) in scopes {
                let revision = RegistryRevision::from_scope(pool, &reply, module, scope).await?;
                revisions.insert(module.clone(), revision);
            }
            Ok((Some(reply), revisions))
        })
    }
}

struct RpcGuard {
    forwarding: Arc<ForwardingTable>,
    endpoint: crate::forwarding::ModuleEndpointId,
    corr: u64,
    armed: bool,
}
impl Drop for RpcGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self
                .forwarding
                .cancel_module_control_rpc(self.endpoint, self.corr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{control::ControlHandler, router::RouteCtx, ConnectionId};
    use subc_protocol::manifest::{Concurrency, ModuleManifest};

    fn rig(
        verified: bool,
        ready: bool,
        ops: Vec<String>,
    ) -> (
        EntorhinalProjectRegistry,
        ControlHandler,
        tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
        RouteCtx,
    ) {
        let registry = Arc::new(Registry::default());
        let forwarding = Arc::new(ForwardingTable::default());
        let connection = ConnectionId::new(14);
        let mut manifest = ModuleManifest::builder("entorhinal", "1.0.0").build();
        manifest.ready = Some(ready);
        registry
            .register_unpublished_verified_with_control_ops(
                manifest,
                subc_protocol::PROTOCOL_VERSION,
                connection,
                ops,
                verified,
            )
            .unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let sink = crate::FrameSink::new(tx);
        forwarding
            .register_module_connection(
                connection,
                "entorhinal".into(),
                subc_protocol::PROTOCOL_VERSION,
                Concurrency::ModuleManaged,
                sink.clone(),
            )
            .unwrap();
        registry.publish_registration(connection).unwrap();
        (
            EntorhinalProjectRegistry::new(registry.clone(), forwarding.clone()),
            ControlHandler::with_forwarding(registry, forwarding),
            rx,
            RouteCtx {
                connection_id: connection,
                egress: sink,
            },
        )
    }

    #[tokio::test]
    async fn registry_rpc_fake_module_serves_enumerate_once_on_channel_zero() {
        let (reader, handler, mut frames, ctx) = rig(true, true, vec![ENUMERATE_OP.into()]);
        let module = tokio::spawn(async move {
            let frame = frames.recv().await.unwrap().frame;
            assert_eq!(frame.header.channel, 0);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&frame.body).unwrap(),
                serde_json::json!({"op":ENUMERATE_OP})
            );
            let body = serde_json::json!({"op":ENUMERATE_OP,"result":{"projects":[],"workspaces":[],"generation":1,"incarnation":"registry"}});
            let response = Frame::build(
                FrameType::Response,
                crate::control::control_flags(),
                0,
                0,
                frame.header.corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            assert!(handler
                .handle_control_frame(&ctx, response)
                .await
                .unwrap()
                .is_empty());
            assert!(frames.try_recv().is_err());
        });
        let revision = reader.snapshot("module", &BTreeSet::new()).await.unwrap();
        assert!(revision.projects.is_empty());
        module.await.unwrap();
    }

    /// What the module was asked for, in this order, while `polls` looks were made
    /// and `between` ran after each.
    async fn asked_by_polls(
        ops: &[&str],
        polls: usize,
        mut between: impl FnMut(usize, &std::sync::Mutex<(i64, &'static str)>),
    ) -> Vec<String> {
        let ops = ops.iter().map(|op| (*op).to_owned()).collect();
        let (reader, handler, mut frames, ctx) = rig(true, true, ops);
        let version = Arc::new(std::sync::Mutex::new((1, "first")));
        let served = version.clone();
        let (seen, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let module = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                let request: serde_json::Value = serde_json::from_slice(&frame.frame.body).unwrap();
                let op = request["op"].as_str().unwrap().to_owned();
                let (generation, incarnation) = *served.lock().unwrap();
                let mut result =
                    serde_json::json!({"generation":generation,"incarnation":incarnation});
                if op == ENUMERATE_OP {
                    result["projects"] = serde_json::json!([]);
                    result["workspaces"] = serde_json::json!([]);
                }
                let response = Frame::build(
                    FrameType::Response,
                    crate::control::control_flags(),
                    0,
                    0,
                    frame.frame.header.corr,
                    serde_json::to_vec(&serde_json::json!({"op":op,"result":result})).unwrap(),
                )
                .unwrap();
                seen.send(op).unwrap();
                handler.handle_control_frame(&ctx, response).await.unwrap();
            }
        });
        for poll in 0..polls {
            // The two polls of the service share one list.
            let list = if poll % 2 == 0 {
                reader.enumerate_for_poll().await.unwrap()
            } else {
                reader.membership_for_poll().await.unwrap().unwrap()
            };
            let now = *version.lock().unwrap();
            assert_eq!((list.generation, list.incarnation.as_str()), now);
            between(poll, &version);
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        module.abort();
        let mut ops = Vec::new();
        while let Ok(op) = asked.try_recv() {
            ops.push(op);
        }
        ops
    }

    #[tokio::test(start_paused = true)]
    async fn a_poll_asks_for_the_whole_list_only_when_it_changed() {
        let ops = asked_by_polls(&[ENUMERATE_OP, GENERATION_OP], 6, |poll, version| {
            match poll {
                1 => version.lock().unwrap().0 = 2,
                // The store was replaced, and its counter began again.
                3 => version.lock().unwrap().1 = "second",
                _ => {}
            }
        })
        .await;
        let (list, version) = (ENUMERATE_OP, GENERATION_OP);
        assert_eq!(
            ops,
            [list, version, version, list, version, version, list, version]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_poll_asks_for_the_whole_list_every_five_minutes() {
        let ops = asked_by_polls(&[ENUMERATE_OP, GENERATION_OP], 601, |_, _| ()).await;
        let lists = ops.iter().enumerate().filter(|(_, op)| *op == ENUMERATE_OP);
        assert_eq!(lists.map(|(at, _)| at).collect::<Vec<_>>(), [0, 300, 600]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_provider_is_asked_for_the_whole_list_each_time() {
        assert_eq!(
            asked_by_polls(&[ENUMERATE_OP], 3, |_, _| ()).await,
            [ENUMERATE_OP; 3]
        );
    }

    #[tokio::test]
    async fn registry_rpc_requires_nonce_ready_and_advertised_op() {
        for (verified, ready, ops, reason) in [
            (false, true, vec![ENUMERATE_OP.into()], "nonce-verified"),
            (true, false, vec![ENUMERATE_OP.into()], "not ready"),
            (true, true, vec![], "no projects.enumerate"),
        ] {
            let (reader, _handler, mut frames, _ctx) = rig(verified, ready, ops);
            let error = reader
                .snapshot("module", &BTreeSet::new())
                .await
                .unwrap_err();
            assert_eq!(error.code, "project_registry_unavailable");
            assert!(error.detail.contains(reason));
            assert!(frames.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn registry_rpc_preserves_store_unavailable_refusal_message() {
        let (reader, handler, mut frames, ctx) = rig(true, true, vec![ENUMERATE_OP.into()]);
        let module = tokio::spawn(async move {
            let frame = frames.recv().await.unwrap().frame;
            let body = subc_protocol::ErrorBody::new("unavailable", "store not open yet");
            let response = Frame::build(
                FrameType::Error,
                crate::control::control_flags(),
                0,
                0,
                frame.header.corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            handler.handle_control_frame(&ctx, response).await.unwrap();
        });
        let error = reader
            .snapshot("module", &BTreeSet::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, "project_registry_unavailable");
        assert!(error.detail.contains("store not open yet"));
        module.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn registry_rpc_timeout_is_bounded_and_refuses_the_plan() {
        let (reader, _handler, mut frames, _ctx) = rig(true, true, vec![ENUMERATE_OP.into()]);
        let reader = Arc::new(reader);
        let task_reader = reader.clone();
        let task =
            tokio::spawn(async move { task_reader.snapshot("module", &BTreeSet::new()).await });
        let frame = frames.recv().await.unwrap().frame;
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(!task.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error.code, "project_registry_unavailable");
        assert!(error.detail.contains("timed out"));
        assert!(reader
            .forwarding
            .pending_module_control_op(ConnectionId::new(14), frame.header.corr)
            .unwrap()
            .is_none());
    }
}
