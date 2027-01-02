use std::{
    ffi::OsString,
    io::{Read, Write},
    net::TcpStream,
    time::Duration,
};

pub fn hold(args: &[OsString]) {
    if !args
        .first()
        .is_some_and(|arg| arg == "__disclaim-exec" || arg == "__disclaim-exec-suspended")
        || args.len() < 3
    {
        return;
    }
    let Some(address) = std::env::var_os("SUBC_TEST_PRIVACY_EXEC_BARRIER") else {
        return;
    };
    // Keep the real trampoline image and its acknowledgement pipe open while
    // the test runs the CLI. This socket closes before the real exec path.
    let mut socket = TcpStream::connect(address.to_str().unwrap()).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    socket.write_all(&std::process::id().to_ne_bytes()).unwrap();
    let mut release = [0];
    socket.read_exact(&mut release).unwrap();
    assert_eq!(&release, b"X");
}
