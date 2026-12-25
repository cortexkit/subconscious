//! Native launch behaviors for configuration-gate tests. Built only with test-support.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::time::Duration;

fn sleep_forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(600));
    }
}

fn wait_for(path: &str) {
    while !Path::new(path).exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn log(path: &str, value: &str) {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(value.as_bytes())
        .unwrap();
}

fn exec_sleep() -> ! {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        panic!(
            "exec sleep failed: {}",
            std::process::Command::new("/bin/sleep").arg("600").exec()
        );
    }
    #[cfg(not(unix))]
    panic!("exec-sleep is a Unix-only fixture mode");
}

/// Starts a child that sleeps, and waits for it.
fn parent_of_sleep() {
    subc_os::child_spawn::status(std::process::Command::new("/bin/sleep").arg("600"))
        .expect("a child that sleeps");
}

/// Connect the test, which listens at `t`, with the service at `s`, so that
/// the service sees this process at the other end.
#[cfg(unix)]
fn relay(dir: &Path) -> ! {
    use std::os::unix::net::UnixStream;
    let connect = |name: &str| loop {
        match UnixStream::connect(dir.join(name)) {
            Ok(stream) => return stream,
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    File::create(dir.join("started")).unwrap();
    let (mut test, mut service) = (connect("t"), connect("s"));
    let (mut from_test, mut to_service) = (test.try_clone().unwrap(), service.try_clone().unwrap());
    std::thread::spawn(move || std::io::copy(&mut from_test, &mut to_service));
    let _ = std::io::copy(&mut service, &mut test);
    sleep_forever()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // A module of the standard installation gets no arguments.
    match args.first().map_or("sleep", String::as_str) {
        "sleep" => sleep_forever(),
        "exit23" => std::process::exit(23),
        "exit17" => std::process::exit(17),
        "exit121" => std::process::exit(121),
        "exec-sleep" => exec_sleep(),
        "parent-of-sleep" => parent_of_sleep(),
        #[cfg(unix)]
        "relay" => relay(Path::new(&args[1])),
        "wait-exec" => {
            wait_for(&args[1]);
            exec_sleep();
        }
        "mark-first-exit23" => {
            log(&args[2], "started\n");
            if !Path::new(&args[1]).exists() {
                File::create(&args[1]).unwrap();
                std::process::exit(23);
            }
            sleep_forever();
        }
        "fifo-exit23" => {
            log(&args[2], "started\n");
            let mut release = String::new();
            BufReader::new(File::open(&args[1]).unwrap())
                .read_line(&mut release)
                .unwrap();
            std::process::exit(23);
        }
        "mark-wait-exit0" => {
            log(&args[2], "started\n");
            wait_for(&args[1]);
        }
        "mark-sleep" => {
            log(&args[2], "started\n");
            sleep_forever();
        }
        // Hides its program file from its parent, as a program with secrets does.
        #[cfg(target_os = "linux")]
        "hide-sleep" => {
            use rustix::process::{set_dumpable_behavior, DumpableBehavior};
            wait_for(&args[1]);
            set_dumpable_behavior(DumpableBehavior::NotDumpable).unwrap();
            log(&args[2], "hidden\n");
            sleep_forever();
        }
        "pid-sleep" => {
            log(&args[2], &format!("{}\n", std::process::id()));
            sleep_forever();
        }
        // A bare number behaves like `sleep <seconds>`. Tests that need a
        // copyable stand-in program use this rather than copying /bin/sleep:
        // on systems whose coreutils is one multi-call binary, a copy of
        // /bin/sleep picks its utility from its new file name and fails.
        seconds if seconds.parse::<u64>().is_ok() => {
            std::thread::sleep(Duration::from_secs(seconds.parse().unwrap()));
        }
        mode => panic!("unknown fixture mode: {mode}"),
    }
}
