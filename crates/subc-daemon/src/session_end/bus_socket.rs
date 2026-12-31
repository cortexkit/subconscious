use std::{
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    sync::Arc,
};

use async_io::Async;
use rustix::net::{recvmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags};
use zbus::connection::{
    socket::{BoxedSplit, ReadHalf, Socket, Split},
    Builder,
};
use zbus::Connection;

pub(super) async fn connect(path: &Path) -> zbus::Result<Connection> {
    let stream = Async::<UnixStream>::connect(path).await?;
    let (read, write) = stream.split().take();
    let socket: BoxedSplit = Split::new(Box::new(CloexecReader(read)), Box::new(write));
    Builder::socket(socket).build().await
}

// zbus receives descriptors without MSG_CMSG_CLOEXEC. Remove this adapter once
// zbus sets the flag itself, so a concurrent spawn or exec cannot inherit a
// descriptor between receiving it and setting close-on-exec.
#[derive(Debug)]
struct CloexecReader(Arc<Async<UnixStream>>);

#[async_trait::async_trait]
impl ReadHalf for CloexecReader {
    async fn recvmsg(&mut self, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        self.0.read_with(|socket| receive(socket, buf)).await
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

fn receive(socket: &UnixStream, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    // Linux permits up to 253 descriptors in a single SCM_RIGHTS message.
    let mut buffer = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(253))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut buffer);
    let message = loop {
        match recvmsg(
            socket,
            &mut [IoSliceMut::new(buf)],
            &mut ancillary,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Err(rustix::io::Errno::INTR) => continue,
            result => break result?,
        }
    };
    if message.flags.contains(ReturnFlags::CTRUNC) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated D-Bus ancillary data",
        ));
    }
    let mut fds = Vec::new();
    for data in ancillary.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = data {
            fds.extend(rights);
        }
    }
    Ok((message.bytes, fds))
}

#[cfg(test)]
mod tests {
    use std::{io::IoSlice, os::fd::AsFd};

    use rustix::{
        io::{fcntl_getfd, FdFlags},
        net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags},
    };

    use super::*;

    #[test]
    fn received_descriptor_is_cloexec_before_deserialization() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        let sent = [sender.as_fd()];
        assert!(ancillary.push(SendAncillaryMessage::ScmRights(&sent)));
        assert_eq!(
            sendmsg(
                &sender,
                &[IoSlice::new(b"x")],
                &mut ancillary,
                SendFlags::empty()
            )
            .unwrap(),
            1
        );
        let (size, fds) = receive(&receiver, &mut [0u8]).unwrap();
        assert_eq!(size, 1);
        let [fd] = fds.as_slice() else {
            panic!("expected one received descriptor")
        };
        assert!(fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC));
    }
}
