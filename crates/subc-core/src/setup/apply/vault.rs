use super::super::{
    components::platform_binary,
    model::Component,
    runtime::{CommandResult, CommandRunner, SystemCommandRunner},
};
use serde::Deserialize;
use std::{fs, io, path::Path, time::Duration};
use subc_control::policy_root::SetPolicyRoot;
use subc_protocol::policy_root::{decode_public_key, key_id};

const LEASE_RETRIES: usize = 10;
const LEASE_DELAY: Duration = Duration::from_secs(2);

type Grant = (&'static str, &'static str, &'static str, &'static str);

const MAC_PUSH: &str = "kem:mac-push:1";
const AGENT_ASSERTION: &str = "signing:agent-assertion:1";

impl super::SetupBackend {
    #[doc(hidden)]
    pub fn vault_recovery_control(&self) -> Option<super::super::ModuleControl> {
        self.module_control.clone()
    }
}

impl super::super::ModuleControl {
    /// For a setup that has to stop the vault before it has a [`super::SetupBackend`].
    #[doc(hidden)]
    pub fn for_vault(connection: Option<&Path>) -> Result<Self, String> {
        Self::new(connection, "ck setup")
    }

    #[doc(hidden)]
    pub fn set_vault_recovery_running(&self, running: bool) -> Result<(), String> {
        self.set_enabled("claustrum", running)
            .map_err(|error| error.text)
    }

    /// Whether starting the vault now could ask the person something first.
    #[doc(hidden)]
    pub fn vault_start_may_ask(&self) -> bool {
        self.next_step_may_ask()
    }
}

#[derive(Deserialize)]
pub(in crate::setup) struct Credential {
    pub id: String,
    pub state: String,
}

pub(in crate::setup) enum ListError {
    Runner(String),
    Exit(CommandResult),
    InvalidJson(String),
    UnsupportedVersion(u64, String),
}

impl ListError {
    pub(in crate::setup) fn reason(self) -> String {
        match self {
            Self::Runner(error) => error,
            Self::Exit(result) => result.explanation(),
            Self::InvalidJson(stderr) if stderr.trim().is_empty() => {
                "invalid JSON or record fields".into()
            }
            Self::UnsupportedVersion(v, stderr) if stderr.trim().is_empty() => {
                format!("unsupported v={v}")
            }
            Self::InvalidJson(stderr) | Self::UnsupportedVersion(_, stderr) => stderr.trim().into(),
        }
    }

    fn original_message(self) -> String {
        match self {
            Self::Runner(error) => error,
            Self::Exit(result) => format!(
                "ck auth list --json failed{}: {}",
                exit_description(&result),
                result.explanation()
            ),
            Self::InvalidJson(_) => {
                "refusal: ck auth list --json returned invalid JSON or record fields".into()
            }
            Self::UnsupportedVersion(v, _) => {
                format!("refusal: ck auth list --json returned unsupported v={v}")
            }
        }
    }
}

/// The vault category of the keys that lock chat files. Every runner of ours may read it, so
/// that a chat goes on in another one. A runner that somebody else wrote gets nothing here.
pub(super) const RUNNER_KEYS: &str = "llm-runner";

pub(in crate::setup) fn component_grants(component: Component) -> &'static [Grant] {
    match component {
        Component::Astrocyte => &[("reserved:astrocyte", "category", "llm-provider", "list")],
        Component::Striatum => &[
            ("reserved:striatum", "category", "llm-provider", "list"),
            ("reserved:striatum", "category", "llm-gateway", "list"),
            ("reserved:striatum", "category", "media-provider", "list"),
        ],
        Component::Broca => &[
            ("reserved:broca", "category", "llm-provider", "read"),
            ("reserved:broca", "category", "llm-gateway", "read"),
            ("reserved:broca", "category", "llm-gateway", "list"),
            ("reserved:broca", "category", RUNNER_KEYS, "read"),
        ],
        Component::Cerebellum => &[(
            "reserved:cerebellum",
            "category",
            "browser-session",
            "deposit",
        )],
        // Not `github-app-native`: that is the private key of every bot. `ck auth github-app
        // create` gives Service Connections the narrow permission to use one.
        Component::Plexus => &[("reserved:plexus", "category", "web-search", "read")],
        Component::Callosum => &[
            ("reserved:callosum", "exact", "kem:bus-seal:1", "read"),
            (
                "reserved:callosum",
                "exact",
                "kem:fleet-epoch-wrap:1",
                "read",
            ),
            ("reserved:callosum", "exact", "kem:vault-transfer:1", "read"),
            (
                "reserved:callosum",
                "exact",
                "signing:fleet-record:1",
                "read",
            ),
            ("reserved:callosum", "exact", "signing:msgsig", "read"),
            // Connected Devices checks that a joining computer's possession
            // proofs pair with this computer's own account machine key, so it
            // reads that key's public half. `ck account login` mints the key later;
            // an exact grant may exist before its key does.
            (
                "reserved:callosum",
                "exact",
                "signing:ck-account-machine:1",
                "read",
            ),
        ],
        Component::Thalamus => &[
            (
                "reserved:thalamus-harness",
                "category",
                "llm-provider",
                "read",
            ),
            (
                "reserved:thalamus-harness",
                "category",
                "llm-gateway",
                "read",
            ),
            ("reserved:thalamus-harness", "category", RUNNER_KEYS, "read"),
        ],
        Component::Prefrontal => &[
            ("reserved:prefrontal", "exact", MAC_PUSH, "read"),
            ("reserved:prefrontal", "exact", MAC_PUSH, "seal"),
            ("reserved:prefrontal", "exact", AGENT_ASSERTION, "read"),
            ("reserved:prefrontal", "exact", AGENT_ASSERTION, "sign"),
        ],
        Component::Colliculus => &[("reserved:colliculus", "category", "media-provider", "read")],
        Component::Engram => &[("reserved:engram", "exact", "kem:bus-seal:1", "open")],
        // Search by meaning with a hosted model reads the embedding and rerank
        // keys the person stored under the vault's embedding-provider group.
        Component::Aft => &[
            ("reserved:aft", "category", "embedding-provider", "list"),
            ("reserved:aft", "category", "embedding-provider", "read"),
        ],
        Component::Mc => &[
            (
                "reserved:magic-context",
                "category",
                "embedding-provider",
                "list",
            ),
            (
                "reserved:magic-context",
                "category",
                "embedding-provider",
                "read",
            ),
        ],
        _ => &[],
    }
}

pub(in crate::setup) struct Auth<'a> {
    pub program: &'a Path,
    pub runner: &'a mut dyn CommandRunner,
    pub wait: fn(Duration),
}

impl Auth<'_> {
    pub fn list(&mut self) -> Result<Vec<Credential>, String> {
        self.read_list().map_err(ListError::original_message)
    }

    pub(in crate::setup) fn read_list(&mut self) -> Result<Vec<Credential>, ListError> {
        #[derive(Deserialize)]
        struct Listing {
            v: u64,
            credentials: Vec<Credential>,
        }
        let result = self
            .retry_lease(&["list", "--json"])
            .map_err(ListError::Runner)?;
        if result.exit_code != Some(0) {
            return Err(ListError::Exit(result));
        }
        let listing: Listing = match serde_json::from_str(&result.stdout) {
            Ok(listing) => listing,
            Err(_) => return Err(ListError::InvalidJson(result.stderr)),
        };
        if listing.v != 1 {
            return Err(ListError::UnsupportedVersion(listing.v, result.stderr));
        }
        Ok(listing.credentials)
    }

    fn run(&mut self, args: &[String]) -> Result<CommandResult, String> {
        self.runner.run(&self.program.to_string_lossy(), args)
    }

    pub fn retry_lease(&mut self, args: &[&str]) -> Result<CommandResult, String> {
        self.run_with_retries(args).map(|(result, _)| result)
    }

    pub(in crate::setup) fn retry_public_key(&mut self, id: &str) -> Result<SetPolicyRoot, String> {
        let result = self.retry_lease(&public_key_args(id))?;
        public_key_result(id, result)
    }

    fn run_with_retries(&mut self, args: &[&str]) -> Result<(CommandResult, bool), String> {
        let args = args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        for retries in 0..LEASE_RETRIES {
            let result = self.run(&args)?;
            if result.exit_code != Some(3) {
                return Ok((result, retries > 0));
            }
            (self.wait)(LEASE_DELAY);
        }
        Ok((self.run(&args)?, true))
    }

    pub fn grant(
        &mut self,
        principal: &str,
        kind: &str,
        selector: &str,
        op: &str,
    ) -> Result<bool, String> {
        let args = grant_args(principal, kind, selector, op);
        let description = || format!("ck auth grant ({principal}, {kind}, {selector}, {op})");
        let (first, retried) = self
            .run_with_retries(&args)
            .map_err(|error| format!("{}: {error}", description()))?;
        let uncertain = first.exit_code == Some(5);
        let result = if uncertain {
            self.run(&args.map(str::to_owned))
                .map_err(|error| format!("{} after exit 5: {error}", description()))?
        } else {
            first
        };
        if result.exit_code != Some(0) {
            return Err(format!(
                "{} failed{}: {}",
                description(),
                exit_description(&result),
                result.explanation()
            ));
        }
        // A lost reply could have added the grant even when the second call
        // reports that it was already present.
        Ok(retried || uncertain || !crate::setup::message_plane::already_granted(&result.stdout))
    }

    pub fn ensure_component(&mut self, component: Component) -> Result<bool, String> {
        let mut changed = if component == Component::Prefrontal {
            let listed = self.list()?;
            let push = self.ensure_key(&listed, "mint-kem-key", MAC_PUSH)?;
            let assertion = self.ensure_key(&listed, "mint-signing-key", AGENT_ASSERTION)?;
            push || assertion
        } else {
            false
        };
        for &(principal, kind, selector, op) in component_grants(component) {
            changed |= self.grant(principal, kind, selector, op)?;
        }
        Ok(changed)
    }

    pub(in crate::setup) fn ensure_key(
        &mut self,
        listed: &[Credential],
        verb: &str,
        id: &str,
    ) -> Result<bool, String> {
        fn active(listed: &[Credential], id: &str) -> Result<bool, String> {
            match listed.iter().find(|key| key.id == id) {
                Some(key) if key.state == "active" => Ok(true),
                Some(_) => Err(format!("{id} is in the vault but not active")),
                None => Ok(false),
            }
        }
        if active(listed, id)? {
            return Ok(false);
        }
        let result = self.retry_lease(&[verb, "--id", id])?;
        match result.exit_code {
            Some(0) => Ok(true),
            // The request may have succeeded before the reply was lost, or
            // another caller may have created the key after our first list.
            Some(5) => {
                if active(&self.list()?, id)? {
                    Ok(true)
                } else {
                    Err(format!(
                        "ck auth {verb} --id {id} ended with an unknown outcome; rerun ck setup"
                    ))
                }
            }
            Some(1)
                if result.stderr.lines().any(|line| {
                    line.trim_start()
                        .starts_with("error: credential already exists")
                }) && active(&self.list()?, id)? =>
            {
                Ok(false)
            }
            _ => Err(format!(
                "ck auth {verb} --id {id} failed{}: {}",
                exit_description(&result),
                result.explanation()
            )),
        }
    }
}

pub fn read_managed_vault_public_key(id: &str) -> Result<SetPolicyRoot, String> {
    // The policy root must come from this install's vault, not a binary on PATH.
    let program = super::data_directory()?
        .join("bin")
        .join(platform_binary("ck-auth"));
    match fs::metadata(&program) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(format!("{} is not a file", program.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err("ck auth is not installed in this CortexKit install; run ck setup".into());
        }
        Err(error) => return Err(format!("could not inspect {}: {error}", program.display())),
    }
    let mut auth = Auth {
        program: &program,
        runner: &mut SystemCommandRunner,
        wait: std::thread::sleep,
    };
    let result = auth.run(&public_key_args(id).map(str::to_owned))?;
    public_key_result(id, result)
}

fn public_key_args(id: &str) -> [&str; 3] {
    ["public-key", "--id", id]
}

fn public_key_result(id: &str, result: CommandResult) -> Result<SetPolicyRoot, String> {
    if result.exit_code != Some(0) {
        let exit = match result.exit_code {
            Some(code) => format!("exit {code}"),
            None => "no exit code".into(),
        };
        let reason = result
            .stderr
            .lines()
            .next()
            .filter(|line| !line.is_empty())
            .unwrap_or("no stderr output");
        return Err(format!("the vault refused to read {id} ({exit}): {reason}"));
    }
    parse_public_key(&result.stdout)
}

fn parse_public_key(stdout: &str) -> Result<SetPolicyRoot, String> {
    let malformed = |reason: &str| format!("invalid ck auth public-key output: {reason}");
    let wrong_line = |line, reason: &str| malformed(&format!("line {line}: {reason}"));
    let mut public = None;
    let mut reported_id = None;
    for (index, text) in stdout.lines().enumerate() {
        let line = index + 1;
        match text.split_once(' ') {
            Some(("public_key_hex", _)) if public.is_some() => {
                return Err(wrong_line(line, "duplicate public_key_hex"));
            }
            Some(("public_key_hex", hex)) => {
                let bytes = decode_public_key(hex).ok_or_else(|| {
                    wrong_line(line, "public_key_hex must be 64 lowercase hex digits")
                })?;
                public = Some((hex, bytes));
            }
            Some(("key_id", _)) if reported_id.is_some() => {
                return Err(wrong_line(line, "duplicate key_id"));
            }
            Some(("key_id", hex)) => reported_id = Some((line, hex)),
            _ => return Err(wrong_line(line, "expected public_key_hex or key_id")),
        }
    }
    let (hex, bytes) = public.ok_or_else(|| malformed("missing public_key_hex line"))?;
    let (line, reported_id) = reported_id.ok_or_else(|| malformed("missing key_id line"))?;
    let derived = key_id(&bytes);
    if reported_id != derived {
        return Err(wrong_line(line, "key_id does not match public_key_hex"));
    }
    Ok(SetPolicyRoot {
        key_id: derived,
        public_key_hex: hex.into(),
    })
}

pub(super) fn grant_args<'a>(
    principal: &'a str,
    kind: &'a str,
    selector: &'a str,
    op: &'a str,
) -> [&'a str; 9] {
    [
        "grant",
        "--principal",
        principal,
        "--selector-kind",
        kind,
        "--selector",
        selector,
        "--operation",
        op,
    ]
}

pub(super) fn exit_description(result: &CommandResult) -> String {
    match result.exit_code {
        Some(code) => format!(" with exit {code}"),
        None => " without an exit code".into(),
    }
}

pub(super) fn report(changed: bool) -> &'static str {
    if changed {
        "ensured"
    } else {
        "no change"
    }
}

#[cfg(test)]
mod grant_tests {
    use super::*;

    #[test]
    fn a_failed_vault_grant_includes_what_ck_auth_said() {
        struct Refused;
        impl CommandRunner for Refused {
            fn run(&mut self, _: &str, _: &[String]) -> Result<CommandResult, String> {
                Ok(CommandResult {
                    success: false,
                    exit_code: Some(4),
                    stdout: String::new(),
                    stderr: "The system key store could not be opened.\n".into(),
                })
            }
        }
        let error = Auth {
            program: Path::new("ck-auth"),
            runner: &mut Refused,
            wait: |_| panic!("a vault refusal is not a busy lease"),
        }
        .grant("reserved:astrocyte", "category", "llm-provider", "list")
        .unwrap_err();
        assert_eq!(
            error,
            "ck auth grant (reserved:astrocyte, category, llm-provider, list) failed with exit 4: The system key store could not be opened."
        );
    }
}

#[cfg(test)]
mod policy_root_public_key_tests {
    use super::parse_public_key;

    const PUBLIC_KEY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const KEY_ID: &str = "21fe31dfa154a261";

    fn output(public_key: &str, key_id: &str) -> String {
        format!("public_key_hex {public_key}\nkey_id {key_id}\n")
    }

    #[test]
    fn reads_both_fields() {
        let key = parse_public_key(&output(PUBLIC_KEY, KEY_ID)).unwrap();
        assert_eq!(key.public_key_hex, PUBLIC_KEY);
        assert_eq!(key.key_id, KEY_ID);
    }

    #[test]
    fn requires_key_id() {
        let error = parse_public_key(&format!("public_key_hex {PUBLIC_KEY}\n")).unwrap_err();
        assert!(error.contains("missing key_id line"), "{error}");
    }

    #[test]
    fn key_id_must_match_the_public_key() {
        for wrong_id in ["21fe31dfa154a262", "21FE31DFA154A261", "21fe31df"] {
            let error = parse_public_key(&output(PUBLIC_KEY, wrong_id)).unwrap_err();
            assert!(error.contains("line 2: key_id does not match"), "{error}");
        }
    }

    #[test]
    fn rejects_uppercase_or_short_public_key_hex() {
        for wrong_key in [&PUBLIC_KEY.to_ascii_uppercase(), &PUBLIC_KEY[..62]] {
            let error = parse_public_key(&output(wrong_key, KEY_ID)).unwrap_err();
            assert!(
                error.contains("line 1: public_key_hex must be 64 lowercase hex digits"),
                "{error}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_fields_and_unrecognized_lines() {
        for (extra, reason) in [
            (
                format!("public_key_hex {PUBLIC_KEY}"),
                "duplicate public_key_hex",
            ),
            (format!("key_id {KEY_ID}"), "duplicate key_id"),
            ("extra line".into(), "expected public_key_hex or key_id"),
        ] {
            let error =
                parse_public_key(&format!("{}{extra}\n", output(PUBLIC_KEY, KEY_ID))).unwrap_err();
            assert!(error.contains(&format!("line 3: {reason}")), "{error}");
        }
    }
}
