mod doctor;

use std::{ffi::OsStr, path::PathBuf, process::ExitCode};

const USAGE: &str =
    "usage: ck-nats-server --version | -c <server.conf> --subc <connection file> [--engine <path>]";

fn arguments() -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let mut config = None;
    let mut engine = None;
    let mut connection = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-c" | "--config") => {
                config = Some(PathBuf::from(args.next().ok_or("missing config path")?))
            }
            Some("--engine") => {
                engine = Some(PathBuf::from(args.next().ok_or("missing engine path")?))
            }
            Some("--subc") => {
                connection = Some(PathBuf::from(
                    args.next().ok_or("missing subc connection path")?,
                ));
            }
            _ => return Err(format!("unknown argument: {}", arg.to_string_lossy())),
        }
    }
    let config = config.ok_or(USAGE)?;
    let engine = match engine {
        Some(path) => path,
        None => default_engine().map_err(|e| e.to_string())?,
    };
    Ok((
        config,
        engine,
        connection.ok_or("--subc <connection file> is required")?,
    ))
}

fn default_engine() -> std::io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name(if cfg!(windows) {
        "ck-nats-engine.exe"
    } else {
        "ck-nats-engine"
    }))
}

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("doctor")) {
        return doctor::run();
    }
    // The engine inherits this, so its message store is private, too.
    subc_os::keep_new_files_private();
    serve();
    ExitCode::SUCCESS
}

#[tokio::main]
async fn serve() {
    if std::env::args_os().any(|arg| arg == "--version") {
        println!("ck-nats-server {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if std::env::args_os().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return;
    }
    let result = async {
        let (config, engine, connection) = arguments()?;
        // Consume the launch-secret pipe before the engine can inherit it.
        subc_client_rs::launch_nonce().map_err(|e| e.to_string())?;
        ck_nats_server::run(config, engine, connection).await
    }
    .await;
    if let Err(error) = result {
        eprintln!("ck-nats-server: {error}\n{USAGE}");
        std::process::exit(1);
    }
}
