//! Setup saves the proxy that its terminal has in a variable, or else the fixed one in
//! the network settings of macOS or Windows. The service isn't started from this
//! terminal, and not every module reads the system's settings. So without the setting
//! `proxy`, its modules wouldn't know of the proxy and couldn't go online.

use std::{fs, io, path::Path};

use serde_json::json;
use subc_daemon::proxy_setting::{self, ProxySetting};

use super::{config::ConfigChange, Inventory, SetupBackend};
use crate::setup::{
    install_journal::bootstrap::FileRecovery,
    owner_control::protection::{Approval, SETTINGS_MOVED, WAITS},
    presentation,
    proxy::{Found, ToSave, SIGN_IN_ISNT_SAVED},
};

/// Said where a script would choose the proxy, for the terminal and for the app.
const SCRIPT: &str = "This computer uses a script to choose its proxy, and CortexKit can't use that yet. If its parts can't go online, ask your network's administrator for the proxy's address.";
const SCRIPT_IN_TERMINAL: &str = "Then set HTTPS_PROXY to it and run ck setup again.";
const SCRIPT_IN_APP: &str = "Then enter it in Alfonso: Settings, CortexKit service.";

/// A setting that this run is about to write.
pub(super) struct NewProxy {
    file: ConfigChange,
    pub(super) address: String,
    owner: &'static str,
}

/// Unit tests share their process with the proxy of the computer that runs them, so
/// they never look for one.
fn found() -> Found {
    if cfg!(test) {
        Found::Nothing
    } else {
        crate::setup::proxy::to_save()
    }
}

/// `None` if there is nothing to save. An existing proxy setting is the person's.
fn plan(path: &Path, found: impl FnOnce() -> Found) -> Result<Option<NewProxy>, String> {
    let setting = ProxySetting::in_file(path);
    if matches!(setting, Ok(Some(_))) {
        return Ok(None);
    }
    let proxy: ToSave = match found() {
        Found::Proxy(proxy) => proxy,
        Found::Nothing => return Ok(None),
        Found::Script => {
            let notice = |rest| presentation::SetupEvent::Notice {
                line: format!("{SCRIPT} {rest}"),
            };
            presentation::emit_with_stream(notice(SCRIPT_IN_TERMINAL), notice(SCRIPT_IN_APP));
            return Ok(None);
        }
    };
    // A broken file is only in the way of a proxy that could be saved.
    setting.map_err(|error| error.to_string())?;
    if proxy.has_sign_in {
        presentation::important(SIGN_IN_ISNT_SAVED);
        return Ok(None);
    }
    let address = proxy.address;
    if let Err(problem) = proxy_setting::check_address(&address) {
        presentation::log(format!("The proxy {address} isn't saved: it {problem}."));
        return Ok(None);
    }
    let before = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.to_string()),
    };
    let after = with_proxy(&before, &address, &proxy.direct)?;
    Ok(Some(NewProxy {
        file: ConfigChange {
            path: path.to_owned(),
            before,
            after,
        },
        address,
        owner: proxy.owner,
    }))
}

/// `text` with the proxy in it. The servers that somebody wrote into it before stay.
fn with_proxy(text: &str, address: &str, direct: &[String]) -> Result<String, String> {
    let mut document = if text.is_empty() { "{}\n" } else { text }.to_owned();
    let settings: serde_json::Value = serde_json::from_str(&subc_jsonc::jsonc_to_json(&document)?)
        .map_err(|error| error.to_string())?;
    let mut entries: Vec<String> = settings["proxy"]["direct"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.as_str()?.to_owned()))
        .collect();
    for entry in direct {
        if proxy_setting::is_always_direct(entry) || entries.contains(entry) {
            continue;
        }
        match proxy_setting::check_direct(entry) {
            Ok(()) if entries.len() < proxy_setting::DIRECT_LIMIT => entries.push(entry.clone()),
            Ok(()) => presentation::log(format!(
                "The exception {entry} for the proxy isn't saved: the setting is full."
            )),
            Err(problem) => presentation::log(format!(
                "The exception {entry:?} for the proxy isn't saved: it {problem}."
            )),
        }
    }
    if settings["proxy"].is_object() {
        subc_jsonc::set_member(&mut document, &["proxy", "address"], &json!(address))?;
        subc_jsonc::set_member(&mut document, &["proxy", "direct"], &json!(entries))?;
    } else {
        let proxy = json!({"address": address, "direct": entries});
        subc_jsonc::set_member(&mut document, &["proxy"], &proxy)?;
    }
    Ok(document)
}

impl NewProxy {
    /// Belongs to the open transaction, which takes it back if it fails.
    pub(super) fn write(&self, inventory: &mut Inventory) -> Result<(), String> {
        super::config::apply_recorded(&self.file, inventory)
    }

    /// `running` parts keep what they have until they start again.
    pub(super) fn announce(&self, running: bool) {
        let line = format!(
            "CortexKit's parts use the proxy {}, as {} does.",
            self.address, self.owner
        );
        if !running {
            presentation::important(line);
            return;
        }
        let notice = |rest| presentation::SetupEvent::Notice {
            line: format!("{line} {rest}"),
        };
        // The app shows no commands.
        presentation::emit_with_stream(
            notice("Those that run now use it after ck stack restart."),
            notice("Those that run now use it after their next start."),
        );
    }
}

impl SetupBackend {
    /// Call once in a run, because it can say why the proxy isn't saved.
    pub(super) fn plan_proxy_setting(&self) -> Option<NewProxy> {
        let path = self.paths.config_path.with_file_name("daemon.jsonc");
        plan(&path, found).unwrap_or_else(|error| {
            // The service and `ck doctor` name the mistake in the file.
            presentation::log(format!(
                "The proxy isn't saved, because {} can't be used: {error}",
                path.display()
            ));
            None
        })
    }

    /// Save the proxy in a transaction of its own, for a run that changes no part.
    pub(super) fn save_proxy_alone(&mut self, proxy: NewProxy) -> Result<(), String> {
        self.inventory.start_transaction()?;
        let refused = match proxy.write(&mut self.inventory) {
            Err(error) => Some(error),
            Ok(()) if !self.protection_is_on() => None,
            Ok(()) => {
                let control = self.module_control.clone();
                let question = question(&proxy.address);
                match control.map(|control| control.approve_files(Some(&question), &[])) {
                    None => Some("Nobody could be asked about the proxy.".into()),
                    Some(Approval::Refused(reason)) => Some(reason),
                    Some(Approval::SettingsMoved) => {
                        Some(format!("{SETTINGS_MOVED} Run ck setup again."))
                    }
                    Some(Approval::Waits) => {
                        self.inventory.commit_transaction(&mut FileRecovery)?;
                        presentation::important(WAITS);
                        return Ok(());
                    }
                    Some(Approval::Nothing | Approval::Approved { .. }) => None,
                }
            }
        };
        if let Some(reason) = refused {
            self.inventory
                .undo_transaction(&mut FileRecovery)
                .map_err(|undo| format!("{reason}; install recovery stopped: {undo}"))?;
            // Everything else of this run is as it should be.
            presentation::important(format!("{reason} The proxy wasn't saved."));
            return Ok(());
        }
        self.inventory.commit_transaction(&mut FileRecovery)?;
        proxy.announce(self.runtime_status.live);
        Ok(())
    }
}

/// What "Verify it's you" is about, announced before the service asks.
pub(super) fn question(address: &str) -> String {
    format!("Verify it's you to use the proxy {address} for CortexKit's connections.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(text: &[&str]) -> Vec<String> {
        text.iter().map(|entry| (*entry).to_owned()).collect()
    }

    const ADDRESS: &str = "http://proxy.example:8080";

    #[test]
    fn a_new_file_has_only_what_the_setting_takes_from_no_proxy() {
        let direct = entries(&[
            "localhost",
            "127.0.0.1",
            "*.local",
            "*",
            "http://a.example",
            "a.example",
            "a.example",
            "10.0.0.0/8",
        ]);
        let text = with_proxy("", ADDRESS, &direct).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            settings,
            json!({"proxy":{"address":ADDRESS, "direct":["a.example", "10.0.0.0/8"]}})
        );
        assert!(ProxySetting::in_settings(&settings).is_some());
    }

    #[test]
    fn what_stands_in_the_file_stays() {
        let text = "{\n  // Mine.\n  \"question_details\": true,\n  \"proxy\": {\"direct\": [\"mine.example\"]}\n}\n";
        let after = with_proxy(text, ADDRESS, &entries(&["a.example"])).unwrap();
        assert!(
            after.contains("// Mine.\n  \"question_details\": true"),
            "{after}"
        );
        let settings: serde_json::Value =
            serde_json::from_str(&subc_jsonc::jsonc_to_json(&after).unwrap()).unwrap();
        assert_eq!(
            settings["proxy"],
            json!({"address":ADDRESS, "direct":["mine.example", "a.example"]})
        );
    }

    #[test]
    fn a_full_list_stays_one_that_the_service_accepts() {
        let many: Vec<_> = (0..150).map(|n| format!("a{n}.example")).collect();
        let text = with_proxy("", ADDRESS, &many).unwrap();
        let settings = serde_json::from_str(&text).unwrap();
        let setting = ProxySetting::in_settings(&settings).unwrap();
        assert_eq!(setting.direct().len(), proxy_setting::DIRECT_LIMIT);
    }

    /// The proxy is all that this run would change, and the person says no.
    #[cfg(unix)]
    #[test]
    fn a_no_to_the_proxy_alone_puts_the_settings_file_back() {
        use crate::setup::{
            apply::{module_steps_tests, tests::backend_without_user_manager},
            owner_control::{
                tests::{exchange, script},
                ModuleControl,
            },
        };
        use std::sync::{Arc, Mutex};
        use subc_protocol::FrameType;

        const DIGEST: &str =
            "sha256:0a139b1c92dc2f20e91d7bc0dcc2db023c72729474779ca63472774518e6e3a1";
        const MINE: &str = "{\n  // Mine.\n  \"question_details\": true\n}\n";

        for before in [Some(MINE), None] {
            let root = cortexkit_test_support::ScratchDir::new("no-proxy");
            let mut backend = backend_without_user_manager(&root);
            backend.inventory = module_steps_tests::inventory(root.path());
            let path = backend.paths.config_path.with_file_name("daemon.jsonc");
            if let Some(text) = before {
                fs::write(&path, text).unwrap();
            }

            // A service with Settings protection on. It sees the new file before it asks.
            let connection = root.join("connection.json");
            let written = path.clone();
            let service = script(&connection, &root.join("s.sock"), move |mut stream| {
                Box::pin(async move {
                    let status = json!({"op": "config.status", "status": {
                        "approval": {"on": true, "since_ms": 7, "channel": "os_prompt"}}});
                    let request = json!({"op": "config.status"});
                    exchange(&mut stream, request, FrameType::Response, status).await;
                    let setting = ProxySetting::in_file(&written).unwrap();
                    assert_eq!(setting.unwrap().address(), ADDRESS);
                    let plan = json!({"op": "config.plan", "view": {"digest": DIGEST,
                        "plan": {"changeset": {"fields": [{"path": "/proxy/address"}]}}}});
                    let request = json!({"op": "config.plan"});
                    exchange(&mut stream, request, FrameType::Response, plan).await;
                    let no = json!({"code": "approval_declined", "message": "no"});
                    let request = json!({"op": "config.apply", "digest": DIGEST});
                    exchange(&mut stream, request, FrameType::Error, no).await;
                })
            });
            backend.module_control =
                Some(ModuleControl::new(Some(&connection), "ck setup").unwrap());
            backend.runtime_status.live = true;

            let text = before.unwrap_or_default().to_owned();
            let proxy = NewProxy {
                file: ConfigChange {
                    path: path.clone(),
                    after: with_proxy(&text, ADDRESS, &[]).unwrap(),
                    before: text,
                },
                address: ADDRESS.into(),
                owner: "this terminal",
            };
            let notices = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&notices);
            let result = presentation::with_test_listener(
                Arc::new(move |event| {
                    if let presentation::SetupEvent::Notice { line } = event {
                        seen.lock().unwrap().push(line);
                    }
                }),
                || backend.save_proxy_alone(proxy),
            );
            service.join().unwrap();

            assert_eq!(result, Ok(()), "everything else of the run went well");
            let notices = notices.lock().unwrap();
            let [line] = &notices[..] else {
                panic!("{notices:?}")
            };
            assert!(line.ends_with("The proxy wasn't saved."), "{line}");
            assert_eq!(fs::read_to_string(&path).ok().as_deref(), before);
            assert!(!backend.inventory.transaction_is_open());
        }
    }
}
