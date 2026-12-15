#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use std::{io, process::ExitCode};

fn main() -> ExitCode {
    match ck_menu::control::run(std::env::args_os().skip(1), io::stdout(), ck_menu::app::run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ck-menu: {}", error.reason);
            ExitCode::from(error.exit)
        }
    }
}
