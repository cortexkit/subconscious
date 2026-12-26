#![forbid(unsafe_code)]

use std::io::Write;

fn main() {
    let first = std::env::args_os().nth(1);
    if first.as_deref() == Some("--ck-domain".as_ref()) {
        println!("example face");
        return;
    }
    #[cfg(windows)]
    if first.as_deref() == Some("wait-for-interrupt".as_ref()) {
        finish_after_interrupt();
    }
    std::io::stdout()
        .write_all(b"\x1b[31mface\x1b[0m\n{\"schema\":\"face/v9\",\"ok\":true}\n")
        .unwrap();
    std::io::stderr().write_all(b"face error\n").unwrap();
    std::process::exit(7);
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn finish_after_interrupt() -> ! {
    let mut interrupt = tokio::signal::windows::ctrl_c().unwrap();
    // The test console captures stderr while saving stdout separately.
    eprintln!("face ready for Ctrl-C");
    interrupt.recv().await.expect("receive Ctrl-C");
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    println!("face cleanup complete");
    std::process::exit(203);
}
