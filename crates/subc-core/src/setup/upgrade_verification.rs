use std::{fs, path::Path};

use super::model::UpgradeTarget;

/// Facts gathered after activation. The executor prints all of them so an
/// operator can distinguish a downloaded file from the process actually serving
/// the replacement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationEvidence {
    pub pid: Option<u32>,
    pub inode: String,
    pub healthy: bool,
    /// A module answers its health check before it has opened its store, so
    /// healthy alone doesn't mean that anyone can use it.
    pub ready: bool,
    pub version: String,
    pub running_image_matches_destination: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationExpectation {
    pub expected_inode: String,
    pub expected_version: String,
    pub require_pid: bool,
    pub require_running_image_match: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VerificationFailure {
    MissingPid,
    InodeMismatch { expected: String, actual: String },
    Unhealthy,
    NotReady,
    VersionMismatch { expected: String, actual: String },
    RunningImageMismatch,
}

impl std::fmt::Display for VerificationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingPid => formatter.write_str("no live PID was observed"),
            Self::InodeMismatch { expected, actual } => {
                write!(
                    formatter,
                    "destination inode mismatch: expected {expected}, observed {actual}"
                )
            }
            Self::Unhealthy => formatter.write_str("health check was not healthy"),
            Self::NotReady => {
                formatter.write_str("the health check was ok, but the module did not become ready")
            }
            Self::VersionMismatch { expected, actual } => {
                write!(
                    formatter,
                    "version mismatch: expected {expected}, observed {actual}"
                )
            }
            Self::RunningImageMismatch => {
                formatter.write_str("the running image did not match the destination")
            }
        }
    }
}

impl std::error::Error for VerificationFailure {}

pub fn verify_post_activation(
    evidence: &VerificationEvidence,
    expectation: &VerificationExpectation,
) -> Result<String, VerificationFailure> {
    if expectation.require_pid && evidence.pid.is_none() {
        return Err(VerificationFailure::MissingPid);
    }
    if evidence.inode != expectation.expected_inode {
        return Err(VerificationFailure::InodeMismatch {
            expected: expectation.expected_inode.clone(),
            actual: evidence.inode.clone(),
        });
    }
    if expectation.require_pid && !evidence.healthy {
        return Err(VerificationFailure::Unhealthy);
    }
    if expectation.require_pid && !evidence.ready {
        return Err(VerificationFailure::NotReady);
    }
    if evidence.version != expectation.expected_version {
        return Err(VerificationFailure::VersionMismatch {
            expected: expectation.expected_version.clone(),
            actual: evidence.version.clone(),
        });
    }
    if expectation.require_running_image_match && !evidence.running_image_matches_destination {
        return Err(VerificationFailure::RunningImageMismatch);
    }
    Ok(format!(
        "pid={}; inode={}; health={}; version={}; running-image={}",
        evidence
            .pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "not-required".to_string()),
        evidence.inode,
        if expectation.require_pid {
            "healthy"
        } else {
            "not-required"
        },
        evidence.version,
        if expectation.require_running_image_match {
            "matched"
        } else {
            "not-required"
        },
    ))
}

/// A stable destination identity. Unix reports the real inode; Windows reports
/// the replacement's SHA-256 because the standard library does not expose the
/// platform file index without unsafe FFI. Both values detect a stale destination.
pub fn destination_inode(path: &Path) -> Result<String, String> {
    let metadata = fs::metadata(path)
        .map_err(|error| format!("could not stat {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(metadata.ino().to_string())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        super::upgrade_assets::sha256_file(path)
    }
}

pub fn expected_post_activation(
    expected_inode: String,
    version: impl Into<String>,
    require_pid: bool,
    require_running_image_match: bool,
) -> VerificationExpectation {
    VerificationExpectation {
        expected_inode,
        expected_version: version.into(),
        require_pid,
        require_running_image_match,
    }
}

pub fn target_verification_label(target: UpgradeTarget) -> &'static str {
    if target.module_id().is_some() {
        "module provenance and health"
    } else if target.is_daemon() {
        "service-manager process and daemon health"
    } else {
        "replacement binary invocation"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_rejects_a_healthy_but_stale_inode() {
        let evidence = VerificationEvidence {
            pid: Some(42),
            inode: "old".to_string(),
            healthy: true,
            ready: true,
            version: "1.2.3".to_string(),
            running_image_matches_destination: true,
        };
        let expectation = VerificationExpectation {
            expected_inode: "new".to_string(),
            expected_version: "1.2.3".to_string(),
            require_pid: true,
            require_running_image_match: true,
        };
        assert!(matches!(
            verify_post_activation(&evidence, &expectation),
            Err(VerificationFailure::InodeMismatch { .. })
        ));
    }
}
