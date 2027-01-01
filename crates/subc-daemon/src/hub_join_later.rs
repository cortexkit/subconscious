//! The retry record shared by the service and `ck setup join`.

use std::{
    io::{self, Read},
    path::Path,
};

use serde::{Deserialize, Serialize};

pub const FILE: &str = "hub-join-later.json";
const VERSION: u32 = 1;
const MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Deserialize, Serialize)]
pub struct Retry {
    version: u32,
    #[serde(flatten)]
    enrollment: Enrollment,
    written_at_ms: u64,
    not_before_ms: Option<u64>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct Enrollment {
    account_joined_ms: u64,
    account_name: String,
}

impl Enrollment {
    pub fn new(account_joined_ms: u64, account_name: &str) -> Option<Self> {
        (!account_name.trim().is_empty() && account_name.len() <= 256).then(|| Self {
            account_joined_ms,
            account_name: account_name.into(),
        })
    }
}

impl Retry {
    pub fn new(enrollment: Enrollment, written_at_ms: u64, not_before_ms: Option<u64>) -> Self {
        Self {
            version: VERSION,
            enrollment,
            written_at_ms,
            not_before_ms,
        }
    }

    pub fn belongs_to(&self, enrollment: &Enrollment) -> bool {
        self.enrollment == *enrollment
    }

    pub fn ready(&self, now: u64) -> bool {
        self.not_before_ms.is_none_or(|at| now >= at)
    }

    pub fn expired(&self, now: u64) -> bool {
        now.saturating_sub(self.written_at_ms) > MAX_AGE_MS
    }

    pub fn read(path: &Path) -> io::Result<Option<Self>> {
        let file = match subc_os::open_regular_nofollow(path) {
            Ok(file) => file,
            Err(subc_os::OpenRegularError::Io(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(None)
            }
            Err(error) => return Err(io::Error::other(error)),
        };
        let mut bytes = Vec::new();
        file.take(1025).read_to_end(&mut bytes)?;
        if bytes.len() > 1024 {
            return Err(io::Error::other("oversized retry file"));
        }
        let record: Self = serde_json::from_slice(&bytes)?;
        if record.version != VERSION || record.enrollment.account_name.trim().is_empty() {
            return Err(io::Error::other("invalid retry record"));
        }
        Ok(Some(record))
    }

    /// Ask ck to remove invalid or expired records while holding the install lock.
    pub(crate) fn due(path: &Path, now: u64) -> bool {
        match Self::read(path) {
            Ok(None) => false,
            Ok(Some(record)) => record.expired(now) || record.ready(now),
            Err(_) => true,
        }
    }
}
