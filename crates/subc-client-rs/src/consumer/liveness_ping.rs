//! The Ping that separates a slow reply from a dead connection.

use std::{future::Future, pin::Pin};

use futures_util::FutureExt as _;
use subc_protocol::{Flags, Frame, FrameType, Priority};
use tokio::sync::mpsc;

use super::WriteCommand;

/// Put a Ping into the writer's queue. When the queue is full, the Ping has its place in
/// line already, and the returned future ends once it is queued.
pub(super) fn queue(
    writer: mpsc::Sender<WriteCommand>,
    corr: u64,
) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
    let frame = Frame::build(
        FrameType::Ping,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        Vec::new(),
    )
    .expect("header-only PING is valid");
    let mut send = Box::pin(tokio::task::unconstrained(async move {
        let command = WriteCommand {
            frame,
            pending: None,
        };
        // A writer that is gone is a dead connection, which the silence shows.
        let _ = writer.send(command).await;
    }));
    // The first poll takes the place in the queue, or in line for it.
    let queued = send.as_mut().now_or_never().is_some();
    (!queued).then_some(send as Pin<Box<dyn Future<Output = ()> + Send>>)
}
