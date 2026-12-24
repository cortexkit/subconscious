use super::{hash_candidate, open_image, HexBytes, Runtime};
use std::{io, path::PathBuf};
use subc_control::upgrade_in_place::UPGRADE_EXECUTABLE_MISMATCH;
use subc_protocol::ErrorBody;

#[cfg(test)]
pub(in crate::control) type ImageCheckHook = std::sync::Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PrepareBoot {
    path: PathBuf,
    digest: HexBytes<32>,
}

impl Runtime {
    pub(crate) async fn prepare_boot(&self) -> Option<PrepareBoot> {
        Some(PrepareBoot {
            path: self.boot.path.clone(),
            digest: self.boot.wait_for_digest().await?,
        })
    }

    pub(crate) fn matches_prepare_boot(&self, boot: &PrepareBoot) -> bool {
        self.boot.path == boot.path && self.boot.digest() == Some(boot.digest)
    }

    #[cfg(test)]
    pub(crate) fn settings_operation_for_prepare_test(&self) -> bool {
        self.settings.try_write().is_ok()
    }
}

impl PrepareBoot {
    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf, digest: HexBytes<32>) -> Self {
        Self { path, digest }
    }

    /// `candidate` is accepted at the path as well. Only a release may already
    /// be there: an earlier commit of it was refused as busy after placement,
    /// and the next commit checks the file itself.
    pub(in crate::control) async fn check_path(
        &self,
        candidate: Option<HexBytes<32>>,
        work: impl Send + 'static,
        #[cfg(test)] before_hash: Option<ImageCheckHook>,
    ) -> Result<(), ErrorBody> {
        let path = self.path.clone();
        let expected = self.digest;
        let checked = tokio::task::spawn_blocking(move || {
            // The permit follows the file work, not the async waiter, which
            // can be cancelled while the check is queued or still running.
            let _work = work;
            let file = open_image(&path)?;
            #[cfg(test)]
            if let Some(hook) = before_hash {
                hook();
            }
            let (stamp, digest) = hash_candidate(&file)?;
            let known = digest == expected || Some(digest) == candidate;
            Ok::<_, io::Error>(known && stamp.matches_path(&path))
        })
        .await;
        if matches!(checked, Ok(Ok(true))) {
            Ok(())
        } else {
            Err(ErrorBody::new(
                UPGRADE_EXECUTABLE_MISMATCH,
                "startup executable path is unreadable or no longer contains the running image",
            ))
        }
    }
}
