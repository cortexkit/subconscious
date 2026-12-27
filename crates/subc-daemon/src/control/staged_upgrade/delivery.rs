use super::{
    review::{PrepareReview, ReviewOptions, ReviewedPrepare},
    ControlHandler, PrepareTask, Reservation,
};
use crate::{
    control::{control_response_body_frame, upgrade_in_place::prepare_image::PrepareBoot},
    operator_confirm::{staged_upgrade::Clock, Outcome, Reason, StagedApprovalRefusal},
    router::{RouteCtx, RouterError},
    supervise::handover::HexBytes,
    write_frame, Frame, FrameIoError,
};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use subc_control::{DaemonCommitUpgradeRequest, DaemonPrepareUpgradeReply};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt, BufWriter},
    time::{sleep_until, timeout_at, Instant},
};

#[derive(Clone, Debug)]
struct Deadline {
    clock: Clock,
    expires: u64,
    timer: Instant,
}

impl Deadline {
    fn new(clock: Clock, expires: u64) -> Option<Self> {
        let start = Instant::now();
        let remaining = expires.checked_sub(clock.now()?)?;
        Some(Self {
            clock,
            expires,
            timer: start.checked_add(Duration::from_nanos(remaining))?,
        })
    }

    fn is_live(&self) -> bool {
        self.clock.now().is_some_and(|now| now < self.expires) && Instant::now() < self.timer
    }
}

#[derive(Debug)]
pub(super) struct Approved {
    reply: DaemonPrepareUpgradeReply,
    pub(super) boot: PrepareBoot,
    /// A release that nobody was asked about.
    pub(super) unasked: bool,
    deadline: Deadline,
}

impl Approved {
    pub(super) fn is_live(&self) -> bool {
        self.deadline.is_live()
    }

    pub(super) fn matches(&self, request: &DaemonCommitUpgradeRequest) -> bool {
        self.is_live()
            && self.reply.attempt_id() == request.attempt_id()
            && self.reply.executable_sha256() == request.executable_sha256()
    }
}

/// A queued approval may outlive its sender. Only its reservation can release
/// the grant on failure; once a write starts, failure poisons the whole stream.
#[derive(Debug)]
pub(crate) struct QueuedApproval {
    reservation: Option<Reservation>,
    deadline: Deadline,
}

impl Drop for QueuedApproval {
    fn drop(&mut self) {
        if let Some(reservation) = &self.reservation {
            reservation.release();
        }
    }
}

/// Bypass the buffer for the approval so that waiting for the first socket
/// write never leaves approval bytes buffered and immune to revocation.
struct ApprovalSocket<'a, W> {
    socket: &'a mut W,
    reservation: &'a Reservation,
    deadline: &'a Deadline,
    started: bool,
    skipped: bool,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ApprovalSocket<'_, W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.started {
            if !this.deadline.is_live() {
                return Poll::Ready(Err(write_expired()));
            }
            return Pin::new(&mut *this.socket).poll_write(cx, bytes);
        }
        // Serialize the first socket write with revocation. A Pending poll
        // wrote nothing, so check the reservation again when readiness wakes us.
        let mut state = this.reservation.owner.lock();
        state.expire();
        if !this.reservation.owns(&state) {
            this.skipped = true;
            return Poll::Ready(Err(io::Error::other(
                "staged approval revoked before write",
            )));
        }
        let result = Pin::new(&mut *this.socket).poll_write(cx, bytes);
        this.started = result.is_ready();
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.deadline.is_live() {
            return Poll::Ready(Err(write_expired()));
        }
        Pin::new(&mut *this.socket).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().socket).poll_shutdown(cx)
    }
}

fn write_expired() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "staged approval write expired")
}

impl QueuedApproval {
    pub(crate) async fn write<W: AsyncWrite + Unpin>(
        mut self,
        writer: &mut BufWriter<W>,
        frame: &Frame,
    ) -> Result<bool, FrameIoError> {
        if !self.deadline.is_live() {
            return Ok(false);
        }
        // Flush earlier frames separately. A queued approval may be revoked
        // while the writer is blocked on those bytes. The approval's deadline
        // covers this flush too, or a peer that stopped reading could hold the
        // writer here long after the approval expired.
        if !writer.buffer().is_empty() {
            let flushed = timeout_at(self.deadline.timer, writer.flush())
                .await
                .unwrap_or_else(|_| Err(write_expired()));
            if let Err(error) = flushed {
                return Err(self.end_stream(error));
            }
        }
        let reservation = self.reservation.as_ref().expect("queued approval owner");
        let mut socket = ApprovalSocket {
            socket: writer.get_mut(),
            reservation,
            deadline: &self.deadline,
            started: false,
            skipped: false,
        };
        let write = async {
            write_frame(&mut socket, frame).await?;
            socket.flush().await.map_err(FrameIoError::Io)
        };
        let result = match timeout_at(self.deadline.timer, write).await {
            Ok(Ok(())) if self.deadline.is_live() => Ok(true),
            Ok(Err(_)) if socket.skipped => Ok(false),
            Ok(Err(error)) => Err(error),
            Ok(Ok(())) | Err(_) => Err(FrameIoError::Io(write_expired())),
        };
        match result {
            Ok(true) => self.reservation = None,
            Ok(false) => (),
            Err(_) => self.close_stream(),
        }
        result
    }

    fn end_stream(&self, error: io::Error) -> FrameIoError {
        self.close_stream();
        FrameIoError::Io(error)
    }

    /// The peer might have received a partial frame, or stopped reading. Do not
    /// write anything else or leave the read half of this stream active.
    fn close_stream(&self) {
        if let Some(reservation) = &self.reservation {
            reservation.owner.close();
            reservation.owner.1.notify_one();
        }
    }
}

impl Reservation {
    pub(super) fn approve(
        &self,
        reviewed: ReviewedPrepare,
        clock: Clock,
    ) -> Result<(DaemonPrepareUpgradeReply, QueuedApproval), StagedApprovalRefusal> {
        let mut state = self.owner.lock();
        let expired = StagedApprovalRefusal::Expired;
        if !self.owns(&state) {
            return Err(expired);
        }
        let slot = state.slot.as_mut().expect("owned slot exists");
        let deadline = Deadline::new(clock, reviewed.expires_at_monotonic_ns)
            .filter(Deadline::is_live)
            .ok_or(expired)?;
        if slot.approved.is_some() {
            return Err(StagedApprovalRefusal::AlreadyApproved);
        }
        let mut random = [0; 16];
        getrandom::getrandom(&mut random).map_err(|_| StagedApprovalRefusal::Id)?;
        let reply = DaemonPrepareUpgradeReply::new(
            HexBytes(random).to_string(),
            reviewed.request.executable_sha256(),
            reviewed.expires_at_monotonic_ns,
        )
        .map_err(|_| StagedApprovalRefusal::Body)?;
        if !deadline.is_live() {
            return Err(expired);
        }
        slot.approved = Some(Approved {
            reply: reply.clone(),
            boot: reviewed.boot,
            unasked: reviewed.unasked,
            deadline: deadline.clone(),
        });
        Ok((
            reply,
            QueuedApproval {
                reservation: Some(self.clone()),
                deadline,
            },
        ))
    }
}

impl PrepareTask {
    pub(super) async fn deliver(
        &self,
        ctx: &RouteCtx,
        request: &Frame,
        reviewed: ReviewedPrepare,
        clock: Clock,
    ) -> Result<(), RouterError> {
        let (reply, approval) = match self.0.approve(reviewed, clock) {
            Ok(approved) => approved,
            Err(reason) => {
                return ctx
                    .egress
                    .send(Outcome::unavailable(Reason::StagedUpgrade(reason)).frame(request))
                    .await
            }
        };
        let timer = approval.deadline.timer;
        let frame = control_response_body_frame(request, &reply, "daemon upgrade approval")?;
        if let Ok(Ok(())) =
            timeout_at(timer, ctx.egress.send_staged_approval(frame, approval)).await
        {
            // Keep the reservation owner alive until expiry, cancellation or
            // consumption. A flush acknowledgement never changes the slot.
            sleep_until(timer).await;
        }
        Ok(())
    }
}

impl ControlHandler {
    pub(super) async fn review_and_deliver_staged_prepare(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        task: &PrepareTask,
    ) -> Result<(), RouterError> {
        let options = ReviewOptions::default();
        match self
            .review_staged_prepare(ctx, &frame, task, &options)
            .await?
        {
            PrepareReview::Reviewed(reviewed) => {
                task.deliver(ctx, &frame, reviewed, options.clock).await
            }
            PrepareReview::Refused(reply) => ctx.egress.send(reply).await,
        }
    }
}
