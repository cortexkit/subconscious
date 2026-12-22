//! Owner-local operations for trusting specific desktop development builds.

use serde::{Deserialize, Serialize};

/// A build the operator approved, pinned by its signing identifier and cdhash.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedAppBuild {
    pub identifier: String,
    pub cdhash: String,
    pub version: String,
    pub build_time: Option<String>,
    pub added_ms: u64,
}

impl TrustedAppBuild {
    pub fn new(
        identifier: String,
        cdhash: String,
        version: String,
        build_time: Option<String>,
        added_ms: u64,
    ) -> Self {
        Self {
            identifier,
            cdhash,
            version,
            build_time,
            added_ms,
        }
    }
}

/// A Windows or Linux executable pinned by SHA-256, with its approved launch path.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChecksumAppBuild {
    pub sha256: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// UTC Unix epoch milliseconds at approval.
    pub trusted_at: u64,
}

impl ChecksumAppBuild {
    pub fn new(sha256: String, path: String, version: Option<String>, trusted_at: u64) -> Self {
        Self {
            sha256,
            path,
            version,
            trusted_at,
        }
    }
}

/// The entry shape depends on the platform of the daemon reporting it.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum AppBuildEntry {
    CodeDirectory(TrustedAppBuild),
    Checksum(ChecksumAppBuild),
}

macro_rules! app_op {
    ($tag:ident, $op:literal, $request:ident { $($r:ident: $rt:ty),* },
     $reply:ident { $($s:ident: $st:ty),* }) => {
        #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
        enum $tag {
            #[serde(rename = $op)]
            Op,
        }

        #[non_exhaustive]
        #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
        pub struct $request {
            op: $tag,
            $(pub $r: $rt,)*
        }

        impl $request {
            pub fn new($($r: $rt),*) -> Self {
                Self { op: $tag::Op, $($r,)* }
            }
        }

        #[non_exhaustive]
        #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
        pub struct $reply {
            op: $tag,
            $(pub $s: $st,)*
        }

        impl $reply {
            pub fn new($($s: $st),*) -> Self {
                Self { op: $tag::Op, $($s,)* }
            }
        }
    };
}

/// macOS daemons with this capability compare `app.trust.expected_cdhash`
/// with the bundle before prompting or returning an already-trusted build.
pub const APP_TRUST_EXPECTED_CDHASH_CAPABILITY: &str = "app-trust-expected-cdhash/v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum TrustOp {
    #[serde(rename = "app.trust")]
    Op,
}

#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppTrustRequest {
    op: TrustOp,
    pub path: String,
    /// The full code hash reported for the macOS build the person chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_cdhash: Option<String>,
}

impl AppTrustRequest {
    pub fn new(path: String) -> Self {
        Self {
            op: TrustOp::Op,
            path,
            expected_cdhash: None,
        }
    }

    /// Require a macOS daemon to approve only the build with this code hash.
    /// Send this member only when the daemon advertises
    /// [`APP_TRUST_EXPECTED_CDHASH_CAPABILITY`].
    pub fn with_expected_cdhash(mut self, expected_cdhash: String) -> Self {
        self.expected_cdhash = Some(expected_cdhash);
        self
    }
}

macro_rules! app_build_reply {
    ($reply:ident<$T:ident>, $field:ident, $legacy:ty, $checksum:ty, $payload:ty) => {
        #[non_exhaustive]
        #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
        pub struct $reply<$T = TrustedAppBuild> {
            op: TrustOp,
            pub $field: $payload,
        }

        impl $reply {
            pub fn new($field: $legacy) -> Self {
                Self {
                    op: TrustOp::Op,
                    $field,
                }
            }

            pub fn checksums($field: $checksum) -> $reply<ChecksumAppBuild> {
                $reply {
                    op: TrustOp::Op,
                    $field,
                }
            }
        }
    };
}

app_build_reply!(
    AppTrustReply<T>,
    entry,
    TrustedAppBuild,
    ChecksumAppBuild,
    T
);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum TrustedOp {
    #[serde(rename = "app.trusted")]
    Op,
}

#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppTrustedRequest {
    op: TrustedOp,
    #[serde(default, skip_serializing_if = "is_false")]
    pub launch_check: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

impl AppTrustedRequest {
    pub fn new() -> Self {
        Self {
            op: TrustedOp::Op,
            launch_check: false,
        }
    }

    /// Ask a Windows or Linux daemon to check launch eligibility without launching.
    pub fn with_launch_check(mut self) -> Self {
        self.launch_check = true;
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppTrustedReply<T = TrustedAppBuild> {
    op: TrustedOp,
    pub entries: Vec<T>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_check: Option<AppLaunchCheck>,
}

impl AppTrustedReply {
    pub fn new(entries: Vec<TrustedAppBuild>) -> Self {
        Self {
            op: TrustedOp::Op,
            entries,
            launch_check: None,
        }
    }

    pub fn checksums(entries: Vec<ChecksumAppBuild>) -> AppTrustedReply<ChecksumAppBuild> {
        AppTrustedReply {
            op: TrustedOp::Op,
            entries,
            launch_check: None,
        }
    }
}

/// A read-only answer about eligibility; even a ready image must be checked
/// again at launch and the connection still needs to satisfy platform checks.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppLaunchCheck {
    pub reason: String,
    pub message: String,
}

impl AppLaunchCheck {
    pub fn new(reason: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            message: message.into(),
        }
    }
}
app_op!(
    UntrustOp,
    "app.untrust",
    AppUntrustRequest { cdhash: String },
    AppUntrustReply { removed: bool }
);

/// Windows/Linux form of `app.untrust`, accepting a digest prefix or a path.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppUntrustSelectorRequest {
    op: UntrustOp,
    pub selector: String,
}

impl AppUntrustSelectorRequest {
    pub fn new(selector: String) -> Self {
        Self {
            op: UntrustOp::Op,
            selector,
        }
    }
}

impl Default for AppTrustedRequest {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn app_trust_wire_shapes() {
        assert_eq!(
            to_value(AppTrustRequest::new("/Test.app".into())).unwrap(),
            json!({"op":"app.trust", "path":"/Test.app"})
        );
        assert_eq!(
            to_value(
                AppTrustRequest::new("/Test.app".into()).with_expected_cdhash("ab".repeat(20))
            )
            .unwrap(),
            json!({"op":"app.trust", "path":"/Test.app", "expected_cdhash":"ab".repeat(20)})
        );
        assert!(serde_json::from_value::<AppTrustRequest>(json!({
            "op":"app.trust", "path":"/Test.app", "older_daemon_ignores_this":true
        }))
        .is_ok());
        assert_eq!(
            to_value(AppTrustedRequest::new()).unwrap(),
            json!({"op":"app.trusted"})
        );
        assert_eq!(
            to_value(AppUntrustRequest::new("abc".into())).unwrap(),
            json!({"op":"app.untrust", "cdhash":"abc"})
        );
        let entry = TrustedAppBuild::new(
            "dev.cortexkit.alfonso".into(),
            "abc".into(),
            "1.0".into(),
            None,
            12,
        );
        let body = json!({"identifier":"dev.cortexkit.alfonso", "cdhash":"abc", "version":"1.0", "build_time":null, "added_ms":12});
        assert_eq!(
            to_value(AppTrustReply::new(entry.clone())).unwrap(),
            json!({"op":"app.trust", "entry":body})
        );
        assert_eq!(
            to_value(AppTrustedReply::new(vec![entry])).unwrap(),
            json!({"op":"app.trusted", "entries":[body]})
        );
        assert_eq!(
            to_value(AppUntrustReply::new(true)).unwrap(),
            json!({"op":"app.untrust", "removed":true})
        );
        assert!(serde_json::from_value::<AppTrustRequest>(
            json!({"op":"app.untrust", "path":"/Test.app"})
        )
        .is_err());
        assert!(serde_json::from_value::<AppTrustedRequest>(json!({})).is_err());
    }

    #[test]
    fn app_trusted_decodes_old_and_checksum_entries() {
        let legacy = json!({"op":"app.trusted", "entries":[{"identifier":"dev.cortexkit.alfonso", "cdhash":"abc", "version":"1.0", "build_time":null, "added_ms":12}]});
        let list: AppTrustedReply<AppBuildEntry> = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(
            list.entries.as_slice(),
            [AppBuildEntry::CodeDirectory(_)]
        ));
        assert_eq!(to_value(list).unwrap(), legacy);

        let checksum = json!({"op":"app.trusted", "entries":[{"sha256":"abc", "path":"/build/alfonso-desktop", "trusted_at":34}]});
        let list: AppTrustedReply<AppBuildEntry> =
            serde_json::from_value(checksum.clone()).unwrap();
        assert!(
            matches!(list.entries.as_slice(), [AppBuildEntry::Checksum(entry)] if entry.trusted_at == 34 && entry.version.is_none())
        );
        assert_eq!(to_value(list).unwrap(), checksum);
        assert_eq!(
            to_value(AppUntrustSelectorRequest::new("abc".into())).unwrap(),
            json!({"op":"app.untrust", "selector":"abc"})
        );
    }
}
