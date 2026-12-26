use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

use tokio::sync::watch;

/// A token belongs to one stored checksum and path. Loaded or newly trusted
/// records get a fresh token; only a successful launch prompt grants presence.
#[derive(Clone, Debug)]
pub(crate) struct Approval(Arc<RecordApproval>);

#[derive(Debug)]
struct RecordApproval {
    current: AtomicBool,
    present: AtomicBool,
    // Keep the last answer so calls that arrived before it was given can
    // share it even if they were waiting for the launch lock at the time.
    prompt: Mutex<Option<LaunchPrompt>>,
}

impl Default for Approval {
    fn default() -> Self {
        Self(Arc::new(RecordApproval {
            current: AtomicBool::new(true),
            present: AtomicBool::new(false),
            prompt: Mutex::new(None),
        }))
    }
}

impl Approval {
    pub(crate) fn same_record(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn is_current(&self) -> bool {
        self.0.current.load(Ordering::Acquire)
    }

    pub(crate) fn allows_mark(&self) -> bool {
        self.0.present.load(Ordering::Acquire) && self.is_current()
    }

    pub(crate) fn begin(&self, arrived: Instant) -> Option<(LaunchPrompt, Option<PromptWork>)> {
        let mut slot = self.0.prompt.lock().unwrap_or_else(|p| p.into_inner());
        if !self.is_current() || self.allows_mark() {
            return None;
        }
        if let Some(prompt) = &*slot {
            if prompt.0.borrow().is_none_or(|(ended, _)| arrived <= ended) {
                return Some((prompt.clone(), None));
            }
        }
        let prompt = LaunchPrompt(watch::channel(None).0);
        *slot = Some(prompt.clone());
        Some((
            prompt.clone(),
            Some(PromptWork {
                approval: self.clone(),
                prompt,
            }),
        ))
    }

    /// Snapshot the attempt the peer connected under, so a later retry
    /// cannot grant a mark to a connection that was already refused.
    pub(crate) fn admission(&self) -> LaunchAdmission {
        let slot = self.0.prompt.lock().unwrap_or_else(|p| p.into_inner());
        if self.allows_mark() {
            LaunchAdmission::Allowed
        } else if let Some(prompt) = slot.as_ref().filter(|prompt| prompt.0.borrow().is_none()) {
            LaunchAdmission::Pending(prompt.clone())
        } else {
            LaunchAdmission::Refused
        }
    }

    pub(super) fn revoke(&self) {
        let slot = self.0.prompt.lock().unwrap_or_else(|p| p.into_inner());
        self.0.current.store(false, Ordering::Release);
        if let Some(prompt) = slot.as_ref().filter(|prompt| prompt.0.borrow().is_none()) {
            prompt
                .0
                .send_replace(Some((Instant::now(), LaunchVerdict::Refused)));
        }
    }

    #[cfg(test)]
    pub(crate) fn approve_for_test(&self) {
        self.0.present.store(true, Ordering::Release);
    }
}

#[derive(Debug, Clone)]
pub(crate) enum LaunchAdmission {
    Allowed,
    Pending(LaunchPrompt),
    Refused,
}

impl LaunchAdmission {
    pub(crate) async fn allows_mark(&self) -> bool {
        match self {
            Self::Allowed => true,
            Self::Pending(prompt) => prompt.wait().await == LaunchVerdict::Approved,
            Self::Refused => false,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LaunchPrompt(watch::Sender<Option<(Instant, LaunchVerdict)>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchVerdict {
    Approved,
    Refused,
    /// Asked too often. Nobody is asked for this many milliseconds.
    Backoff(u64),
}

impl LaunchPrompt {
    pub(crate) async fn wait(&self) -> LaunchVerdict {
        let mut answer = self.0.subscribe();
        answer
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|value| value.map(|(_, verdict)| verdict))
            .unwrap_or(LaunchVerdict::Refused)
    }
}

/// The caller that reserves the prompt owns completion, even if the launch
/// fails or the task driving the prompt is cancelled.
pub(crate) struct PromptWork {
    approval: Approval,
    prompt: LaunchPrompt,
}

impl PromptWork {
    pub(crate) fn finish(self, verdict: LaunchVerdict) {
        self.resolve(verdict);
    }

    fn resolve(&self, verdict: LaunchVerdict) {
        let _slot = self
            .approval
            .0
            .prompt
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.prompt.0.borrow().is_some() {
            return;
        }
        let verdict = if self.approval.is_current() {
            verdict
        } else {
            LaunchVerdict::Refused
        };
        if verdict == LaunchVerdict::Approved {
            self.approval.0.present.store(true, Ordering::Release);
        }
        self.prompt.0.send_replace(Some((Instant::now(), verdict)));
    }
}

impl Drop for PromptWork {
    fn drop(&mut self) {
        self.resolve(LaunchVerdict::Refused);
    }
}
