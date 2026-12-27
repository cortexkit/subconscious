use super::{
    advertised_ops::SETUP_OPS, control_error_body_frame, control_error_frame, control_flags,
    ControlHandler,
};
use crate::operator_apps::COMPILED_APP;
use crate::operator_confirm::{Outcome, Reason};
use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt::Debug, fs, path::PathBuf};
use subc_control::{
    ops, AppLaunchCheck, AppTrustReply, AppTrustRequest, AppTrustedReply, AppTrustedRequest,
    AppUntrustSelectorRequest, ChecksumAppBuild, ConnectionDescribeReply, ConnectionDevBuild,
    TrustedAppBuild,
};
use subc_protocol::{
    peer::OperatorApp,
    session::{APP_LAUNCH_SETTLED_OP, APP_LAUNCH_SUSPENDED_OP},
    ErrorBody, Frame, FrameType, ModuleHelloAckBody, PROTOCOL_VERSION,
};

const FIXTURE_HASH: &str = "0123456789abcdef0123456789abcdef01234567";
const TRUST_OPS: [&str; 3] = [ops::APP_TRUST, ops::APP_TRUSTED, ops::APP_UNTRUST];

fn sample_dir() -> PathBuf {
    if let Some(directory) = std::env::var_os("UPDATE_GOLDEN_DIR")
        .filter(|_| std::env::var_os("UPDATE_GOLDEN").is_some())
    {
        return directory.into();
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vectors/app-trust-v1")
}

fn read_sample(name: &str) -> Vec<u8> {
    fs::read(sample_dir().join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn decode_sample<T: DeserializeOwned>(name: &str, bytes: &[u8]) -> T {
    serde_json::from_slice(bytes).unwrap_or_else(|error| panic!("{name}: {error}"))
}

#[cfg(target_os = "macos")]
pub(super) fn check_daemon_sample<T: DeserializeOwned + PartialEq + Debug>(name: &str, body: T) {
    assert_eq!(body, decode_sample(name, &read_sample(name)), "{name}");
}

#[derive(Default)]
struct Samples {
    sums: BTreeMap<&'static str, String>,
}

impl Samples {
    fn pin<T: Serialize + DeserializeOwned + PartialEq + Debug>(
        &mut self,
        name: &'static str,
        expected: &T,
    ) {
        self.pin_json(
            name,
            expected,
            serde_json::to_string_pretty(expected).unwrap(),
        );
    }

    fn pin_json<T: DeserializeOwned + PartialEq + Debug>(
        &mut self,
        name: &'static str,
        expected: &T,
        mut json: String,
    ) {
        json.push('\n');
        let bytes = json.as_bytes();
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            fs::write(sample_dir().join(name), bytes).unwrap();
        }
        let actual = read_sample(name);
        let decoded: T = decode_sample(name, &actual);
        assert_eq!(&decoded, expected, "{name}");
        assert_eq!(actual, bytes, "{name}; regenerate with UPDATE_GOLDEN=1");
        self.sums
            .insert(name, format!("{:x}  {name}\n", Sha256::digest(bytes)));
    }

    fn check_sums(self) {
        let sums: String = self.sums.into_values().collect();
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            fs::write(sample_dir().join("SHA256SUMS"), &sums).unwrap();
        }
        assert_eq!(read_sample("SHA256SUMS"), sums.as_bytes());
    }

    fn pin_error_frame(&mut self, name: &'static str, frame: Frame) {
        assert_eq!(frame.header.ty, FrameType::Error, "{name}");
        let body: ErrorBody = decode_sample(name, &frame.body);
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            decode_sample::<serde_json::Value>(name, &frame.body),
            "{name}: ErrorBody must account for every field in the frame"
        );
        self.pin(name, &body);
    }
}

pub(super) fn hello_ack_ops() -> Vec<String> {
    let reply = hello_ack();
    let ops = decode_sample::<ModuleHelloAckBody>("HELLO_ACK", &reply.body).subc_ops;
    let raw: serde_json::Value = decode_sample("HELLO_ACK", &reply.body);
    assert_eq!(raw["subc_ops"], serde_json::to_value(&ops).unwrap());
    ops
}

fn hello_ack_capabilities() -> Vec<String> {
    decode_sample::<ModuleHelloAckBody>("HELLO_ACK", &hello_ack().body).subc_capabilities
}

fn hello_ack() -> Frame {
    let hello = Frame::build(FrameType::Hello, control_flags(), 0, 0, 7, vec![]).unwrap();
    let reply = ControlHandler::default()
        .build_hello_ack(&hello, PROTOCOL_VERSION, "probe")
        .unwrap();
    assert_eq!(reply.header.ty, FrameType::HelloAck);
    reply
}

fn pin_describe_samples(samples: &mut Samples) {
    let mut stamped =
        ConnectionDescribeReply::new(true, Some(OperatorApp::new(COMPILED_APP.id.unwrap(), 4242)));
    super::operator_review::describe_review_capability(&mut stamped);
    samples.pin("connection-describe-operator-app.json", &stamped);

    let mut reply = ConnectionDescribeReply::new(true, None);
    samples.pin("connection-describe-neither.json", &reply);
    // The checksum list names every sample in the folder, this one too.
    let mut incomplete = ConnectionDescribeReply::new(true, None);
    incomplete.check_incomplete = true;
    samples.pin("connection-describe-check-incomplete.json", &incomplete);
    for (name, dev_build) in [
        (
            "connection-describe-untrusted.json",
            ConnectionDevBuild::Untrusted {
                cdhash: FIXTURE_HASH.into(),
            },
        ),
        (
            "connection-describe-ineligible.json",
            ConnectionDevBuild::Ineligible {
                reason: "The app lacks a hardened runtime signature.".into(),
            },
        ),
        (
            "connection-describe-unavailable.json",
            ConnectionDevBuild::Unavailable {
                reason: "The daemon could not read the trust store.".into(),
            },
        ),
    ] {
        reply.dev_build = Some(dev_build);
        samples.pin(name, &reply);
    }

    reply.dev_build = Some(ConnectionDevBuild::Unknown);
    let json = serde_json::to_string_pretty(&reply).unwrap();
    // Send a future spelling, not the fallback variant's own spelling.
    let future = json.replacen(
        "\"status\": \"unknown\"",
        "\"status\": \"future_status\"",
        1,
    );
    assert_ne!(future, json);
    samples.pin_json("connection-describe-unknown-status.json", &reply, future);
}

fn pin_trust_samples(samples: &mut Samples) {
    let trust = AppTrustRequest::new("/absolute/path/Alfonso.app".into());
    samples.pin("app-trust-request.json", &trust);
    samples.pin(
        "app-trust-request-expected-cdhash.json",
        &AppTrustRequest::new("/absolute/path/Alfonso.app".into())
            .with_expected_cdhash(FIXTURE_HASH.into()),
    );

    let reply = AppTrustReply::new(TrustedAppBuild::new(
        "dev.cortexkit.alfonso".into(),
        FIXTURE_HASH.into(),
        "0.1.0".into(),
        Some("2026-11-29T12:00:00Z".into()),
        1_795_953_601_000,
    ));
    samples.pin("app-trust-added.json", &reply);
    samples.pin("app-trust-already-trusted.json", &reply);

    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        7,
        serde_json::to_vec(&trust).unwrap(),
    )
    .unwrap();
    // The bundle verifier and trust store only run on macOS. Use the refusal
    // inputs from trust_ops.rs here; the macOS handler test checks them at source.
    for (name, code, message) in [
        (
            "app-trust-busy.json",
            "app_trust_busy",
            "Another build is being reviewed; try again after that approval ends.",
        ),
        (
            "app-trust-build-ineligible.json",
            "app_build_ineligible",
            "The signing identifier must be dev.cortexkit.alfonso.",
        ),
        (
            "app-trust-caller-not-authorized.json",
            "caller_not_authorized",
            "Only an owner-local connection can manage trusted app builds.",
        ),
        (
            "app-trust-store-unavailable.json",
            "app_trust_store_unavailable",
            "Trusted builds require a signed CortexKit service with access to its macOS keychain group; \
             no file fallback is available.",
        ),
    ] {
        let frame = control_error_frame(&request, code, message).unwrap();
        samples.pin_error_frame(name, frame);
    }

    samples.pin_error_frame(
        "app-trust-build-changed.json",
        control_error_body_frame(
            &request,
            ErrorBody::new(
                "build_changed",
                "The app at this path is not the build you asked to trust. Check the build and try again.",
            )
            .with_detail(serde_json::json!({"cdhash": FIXTURE_HASH})),
        )
        .unwrap(),
    );

    for (name, outcome) in [
        (
            "app-trust-operator-declined.json",
            Outcome::declined(Reason::Person),
        ),
        (
            "app-trust-no-presence.json",
            Outcome::unavailable(Reason::NoPresence),
        ),
        (
            "app-trust-timeout.json",
            Outcome::unavailable(Reason::Timeout),
        ),
    ] {
        samples.pin_error_frame(name, outcome.frame(&request));
    }
}

#[test]
fn app_trust_vectors_match_wire_bytes() {
    let mut samples = Samples::default();
    pin_describe_samples(&mut samples);
    pin_trust_samples(&mut samples);
    let checksum =
        ChecksumAppBuild::new("42".repeat(32), "/build/alfonso-desktop".into(), None, 123);
    samples.pin(
        "app-trust-checksum-added.json",
        &AppTrustReply::checksums(checksum.clone()),
    );
    samples.pin(
        "app-untrust-selector.json",
        &AppUntrustSelectorRequest::new("424242".into()),
    );
    samples.pin(
        "app-trusted-launch-check-request.json",
        &AppTrustedRequest::new().with_launch_check(),
    );
    let mut list = AppTrustedReply::checksums(vec![checksum]);
    list.launch_check = Some(AppLaunchCheck::new(
        "digest_changed",
        "digest_changed: the test executable changed since it was trusted",
    ));
    samples.pin("app-trusted-launch-check-reply.json", &list);
    samples.pin(
        "route-open-operator-carrier-required.json",
        &super::peer_identity::untrusted_desktop_route_body(),
    );

    pin_hello_ack_samples(&mut samples);
    samples.check_sums();
}

#[test]
fn a_refused_release_hears_the_oldest_version_that_the_service_accepts() {
    let body = super::peer_identity::unverified_release_route_body();
    let floor = crate::operator_apps::effective_release_floor();
    assert!(
        body.message
            .contains(&format!("older than version {floor}, or")),
        "{}",
        body.message
    );
}

#[test]
fn app_trust_expected_cdhash_capability_matches_platform() {
    let capabilities = hello_ack_capabilities();
    assert_eq!(
        capabilities
            .iter()
            .any(|capability| capability == subc_control::APP_TRUST_EXPECTED_CDHASH_CAPABILITY),
        cfg!(target_os = "macos")
    );
}

fn pin_hello_ack_samples(samples: &mut Samples) {
    const LAUNCH_OPS: [&str; 2] = [APP_LAUNCH_SUSPENDED_OP, APP_LAUNCH_SETTLED_OP];
    const STAGED_UPGRADE_OPS: [&str; 2] = [ops::DAEMON_PREPARE_UPGRADE, ops::DAEMON_COMMIT_UPGRADE];

    // Pin the real native reply. Derive the other platforms' lists by changing
    // only the operations those platforms can serve.
    let mut native = hello_ack_ops();
    // Only macOS serves the permission guide. Its operations follow the client
    // operations; the lists derived below start without them.
    if cfg!(target_os = "macos") {
        let start = super::SUBC_CONTROL_OPS.len();
        let setup: Vec<_> = native.drain(start..start + SETUP_OPS.len()).collect();
        assert_eq!(setup, SETUP_OPS);
    }
    let windows = cfg!(windows).then(|| native.clone());
    if cfg!(windows) {
        native.retain(|op| !LAUNCH_OPS.contains(&op.as_str()));
    }
    let mut alternate = native.clone();
    let (mut supported, mut other) = if cfg!(any(target_os = "macos", windows, target_os = "linux"))
    {
        alternate.retain(|op| !TRUST_OPS.contains(&op.as_str()));
        (native, alternate)
    } else {
        // The trust operations end the client portion of the combined list.
        let end = super::SUBC_CONTROL_OPS.len();
        alternate.splice(end..end, TRUST_OPS.map(str::to_owned));
        (alternate, native)
    };
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        other.retain(|op| !STAGED_UPGRADE_OPS.contains(&op.as_str()));
    } else {
        let after_upgrade = supported
            .iter()
            .position(|op| op == ops::DAEMON_UPGRADE_IN_PLACE)
            .unwrap()
            + 1;
        supported.splice(
            after_upgrade..after_upgrade,
            STAGED_UPGRADE_OPS.map(str::to_owned),
        );
    }
    let windows = windows.unwrap_or_else(|| {
        let mut ops = supported.clone();
        ops.retain(|op| !STAGED_UPGRADE_OPS.contains(&op.as_str()));
        let after_confirm = ops.iter().rposition(|op| op == "operator.confirm").unwrap() + 1;
        ops.splice(after_confirm..after_confirm, LAUNCH_OPS.map(str::to_owned));
        ops
    });
    // The trust operations end the client portion of the list.
    let after_client_ops = supported
        .iter()
        .position(|op| op == TRUST_OPS[TRUST_OPS.len() - 1])
        .unwrap()
        + 1;
    supported.splice(
        after_client_ops..after_client_ops,
        SETUP_OPS.iter().map(|op| (*op).to_owned()),
    );
    samples.pin("hello-ack-subc-ops-macos.json", &supported);
    samples.pin("hello-ack-subc-ops-other.json", &other);
    samples.pin("hello-ack-subc-ops-windows.json", &windows);

    let native = hello_ack_capabilities();
    let without_expected: Vec<_> = native
        .iter()
        .filter(|capability| {
            capability.as_str() != subc_control::APP_TRUST_EXPECTED_CDHASH_CAPABILITY
        })
        .cloned()
        .collect();
    let mut macos = without_expected.clone();
    // Platform capabilities come before the flags advertised only to modules.
    let first_module_only = macos
        .iter()
        .position(|capability| {
            capability == subc_protocol::session::OPERATOR_CONFIRM_ANSWER_AT_CAPABILITY
        })
        .unwrap();
    macos.insert(
        first_module_only,
        subc_control::APP_TRUST_EXPECTED_CDHASH_CAPABILITY.into(),
    );
    if cfg!(target_os = "macos") {
        assert_eq!(native, macos);
    } else {
        assert_eq!(native, without_expected);
    }
    samples.pin("hello-ack-subc-capabilities-macos.json", &macos);
    samples.pin("hello-ack-subc-capabilities-other.json", &without_expected);
    samples.pin(
        "hello-ack-subc-capabilities-windows.json",
        &without_expected,
    );
}
