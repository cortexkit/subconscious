use super::*;

/// A library-assigned wire correlation id, unique within its connection.
pub type CorrelationId = u64;

/// A request body validated before a caller-owned database transaction records
/// the send and its correlation id.
#[derive(Debug)]
pub struct RequestBody(Frame);

impl RequestBody {
    /// Validate the body using the same size checks as an ordinary request.
    pub fn new(body: Vec<u8>) -> Result<Self, CallError> {
        Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            0,
            body,
        )
        .map(Self)
        .map_err(CallError::from)
    }
}

/// Route credit, writer capacity and a correlation id reserved for one request.
///
/// Dropping this value without calling [`Self::send`] sends nothing and releases
/// both the route credit and the writer slot.
#[must_use = "dropping a reservation releases it without sending"]
pub struct RequestReservation {
    writer: mpsc::OwnedPermit<WriteCommand>,
    key: PendingKey,
    reply: PendingCallReply,
}

impl RequestReservation {
    /// The id already assigned to this request, also returned by [`Self::send`].
    pub fn correlation_id(&self) -> CorrelationId {
        self.key.corr
    }

    /// Synchronously hand the request to the connection's writer queue.
    /// No reply polling or socket I/O happens here.
    ///
    /// Queued is not on the wire. If the connection fails after queuing, before
    /// or after writing, `PendingReply` returns the same connection-loss errors
    /// as [`SubcConsumer::request`]. A connection-loss error alone does not tell
    /// you whether the module saw the request; include your own idempotency key
    /// in the body for safe retries when the outcome is uncertain. If the route
    /// closed since reservation, the writer skips the frame and the reply
    /// returns the same closed-route error as an ordinary unwritten request.
    ///
    /// Only `opts.priority` and `opts.admission_class` apply to this already-open
    /// route. The deadline supplied to [`SubcConsumer::reserve`] governs the
    /// entire request, including the reply; `opts.timeout` does not replace it.
    /// A non-`None` `opts.scope` is an argument error returned by the reply,
    /// without queuing a frame. Select the scope when opening the route instead.
    /// Use [`Self::send_with_reply`] to inspect the reply's binary flag.
    pub fn send(self, body: RequestBody, opts: CallOptions) -> (CorrelationId, PendingReply) {
        let (corr, reply) = self.send_with_reply(body, false, opts);
        (corr, PendingReply { reply })
    }

    /// Like [`Self::send`], but retains the reply's binary flag even for an
    /// unframed request. Set `binary` only if `body` is already encoded as a
    /// framed request.
    ///
    /// This queues at most one request on the reserved route. It never reopens
    /// a route or resends, so an authorization check made against the provider
    /// at route open cannot be reused for a different provider. If the route
    /// closes after sending and before a terminal reply, the error is
    /// [`CallError::OutcomeUnknown`].
    pub fn send_with_reply(
        self,
        body: RequestBody,
        binary: bool,
        opts: CallOptions,
    ) -> (CorrelationId, PendingCallReply) {
        if let Err(err) = opts.reject_scope() {
            return (
                self.key.corr,
                PendingCallReply {
                    future: Box::pin(async move { Err(err) }),
                },
            );
        }
        let mut frame = body.0;
        frame.header.channel = self.key.channel;
        frame.header.epoch = self.key.epoch;
        frame.header.corr = self.key.corr;
        frame.header.flags =
            Flags::new(binary, opts.priority, false).with_admission_class(opts.admission_class);
        self.writer.send(WriteCommand {
            frame,
            pending: Some(self.key),
        });
        (self.key.corr, self.reply)
    }
}

/// The reply to a reserved request, with the same result as
/// [`SubcConsumer::request`]. Dropping it stops waiting. On negotiated routes a
/// written request keeps its credit until a wire terminal or route close. The
/// writer skips a queued frame if its reply was dropped before dequeue, but
/// dropping the reply cannot recall a frame already dequeued.
#[must_use = "the reply must be awaited to observe the request outcome"]
pub struct PendingReply {
    reply: PendingCallReply,
}

impl Future for PendingReply {
    type Output = Result<Vec<u8>, CallError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.reply)
            .poll(cx)
            .map(|result| result.map(CallReply::into_body))
    }
}

/// The flag-preserving reply to [`RequestReservation::send_with_reply`].
/// Dropping it behaves the same as dropping a [`PendingReply`].
#[must_use = "the reply must be awaited to observe the request outcome"]
pub struct PendingCallReply {
    future: Pin<Box<dyn Future<Output = Result<CallReply, CallError>> + Send>>,
}

impl Future for PendingCallReply {
    type Output = Result<CallReply, CallError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.future.as_mut().poll(cx)
    }
}

impl SubcConsumer {
    /// Reserve an ordinary request on an already-open route. A caller recording
    /// sends in its own database (for example, SQLite) must await this method
    /// before opening its transaction, so no write lock is held across a wait.
    /// First validate the body with
    /// [`RequestBody::new`], then await `reserve`, then call
    /// [`RequestReservation::send`] or [`RequestReservation::send_with_reply`]
    /// inside the transaction without awaiting.
    ///
    /// Checks the route, waits for route credit and writer capacity, and assigns
    /// a correlation id. `deadline` is an absolute Tokio deadline for reservation
    /// and the eventual reply. No frame is queued until `send` is called.
    pub async fn reserve(
        &self,
        route: &RouteHandle,
        deadline: Instant,
    ) -> Result<RequestReservation, CallError> {
        let state = self.shared.route_state(*route)?;
        let permit = state.acquire(false, deadline, None).await?;
        let writer = self
            .shared
            .lock_inner()
            .writer
            .clone()
            .ok_or_else(|| CallError::not_sent("subc connection is down before send"))?;
        let writer = match timeout_at(deadline, writer.reserve_owned()).await {
            Ok(Ok(writer)) => writer,
            Ok(Err(_)) => return Err(CallError::not_sent("writer task closed before reservation")),
            Err(_) => {
                return Err(CallError::not_sent_with_cause(
                    "call deadline elapsed waiting for writer capacity",
                    NotSentCause::WriterCapacity,
                ));
            }
        };
        if Instant::now() >= deadline {
            return Err(CallError::not_sent(
                "call deadline elapsed before request was sent",
            ));
        }
        let (tx, rx) = oneshot::channel();
        let (key, _) = self
            .shared
            .allocate_request(Some(*route), route.channel, route.epoch)?;
        {
            let mut inner = self.shared.lock_inner();
            if inner.closed || inner.generation != key.generation || inner.writer.is_none() {
                return Err(CallError::not_sent(
                    "connection changed before request registration",
                ));
            }
            if inner.route_epochs.get(&route.channel) != Some(route)
                || inner.retired_routes.contains(route)
            {
                return Err(CallError::StaleRouteHandle(*route));
            }
            // Register before returning so route/connection teardown can settle
            // the reply even when it races the later synchronous queue handoff.
            let mut entry = PendingEntry::unary(tx, false, None, None);
            entry.send_deadline = Some(deadline);
            inner.pending.insert(key, entry);
            if state.opted_in {
                inner.wire_slots.insert(key, Arc::clone(&permit));
            }
        }
        let registration = PendingRegistration::new(Arc::clone(&self.shared), key, false);
        let trusted = self.shared.trusts_origin_of(route);
        let shared = Arc::clone(&self.shared);
        let reply = PendingCallReply {
            future: Box::pin(async move {
                let _permit = permit;
                shared
                    .wait_for_reply(registration, rx, deadline)
                    .await?
                    .into_pinned_reply(state.opted_in, trusted)
            }),
        };
        Ok(RequestReservation { writer, key, reply })
    }
}
