//! Standalone bodies for the Direct-only staged daemon upgrade on channel zero.
//! Send them only if `server.describe` advertises both operations. These are
//! not variants of the exhaustive control enums.

use std::{fmt, marker::PhantomData};

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

// Derived struct decoders can also accept positional arrays. Start at the map
// visitor instead, and give the original fields to Serde's derived decoder so
// it still rejects duplicate known fields.
macro_rules! object_body {
    (
        $(#[$attr:meta])*
        pub struct $name:ident {
            $($(#[$field_attr:meta])* $vis:vis $field:ident: $ty:ty,)*
        }
    ) => {
        $(#[$attr])*
        #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
        pub struct $name {
            $($(#[$field_attr])* $vis $field: $ty,)*
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                #[derive(Deserialize)]
                struct Fields {
                    $($(#[$field_attr])* $field: $ty,)*
                }

                let fields: Fields = object_fields(deserializer, stringify!($name))?;
                Ok(Self { $($field: fields.$field,)* })
            }
        }
    };
}

fn object_fields<'de, T, D>(deserializer: D, name: &'static str) -> Result<T, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    struct ObjectVisitor<T>(&'static str, PhantomData<T>);

    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for ObjectVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "a JSON object for {}", self.0)
        }

        fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectVisitor(name, PhantomData))
}

object_body! {
    /// Request approval for a candidate identified by its requester-supplied digest.
    pub struct DaemonPrepareUpgradeRequest {
        op: PrepareOp,
        executable_sha256: CanonicalHex<64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        release: bool,
    }
}

impl DaemonPrepareUpgradeRequest {
    pub const OP: &'static str = crate::ops::DAEMON_PREPARE_UPGRADE;

    pub fn new(executable_sha256: impl Into<String>) -> Result<Self, UpgradeWireValueError> {
        Ok(Self {
            op: PrepareOp::Prepare,
            executable_sha256: digest(executable_sha256)?,
            release: false,
        })
    }

    /// Say that the candidate is a published CortexKit release. The daemon
    /// looks the digest up in its signed release lists and asks nobody, unless
    /// its settings confirm every restart. If it can't admit the candidate it
    /// refuses with [`UPGRADE_RELEASE_REFUSED`]. Send this only to a daemon
    /// whose `server.describe` lists [`RELEASE_UPGRADE_CAPABILITY`]: an older
    /// one ignores the member and asks the person.
    ///
    /// [`UPGRADE_RELEASE_REFUSED`]: crate::upgrade_in_place::UPGRADE_RELEASE_REFUSED
    /// [`RELEASE_UPGRADE_CAPABILITY`]: crate::upgrade_in_place::RELEASE_UPGRADE_CAPABILITY
    pub fn as_release(mut self) -> Self {
        self.release = true;
        self
    }

    pub fn is_release(&self) -> bool {
        self.release
    }

    pub fn executable_sha256(&self) -> &str {
        &self.executable_sha256.0
    }
}

object_body! {
    /// Approval to signal placement, usable only on the connection that requested
    /// it. Callers must also verify the reply's channel, correlation, digest echo
    /// and lifetime before using it.
    pub struct DaemonPrepareUpgradeReply {
        outcome: PrepareOutcome,
        attempt_id: CanonicalHex<32>,
        executable_sha256: CanonicalHex<64>,
        expires_at_monotonic_ns: u64,
    }
}

impl DaemonPrepareUpgradeReply {
    pub fn new(
        attempt_id: impl Into<String>,
        executable_sha256: impl Into<String>,
        expires_at_monotonic_ns: u64,
    ) -> Result<Self, UpgradeWireValueError> {
        Ok(Self {
            outcome: PrepareOutcome::Approved,
            attempt_id: id(attempt_id)?,
            executable_sha256: digest(executable_sha256)?,
            expires_at_monotonic_ns,
        })
    }

    pub fn attempt_id(&self) -> &str {
        &self.attempt_id.0
    }

    pub fn executable_sha256(&self) -> &str {
        &self.executable_sha256.0
    }

    /// Exclusive deadline on the daemon host's monotonic clock, in nanoseconds.
    pub fn expires_at_monotonic_ns(&self) -> u64 {
        self.expires_at_monotonic_ns
    }
}

object_body! {
    /// Commit a candidate already placed at the startup path. An identifiable
    /// commit consumes any approval on the connection, even if refused.
    pub struct DaemonCommitUpgradeRequest {
        op: CommitOp,
        attempt_id: CanonicalHex<32>,
        executable_sha256: CanonicalHex<64>,
    }
}

impl DaemonCommitUpgradeRequest {
    pub const OP: &'static str = crate::ops::DAEMON_COMMIT_UPGRADE;

    pub fn new(
        attempt_id: impl Into<String>,
        executable_sha256: impl Into<String>,
    ) -> Result<Self, UpgradeWireValueError> {
        Ok(Self {
            op: CommitOp::Commit,
            attempt_id: id(attempt_id)?,
            executable_sha256: digest(executable_sha256)?,
        })
    }

    pub fn attempt_id(&self) -> &str {
        &self.attempt_id.0
    }

    pub fn executable_sha256(&self) -> &str {
        &self.executable_sha256.0
    }
}

object_body! {
    /// Acknowledges the start of handover, not completion or delivery of every
    /// tracked refusal. Use the attempt id to reconcile the outcome after exec.
    pub struct DaemonUpgradeReceipt {
        outcome: ReceiptOutcome,
        attempt_id: CanonicalHex<32>,
        pub carried: Vec<String>,
        pub restarting: Vec<String>,
        pub refusals_tracked: usize,
        pub refusals_unconfirmed: usize,
        /// Tracked producers, readers and flushes settled by the drain deadline.
        /// A known loss can settle in time without confirming delivery.
        pub settled_in_time: bool,
        pub unacknowledged_connections: usize,
        pub unacknowledged_tasks: usize,
        pub expected: DaemonUpgradeExpectedBuild,
    }
}

impl DaemonUpgradeReceipt {
    #[allow(clippy::too_many_arguments)] // The receipt requires every cohort and drain field.
    pub fn new(
        attempt_id: impl Into<String>,
        expected: DaemonUpgradeExpectedBuild,
        carried: Vec<String>,
        restarting: Vec<String>,
        refusals_tracked: usize,
        refusals_unconfirmed: usize,
        settled_in_time: bool,
        unacknowledged_connections: usize,
        unacknowledged_tasks: usize,
    ) -> Result<Self, UpgradeWireValueError> {
        Ok(Self {
            outcome: ReceiptOutcome::ExecStarted,
            attempt_id: id(attempt_id)?,
            carried,
            restarting,
            refusals_tracked,
            refusals_unconfirmed,
            settled_in_time,
            unacknowledged_connections,
            unacknowledged_tasks,
            expected,
        })
    }

    pub fn attempt_id(&self) -> &str {
        &self.attempt_id.0
    }
}

object_body! {
    /// Build reported by the verified candidate before handover.
    #[non_exhaustive]
    pub struct DaemonUpgradeExpectedBuild {
        pub core_version: String,
        /// Explicitly null when the candidate did not report a Git SHA.
        #[serde(deserialize_with = "Deserialize::deserialize")]
        pub build_git_sha: Option<String>,
    }
}

impl DaemonUpgradeExpectedBuild {
    pub fn new(core_version: impl Into<String>, build_git_sha: Option<String>) -> Self {
        Self {
            core_version: core_version.into(),
            build_git_sha,
        }
    }
}

// Read each tag as a string, not an externally tagged enum, which can also
// accept an object such as {"approved": null}.
macro_rules! string_tag {
    ($name:ident :: $variant:ident = $wire:expr) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum $name {
            $variant,
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str($wire)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let tag = String::deserialize(deserializer)?;
                if tag == $wire {
                    Ok(Self::$variant)
                } else {
                    Err(de::Error::unknown_variant(&tag, &[$wire]))
                }
            }
        }
    };
}

string_tag!(PrepareOp::Prepare = crate::ops::DAEMON_PREPARE_UPGRADE);
string_tag!(CommitOp::Commit = crate::ops::DAEMON_COMMIT_UPGRADE);
string_tag!(PrepareOutcome::Approved = "approved");
string_tag!(ReceiptOutcome::ExecStarted = "exec_started");

/// A staged upgrade body cannot be constructed with a noncanonical hex field.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeWireValueError {
    AttemptId,
    ExecutableSha256,
}

impl fmt::Display for UpgradeWireValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AttemptId => f.write_str("attempt_id must be exactly 32 lowercase hex digits"),
            Self::ExecutableSha256 => {
                f.write_str("executable_sha256 must be exactly 64 lowercase hex digits")
            }
        }
    }
}

impl std::error::Error for UpgradeWireValueError {}

fn id(value: impl Into<String>) -> Result<CanonicalHex<32>, UpgradeWireValueError> {
    CanonicalHex::new(value.into()).ok_or(UpgradeWireValueError::AttemptId)
}

fn digest(value: impl Into<String>) -> Result<CanonicalHex<64>, UpgradeWireValueError> {
    CanonicalHex::new(value.into()).ok_or(UpgradeWireValueError::ExecutableSha256)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
struct CanonicalHex<const N: usize>(String);

impl<const N: usize> CanonicalHex<N> {
    fn new(value: String) -> Option<Self> {
        (value.len() == N
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then_some(Self(value))
    }
}

impl<'de, const N: usize> Deserialize<'de> for CanonicalHex<N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value)
            .ok_or_else(|| de::Error::custom(format!("expected {N} lowercase hex digits")))
    }
}
