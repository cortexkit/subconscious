//! The conversation-bound routes of one MCP connection: which are open, which
//! are in use, and which one makes room for the next conversation.

use super::*;

/// An open conversation-bound route.
pub(super) struct ConversationRoute {
    handle: RouteHandle,
    /// Calls that were given this route and have not ended.
    calls: usize,
    /// When a call last was given this route or ended on it.
    last_used: time::Instant,
}

/// A call's use of its route. A conversation route stays open at least until
/// this is dropped, which belongs to the end of the call.
pub(super) struct RouteUse {
    router: Arc<ConversationRouter>,
    pub(super) handle: RouteHandle,
}

impl std::fmt::Debug for RouteUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteUse")
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}

impl Drop for RouteUse {
    fn drop(&mut self) {
        // An attach route is not on the list: it stays open anyway.
        if let Some(routes) = self.router.lock_routes().as_mut() {
            if let Some(route) = routes
                .values_mut()
                .find(|route| route.handle == self.handle)
            {
                route.calls -= 1;
                route.last_used = time::Instant::now();
            }
        }
    }
}

impl ConversationRouter {
    fn lock_routes(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<HashMap<ConversationRouteKey, ConversationRoute>>> {
        self.routes.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("recovering from poisoned conversation route lock");
            poisoned.into_inner()
        })
    }

    /// The route of `route_for_call`, for as long as the call needs it.
    pub(super) async fn use_route_for_call(
        self: &Arc<Self>,
        binding: &ForwardBinding,
        tool_use_id: ToolUseIdMeta<'_>,
    ) -> std::result::Result<RouteUse, ConversationRouteRefusal> {
        let handle = self.route_for_call(binding, tool_use_id).await?;
        Ok(RouteUse {
            router: Arc::clone(self),
            handle,
        })
    }

    /// The route bound to `session` and `scope` for `module_id`, opened if
    /// missing. It counts as in use until a `RouteUse` for it is dropped.
    pub(super) async fn route_for_session(
        &self,
        module_id: &str,
        session: String,
        scope: Option<ScopeSelector>,
    ) -> std::result::Result<RouteHandle, ConversationRouteRefusal> {
        // A new epoch or selector must never reuse a route bound to an old one.
        let scope_key = serde_json::to_string(&scope)
            .map_err(|_| ConversationRouteRefusal::GatewayReplyMalformed)?;
        let key = (module_id.to_owned(), session, scope_key);
        if let Some(route) = self.live_route(&key)? {
            return Ok(route);
        }
        let _open_guard = self.open_gate.lock().await;
        if let Some(route) = self.live_route(&key)? {
            return Ok(route);
        }
        self.make_room().await?;

        let mut identity = self.identity.clone();
        identity.session = key.1.clone();
        let route = open_provider_route(
            &self.subc,
            module_id,
            &identity,
            self.relay_session.consumer_capabilities(),
            Arc::clone(&self.relay_session),
            scope,
        )
        .await
        .map_err(|error| {
            tracing::debug!(target: "conversation",
                "failed to open a conversation route to '{module_id}': {error}"
            );
            match error.downcast_ref::<RouteOpenRefused>() {
                Some(refusal) => {
                    ConversationRouteRefusal::RouteOpenRefused(refusal.outage_refusal())
                }
                None => ConversationRouteRefusal::RouteOpenFailed(error.to_string()),
            }
        })?;

        let closed = {
            let mut routes = self.lock_routes();
            match routes.as_mut() {
                Some(routes) => {
                    routes.insert(
                        key,
                        ConversationRoute {
                            handle: route,
                            calls: 1,
                            last_used: time::Instant::now(),
                        },
                    );
                    false
                }
                None => true,
            }
        };
        if closed {
            // The connection ended while this route was opening: close it
            // here, since the disconnect already closed the ones it knew of.
            self.close_route(route).await;
            return Err(ConversationRouteRefusal::Closed);
        }
        Ok(route)
    }

    /// Makes sure that one more route may be opened. At the limit the route
    /// that has been idle longest is closed: its conversation is probably over,
    /// and gets a new route if it isn't. A route with an open call or question
    /// is never closed. The caller holds the open gate.
    async fn make_room(&self) -> std::result::Result<(), ConversationRouteRefusal> {
        let relay = self.subc.relay();
        let idle = {
            let questions = relay.pending.lock().await;
            let mut routes = self.lock_routes();
            let routes = routes.as_mut().ok_or(ConversationRouteRefusal::Closed)?;
            if routes.len() < self.route_limit {
                return Ok(());
            }
            let idle = routes
                .iter()
                .filter(|(_, route)| {
                    let id = (route.handle.channel, route.handle.epoch);
                    route.calls == 0 && !questions.keys().any(|key| (key.0, key.1) == id)
                })
                .min_by_key(|(_, route)| route.last_used)
                .map(|(key, _)| key.clone())
                .ok_or(ConversationRouteRefusal::RouteLimit(self.route_limit))?;
            routes.remove(&idle)
        };
        if let Some(idle) = idle {
            self.close_route(idle.handle).await;
        }
        Ok(())
    }

    async fn close_route(&self, route: RouteHandle) {
        self.subc.relay().drop_route(route).await;
        let _ = send_route_goodbye(&self.subc, route).await;
    }

    /// The open route for `key`, if any, counted as in use from here on.
    /// Routes minted on an earlier relay connection closed with it and are
    /// forgotten here.
    fn live_route(
        &self,
        key: &ConversationRouteKey,
    ) -> std::result::Result<Option<RouteHandle>, ConversationRouteRefusal> {
        let live_token = self.subc.connection_token();
        let mut routes = self.lock_routes();
        let routes = routes.as_mut().ok_or(ConversationRouteRefusal::Closed)?;
        routes.retain(|_, route| route.handle.connection_token == live_token);
        Ok(routes.get_mut(key).map(|route| {
            route.calls += 1;
            route.last_used = time::Instant::now();
            route.handle
        }))
    }

    /// Forgets a route the daemon closed (its provider went away), so the
    /// next call for that conversation opens a fresh one.
    pub(super) fn forget_route(&self, handle: RouteHandle) {
        if let Some(routes) = self.lock_routes().as_mut() {
            routes.retain(|_, route| route.handle != handle);
        }
    }

    /// Marks the router closed and returns its routes on the live relay
    /// connection, for the caller to send GOODBYE on. Routes on an earlier
    /// connection closed with it and are not returned.
    pub(super) fn close(&self) -> Vec<RouteHandle> {
        let live_token = self.subc.connection_token();
        let mut routes = self
            .lock_routes()
            .take()
            .unwrap_or_default()
            .into_values()
            .map(|route| route.handle)
            .filter(|handle| handle.connection_token == live_token)
            .collect::<Vec<_>>();
        routes.sort_unstable_by_key(|handle| (handle.channel, handle.epoch));
        routes
    }
}
