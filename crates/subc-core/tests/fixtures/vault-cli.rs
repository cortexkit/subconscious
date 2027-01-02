#![forbid(unsafe_code)]

#[path = "message-bus.rs"]
mod message_bus;

use std::{fs, path::Path};

use message_bus::{
    bus_env, public_half, ACCOUNT_ID, BUS_VERSION, SIGNER_ID, SYSACCOUNT_ID, VAULT_VERSION,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use subc_core::setup::bus::{ceremony_testing, CeremonyKeys};

pub fn main() {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if let Some(folder) = std::env::var_os("CK_TEST_VAULT_PASSWORD") {
        if let Some(code) = password_vault(Path::new(&folder), &args) {
            std::process::exit(code);
        }
    }
    let flag = |name: &str| {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].as_str())
    };
    match args.first().map(String::as_str) {
        Some("--version") => {
            let path = std::env::current_exe().unwrap();
            match path.file_stem().and_then(|stem| stem.to_str()) {
                Some("ck-bus") => println!("ck-bus {BUS_VERSION}"),
                Some("ck-claustrum") => println!("ck-claustrum {VAULT_VERSION}"),
                Some("ck-mc") => {
                    let image = fs::read(&path).unwrap();
                    let tag = image
                        .rsplit(|byte| *byte == b'\n')
                        .next()
                        .unwrap()
                        .strip_prefix(b"ck-test-release:")
                        .expect("ck-mc fixture release tag");
                    println!("ck-mc {}", std::str::from_utf8(tag).unwrap());
                }
                _ => {
                    // A copy can stand for another version.
                    let image = fs::read(&path).unwrap();
                    let last = image.rsplit(|byte| *byte == b'\n').next();
                    let version = last
                        .and_then(|line| line.strip_prefix(b"ck-auth-version:"))
                        .and_then(|version| std::str::from_utf8(version).ok());
                    println!("ck-auth {}", version.unwrap_or(VAULT_VERSION));
                }
            }
        }
        Some("open-store") => {
            fs::File::open(&args[1]).unwrap();
        }
        Some("bootstrap") => {
            if let Some(path) = flag("--key-path") {
                let key = fs::read_to_string(path).unwrap_or_default();
                if key == "no key\n" {
                    // The vault's own words for a file that holds something else.
                    eprintln!("error: master key: stored key material is invalid: expected 64 hex chars, got {}", key.trim().len());
                    std::process::exit(4);
                }
                fs::write(path, b"fixture vault key").unwrap();
            }
        }
        Some("key") if args.get(1).is_some_and(|verb| verb == "status") => {
            let Some(status) = std::env::var_os("CK_TEST_VAULT_KEY_STATUS") else {
                std::process::exit(2);
            };
            if args.iter().any(|arg| arg == "--json") {
                println!("{}", status.to_string_lossy());
            } else {
                println!("The system key store could not be opened.");
            }
        }
        Some("grant") => {
            if std::env::var_os("CK_TEST_VAULT_REFUSE_GRANT").is_some() {
                eprintln!("The system key store could not be opened.");
                std::process::exit(4);
            }
            println!("already granted (no change)");
        }
        Some("list") => {
            let credentials = [SIGNER_ID, SYSACCOUNT_ID, ACCOUNT_ID, "signing:msgsig"]
                .map(|id| json!({"id": id, "state": "active"}));
            println!("{}", json!({"v":1, "credentials": credentials}));
        }
        Some("mint-kem-key") => {
            println!("created {}", flag("--id").expect("key id"));
        }
        Some("mint-signing-key") if flag("--id") == Some("signing:agent-assertion:1") => {
            println!("created signing:agent-assertion:1");
        }
        Some("mint-signing-key" | "public-key") => {
            let id = flag("--id").expect("key id");
            if args[0] == "mint-signing-key" {
                println!("created {id}");
            }
            let half = public_half(id);
            let key_id = public_key_id_for_hex(&half);
            println!("public_key_hex {half}\nkey_id {key_id}");
        }
        Some("install-plan") => {
            let nats = Path::new(flag("--nats-dir").expect("NATS directory"));
            if nats.join("operator.jwt").is_file() {
                println!("{}", json!({"status":"no ceremony needed"}));
                return;
            }
            let ceremony = nats.join("ceremony");
            fs::create_dir_all(&ceremony).unwrap();
            let account = ceremony_testing::account_id(&ceremony_testing::SYSTEM_ACCOUNT_KEY);
            fs::write(nats.join("system_account"), &account).unwrap();
            let [operator, system] = ceremony_testing::claims(&CeremonyKeys {
                root_pub: flag("--root-pub").expect("root public key"),
                signer_pub: flag("--signer-pub").expect("signer public key"),
                sysaccount_pub: flag("--sysaccount-pub").expect("system account signing key"),
                system_account: &account,
            })
            .map(|claims| ceremony_testing::signing_input(&claims.to_string()));
            let payloads = [("operator", operator), ("system_account", system)].map(|(kind, input)| {
                let path = ceremony.join(format!("{kind}.input"));
                fs::write(&path, &input).unwrap();
                json!({"payload":kind, "path":path, "sha256":format!("{:x}", Sha256::digest(&input))})
            });
            println!(
                "{}",
                json!({"status":"ceremony needed", "payloads": payloads})
            );
        }
        Some("install-apply") => {
            let nats = Path::new(flag("--nats-dir").expect("NATS directory"));
            let port = flag("--port").unwrap_or("14222");
            if !nats.join("operator.jwt").is_file() {
                assert!(flag("--operator-sig").is_some() && flag("--sysaccount-sig").is_some());
                fs::write(nats.join("operator.jwt"), b"fixture operator JWT").unwrap();
                let monitor = flag("--monitor-port").unwrap_or("18222");
                fs::write(nats.join("server.conf"), format!(
                    "# Written by `ck-bus install-apply`; re-run it rather than editing this file.\nlisten: \"127.0.0.1:{port}\"\nhttp: \"127.0.0.1:{monitor}\"\n",
                )).unwrap();
                fs::write(nats.join("system_account"), b"fixture-system-account").unwrap();
            }
            let mut env = bus_env(nats);
            env["CKBUS_NATS_URL"] = json!(format!("nats://127.0.0.1:{port}"));
            println!("{}", json!({"status":"applied", "env":env}));
        }
        _ => std::process::exit(2),
    }
}

/// A vault that has only a password for its key. It writes down in `folder` how
/// it was called and what it read. `None` leaves the call to the usual fixture.
fn password_vault(folder: &Path, args: &[String]) -> Option<i32> {
    let read = || {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        // A careless program that repeats its input.
        println!("{line}");
        eprintln!("{line}");
        line
    };
    let add = |name: &str, line: &str| {
        let path = folder.join(name);
        let before = fs::read_to_string(&path).unwrap_or_default();
        fs::write(path, format!("{before}{line}")).unwrap();
    };
    let call = args.join(" ");
    if call == "--ck-domain" {
        // So that `ck auth` runs this program.
        println!("Manage the vault");
        return Some(0);
    }
    if !folder.exists() {
        // Setup from the beginning finds no vault here.
        fs::create_dir_all(folder).unwrap();
    }
    let code = match call.as_str() {
        // A vault that has its key is provisioned, also while it is locked.
        "bootstrap" if folder.join("chosen").exists() => 0,
        "bootstrap" => 50,
        "bootstrap --check --json" => {
            let existing = folder.join("chosen").exists();
            println!(
                "{}",
                json!({"key_source": "password", "existing": existing, "why": "No keyring is open."})
            );
            0
        }
        "bootstrap --password-stdin" => {
            let password = read();
            if folder.join("chosen").exists() {
                0
            } else if password.trim_end_matches('\n').chars().count() < 12 {
                51
            } else {
                add("chosen", &password);
                add("open", "");
                0
            }
        }
        "bootstrap --replace-empty --password-stdin" => {
            let password = read();
            if folder.join("holds-something").exists() {
                53
            } else {
                fs::rename(folder.join("chosen"), folder.join("aside")).unwrap();
                add("chosen", &password);
                add("open", "");
                eprintln!(
                    "The empty vault that was here is now in `{}`.",
                    folder.join("aside").display()
                );
                0
            }
        }
        "unlock --password-stdin" => {
            let entered = read();
            add("entered", &entered);
            let right = fs::read_to_string(folder.join("chosen")).unwrap();
            if entered == right {
                add("open", "");
                0
            } else {
                52
            }
        }
        "key status --json" => {
            let mut status =
                json!({"key_source": "password", "open": folder.join("open").exists()});
            // An older vault doesn't say this.
            if let Ok(never_used) = fs::read_to_string(folder.join("never-used")) {
                status["never_used"] = (never_used == "true").into();
            }
            println!("{status}");
            0
        }
        _ => return None,
    };
    add("calls", &format!("{call}\n"));
    let environment = std::env::vars()
        .map(|(name, value)| format!("{name}={value}\n"))
        .collect::<String>();
    add("environment", &environment);
    Some(code)
}

fn public_key_id_for_hex(half: &str) -> String {
    let mut raw = [0u8; 32];
    for (index, byte) in raw.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&half[index * 2..index * 2 + 2], 16).unwrap();
    }
    format!("{:x}", Sha256::digest(raw))[..16].to_owned()
}
