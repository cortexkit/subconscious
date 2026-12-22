use super::*;

/// One caller of [`SubcConsumer::reconnect`] waiting for the outcome.
pub(super) struct ReconnectWaiter {
    /// The connection current when the caller asked. Only a later connection
    /// answers the request.
    generation: u64,
    /// Where to carry on if the call that is running the reconnect goes away.
    runtime: tokio::runtime::Handle,
    done: oneshot::Sender<Result<(), ReconnectError>>,
}

impl ReconnectWaiter {
    pub(super) fn settle(self, outcome: Result<(), ReconnectError>) {
        // The caller may have dropped its future; the reconnect ran regardless.
        let _ = self.done.send(outcome);
    }
}

impl SubcConsumer {
    /// Close the current connection and connect again under this same consumer.
    ///
    /// The daemon decides who a connection belongs to when the connection is
    /// made. After something changed that decision, such as the person trusting
    /// the desktop app again, only a new connection carries the new answer. The
    /// new connection is opened the way the constructor opened the first one
    /// (same transport, connection file read again, identity proved again), so
    /// `operator_app` can appear in or disappear from
    /// [`Self::describe_connection`].
    ///
    /// # What other users of this consumer see
    ///
    /// The same as when a connection is lost and restored: observers get
    /// [`ConnectionState::Dropped`], then [`ConnectionState::Restored`] with a
    /// new epoch. After `Restored`, each user of the consumer has to:
    ///
    /// - subscribe again. Every [`Subscription`] and typed watch ended with
    ///   [`SubscriptionEnd::ConnectionLost`]; read the state again or resume from
    ///   a saved cursor, because events in between are not replayed on their own.
    /// - drop its [`RouteHandle`]s and push receivers and get new ones. Calls that
    ///   name a target need nothing: they open their route again. An admitted
    ///   route must be admitted again.
    /// - decide about its interrupted calls. A call that may have reached the
    ///   daemon ended as [`CallError::OutcomeUnknown`], so check before repeating
    ///   it. [`CallError::NotSent`] is safe to repeat.
    ///
    /// The receiver for daemon control pushes stays registered.
    ///
    /// # When it returns
    ///
    /// `Ok` means the new connection is in place and every request made from now
    /// on, including [`Self::describe_connection`], uses it. The `Restored`
    /// notice follows after [`ConsumerOptions::restored_debounce`].
    ///
    /// The first attempt starts at once, without the delay left over from
    /// earlier failures. If it fails, the usual
    /// [`ConsumerOptions::reconnect_backoff`] applies from its start. There is no
    /// other deadline: wrap the call in a timeout if you need one.
    ///
    /// Calls made at the same time, or while the client is already reconnecting,
    /// share that one reconnect and its result. Its connection may have been
    /// opened just before the call, so check
    /// [`Self::describe_connection`] if the answer matters and call again if it
    /// is still the earlier one.
    ///
    /// Once polled, the reconnect no longer depends on the returned future:
    /// dropping it only stops the waiting.
    ///
    /// During an in-place daemon upgrade announced to the module that owns this
    /// consumer, the connection is left for the daemon to close, and this joins
    /// the reconnect that follows. That one gives up if the module has not resumed
    /// yet; call again once it has.
    ///
    /// # Errors
    ///
    /// [`ReconnectError::GaveUp`] when the attempts are used up or the failure is
    /// permanent, [`ReconnectError::Closed`] when the consumer is closed.
    pub async fn reconnect(&self) -> Result<(), ReconnectError> {
        self.shared.reconnect_on_request().await
    }
}

impl Shared {
    pub(super) async fn reconnect_with_retry(
        self: &Arc<Self>,
        reconnect_generation: u64,
    ) -> Result<(), ConsumerError> {
        self.reconnect_with(reconnect_generation, || {
            open_connection(
                &self.connection_file,
                self.opts.handshake_timeout,
                self.transport,
                self.operator_app_candidates.as_deref(),
            )
        })
        .await
    }

    async fn reconnect_with<F: Future<Output = Result<OpenedConnection, ConsumerError>>>(
        self: &Arc<Self>,
        reconnect_generation: u64,
        mut open: impl FnMut() -> F,
    ) -> Result<(), ConsumerError> {
        let mut last_error: Option<ConsumerError> = None;
        let mut failures = 0;
        let mut requests = self.lock_inner().reconnect_requests;
        while failures < self.opts.reconnect_backoff.max_attempts {
            if self.close_token.is_cancelled() {
                return Err(ConsumerError::Closed);
            }
            if !self.reconnect_attempt_is_current(reconnect_generation) {
                return Ok(());
            }
            crate::registration::check_consumer_dial()?;

            match open().await {
                Ok(opened) => {
                    // A newer drop may have installed its own attempt while this
                    // connection was opening. Do not let the stale attempt replace it.
                    if !self.reconnect_attempt_is_current(reconnect_generation) {
                        return Ok(());
                    }
                    let (generation, epoch) = self.install_reconnected(opened)?;
                    self.schedule_restored(generation, epoch);
                    self.settle_reconnected(generation);
                    return Ok(());
                }
                Err(err) => {
                    // Created before anything else, so a request to reconnect
                    // made from here on ends the wait below.
                    let requested = self.reconnect_now.notified();
                    let latest = self.lock_inner().reconnect_requests;
                    if latest != requests {
                        // Someone asked to reconnect since the last failure:
                        // earlier failures no longer count against the limit or
                        // lengthen the backoff.
                        requests = latest;
                        failures = 0;
                    }
                    failures += 1;
                    let transient = is_reconnect_transient(&err);
                    last_error = Some(err);
                    if !transient || failures >= self.opts.reconnect_backoff.max_attempts {
                        break;
                    }
                    // Jittered like the route.open retries, which share this backoff.
                    let delay =
                        self.jittered(self.opts.reconnect_backoff.delay_after_attempt(failures));
                    tokio::select! {
                        () = self.close_token.cancelled() => return Err(ConsumerError::Closed),
                        () = crate::registration::consumer_dial_stopped() => return Err(ConsumerError::Closed),
                        () = requested => {}
                        () = sleep(delay) => {}
                    }
                }
            }
        }
        Err(last_error.unwrap_or(ConsumerError::Closed))
    }

    async fn reconnect_on_request(self: &Arc<Self>) -> Result<(), ReconnectError> {
        // A stopping module may not open connections any more, so closing this
        // one could only lose it.
        crate::registration::check_consumer_dial()?;
        let (done, outcome) = oneshot::channel();
        let (generation, connected) = {
            let mut inner = self.lock_inner();
            if inner.closed {
                return Err(ReconnectError::Closed);
            }
            let generation = inner.generation;
            // Registered under the lock that read the state: whatever ends this
            // connection's reconnect from here on settles this waiter.
            inner.reconnect_waiters.push(ReconnectWaiter {
                generation,
                runtime: tokio::runtime::Handle::current(),
                done,
            });
            inner.reconnect_requests = inner.reconnect_requests.wrapping_add(1);
            (generation, inner.writer.is_some())
        };
        let outcome = async { outcome.await.unwrap_or(Err(ReconnectError::Closed)) };
        if !connected {
            self.reconnect_now.notify_waiters();
            let _ = self.spawn_reconnect(generation);
        } else if let Some(deadline) = crate::registration::announced_upgrade_deadline() {
            // The daemon is about to replace itself and closes this connection
            // when it does. Until the module has resumed, a new connection can't
            // be claimed, so closing the working one now would only fail.
            return timeout_at(deadline, outcome).await.unwrap_or_else(|_| {
                Err(ConsumerError::claim(crate::ClaimError::Refused {
                    code: error_codes::MODULE_RELOADING.into(),
                })
                .into())
            });
        } else {
            self.drop_connection_to_reconnect(generation);
        }
        outcome.await
    }

    /// Close connection `generation` through the ordinary drop path, which also
    /// starts the reconnect. Does nothing if it is no longer the live one.
    fn drop_connection_to_reconnect(self: &Arc<Self>, generation: u64) {
        let tasks = {
            let mut inner = self.lock_inner();
            if inner.generation != generation || inner.writer.is_none() {
                return;
            }
            [inner.reader_task.take(), inner.writer_task.take()]
        };
        self.handle_generation_drop(generation, "connection closed to reconnect".to_string());
        // A lost socket is already dead when its drop is handled. This one still
        // works, and each task owns half of it, so stop both to close it.
        for task in tasks.into_iter().flatten() {
            task.abort();
        }
    }

    /// Connection `installed` is in place: answer everyone who asked for a newer
    /// connection than the one they had.
    fn settle_reconnected(&self, installed: u64) {
        let waiters = self
            .lock_inner()
            .take_reconnect_waiters(|asked| asked < installed);
        for waiter in waiters {
            waiter.settle(Ok(()));
        }
    }

    /// The call that was running the reconnect for `generation` is done with it.
    /// `gave_up` carries the reason when the attempts failed. Without one the
    /// call either succeeded or stopped early (its deadline, or its future was
    /// dropped); in that case a caller of [`SubcConsumer::reconnect`] still
    /// expects the reconnect to go on, so it continues in the background.
    pub(super) fn finish_inline_reconnect(
        self: &Arc<Self>,
        generation: u64,
        gave_up: Option<ReconnectError>,
    ) {
        let (failed, carry_on) = {
            let mut inner = self.lock_inner();
            if !matches!(
                &inner.reconnect,
                ReconnectState::Inline { generation: active } if *active == generation
            ) {
                return;
            }
            inner.reconnect = ReconnectState::Idle;
            if gave_up.is_some() {
                (
                    inner.take_reconnect_waiters(|asked| asked <= generation),
                    None,
                )
            } else {
                let carry_on = inner
                    .reconnect_waiters
                    .iter()
                    .find(|waiter| waiter.generation == generation)
                    .map(|waiter| waiter.runtime.clone());
                (Vec::new(), carry_on)
            }
        };
        if let Some(runtime) = carry_on {
            // A dropped future can end up here outside any runtime.
            let _entered = runtime.enter();
            let _ = self.spawn_reconnect(generation);
        }
        self.notify.notify_waiters();
        settle_gave_up(failed, gave_up);
    }

    pub(super) fn finish_background_reconnect(
        &self,
        generation: u64,
        gave_up: Option<ReconnectError>,
    ) {
        let failed = {
            let mut inner = self.lock_inner();
            if !matches!(
                &inner.reconnect,
                ReconnectState::Background { generation: active, .. } if *active == generation
            ) {
                return;
            }
            inner.reconnect = ReconnectState::Idle;
            if gave_up.is_some() {
                inner.take_reconnect_waiters(|asked| asked <= generation)
            } else {
                Vec::new()
            }
        };
        self.notify.notify_waiters();
        settle_gave_up(failed, gave_up);
    }
}

impl Inner {
    fn take_reconnect_waiters(&mut self, answered: impl Fn(u64) -> bool) -> Vec<ReconnectWaiter> {
        let (taken, kept) = std::mem::take(&mut self.reconnect_waiters)
            .into_iter()
            .partition(|waiter| answered(waiter.generation));
        self.reconnect_waiters = kept;
        taken
    }
}

fn settle_gave_up(waiters: Vec<ReconnectWaiter>, gave_up: Option<ReconnectError>) {
    if let Some(gave_up) = gave_up {
        for waiter in waiters {
            waiter.settle(Err(gave_up.clone()));
        }
    }
}

pub(super) fn is_reconnect_transient(err: &ConsumerError) -> bool {
    if let ConsumerError::Connect { source, .. } = err {
        if let Some(claim) = source
            .get_ref()
            .and_then(|source| source.downcast_ref::<crate::ClaimError>())
        {
            return matches!(claim, crate::ClaimError::Refused { code } if error_codes::is_retryable_claim(code));
        }
    }
    match err {
        ConsumerError::Connect { source, .. } => matches!(
            source.kind(),
            io::ErrorKind::ConnectionRefused
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::TimedOut
                | io::ErrorKind::NotConnected
                | io::ErrorKind::AddrNotAvailable
        ),
        ConsumerError::ConnectionFile { source, .. } => match source {
            ConnectionFileError::Io { source, .. } => source.kind() == io::ErrorKind::NotFound,
            _ => false,
        },
        // Auth failure is transient during reconnect: the daemon rotates its key
        // on every restart, and with a fixed port a client racing the restart can
        // read the pre-rotation connection file yet still connect — the proof
        // mismatch then means "stale key mid-rotation", not "impostor". Each
        // retry re-reads the connection file to pick up the rotated key. The
        // server still has to prove it knows that key before the client sends
        // its own proof. First-connect auth failures stay permanent: connect()
        // surfaces them directly without entering the reconnect classifier.
        ConsumerError::Auth { .. } => true,
        ConsumerError::Discovery { .. }
        | ConsumerError::NoEndpoint { .. }
        | ConsumerError::Closed => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reconnect_stops_after_terminal_claim_refusal() {
        let shared = reconnecting_consumer();
        let mut attempts = 0;
        let result = shared
            .reconnect_with(1, || {
                attempts += 1;
                std::future::ready(Err(ConsumerError::claim(crate::ClaimError::Refused {
                    code: error_codes::CLAIM_MINT_NOT_ALLOWED.into(),
                })))
            })
            .await;
        assert!(
            matches!(result, Err(ConsumerError::Connect { source, .. }) if matches!(
                source.get_ref().and_then(|error| error.downcast_ref::<crate::ClaimError>()),
                Some(crate::ClaimError::Refused { code }) if code == error_codes::CLAIM_MINT_NOT_ALLOWED
            ))
        );
        assert_eq!(attempts, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_retries_an_ordinary_connection_refused() {
        let shared = reconnecting_consumer();
        let mut attempts = 0;
        let result = shared
            .reconnect_with(1, || {
                attempts += 1;
                std::future::ready(Err(if attempts == 1 {
                    ConsumerError::Connect {
                        path: PathBuf::new(),
                        endpoint: "test listener".into(),
                        source: io::ErrorKind::ConnectionRefused.into(),
                    }
                } else {
                    ConsumerError::NoEndpoint {
                        path: "second attempt".into(),
                    }
                }))
            })
            .await;
        assert!(
            matches!(result, Err(ConsumerError::NoEndpoint { path }) if path == Path::new("second attempt"))
        );
        assert_eq!(attempts, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_gets_the_full_number_of_attempts() {
        let shared = reconnecting_consumer();
        let max = shared.opts.reconnect_backoff.max_attempts;
        let mut attempts = 0;
        let result = shared
            .reconnect_with(1, || {
                attempts += 1;
                if attempts == max {
                    // Someone asks while the last allowed attempt is failing.
                    shared.lock_inner().reconnect_requests += 1;
                }
                std::future::ready(Err(ConsumerError::Connect {
                    path: PathBuf::new(),
                    endpoint: "test listener".into(),
                    source: io::ErrorKind::ConnectionRefused.into(),
                }))
            })
            .await;
        assert!(result.is_err());
        // That failure counts as the first one after the request.
        assert_eq!(attempts, 2 * max - 1);
    }

    fn reconnecting_consumer() -> Arc<Shared> {
        let shared = Arc::new(Shared::with_transport(
            PathBuf::new(),
            ConsumerOptions::default(),
            ConsumerTransport::Tcp,
        ));
        shared.lock_inner().reconnect = ReconnectState::Inline { generation: 1 };
        shared
    }
}
