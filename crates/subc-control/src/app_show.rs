//! A page Alfonso may display without performing an action.

use serde::{Deserialize, Deserializer, Serialize};

pub const APP_OPEN_SHOW_CAPABILITY: &str = "app-open-show/v1";
pub const APP_SHOW_UNKNOWN_KIND: &str = "app_show_unknown_kind";
pub const APP_SHOW_INVALID_NAME: &str = "app_show_invalid_name";
pub const APP_SHOW_WRONG_APP: &str = "app_show_wrong_app";
pub const APP_SHOW_AFTER_EXIT: &str = "app_show_after_exit";

/// Additional refusals for `app.open` with a page request.
pub const APP_SHOW_ERROR_CODES: [&str; 4] = [
    APP_SHOW_UNKNOWN_KIND,
    APP_SHOW_INVALID_NAME,
    APP_SHOW_WRONG_APP,
    APP_SHOW_AFTER_EXIT,
];

/// A checked, unversioned catalog package name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct CatalogPackageName(String);

impl CatalogPackageName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub const MAX_BYTES: usize = 200;

    pub fn is_valid(name: &str) -> bool {
        if name.len() > Self::MAX_BYTES {
            return false;
        }
        let Some((scope, package)) = name.strip_prefix('@').and_then(|s| s.split_once('/')) else {
            return false;
        };
        fn part(s: &str) -> bool {
            let atom = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
            s.bytes().next().is_some_and(atom)
                && s.bytes().next_back().is_some_and(atom)
                && s.bytes().all(|b| atom(b) || b == b'-')
        }
        part(scope) && part(package)
    }
}

impl TryFrom<String> for CatalogPackageName {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::is_valid(&name)
            .then_some(Self(name))
            .ok_or("invalid catalog package name")
    }
}

/// The wire accepts only explicitly supported page kinds.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppShow {
    CatalogPackage { name: CatalogPackageName },
}

impl AppShow {
    pub fn catalog_package(name: impl Into<String>) -> Result<Self, &'static str> {
        Ok(Self::CatalogPackage {
            name: name.into().try_into()?,
        })
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::CatalogPackage { .. } => "catalog_package",
        }
    }
}

pub(super) fn deserialize_present_show<'de, D>(de: D) -> Result<Option<AppShow>, D::Error>
where
    D: Deserializer<'de>,
{
    AppShow::deserialize(de).map(Some)
}

open_string_enum! {
    /// What the daemon did with an `app.open` page request.
    AppShowDisposition {
        /// Accepted by a watch's connection writer, not acknowledged by Alfonso.
        Given => "given",
        /// Waiting for an Alfonso watch.
        Waits => "waits",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppShowWatchRequest {
    op: AppShowWatchOp,
}

impl Default for AppShowWatchRequest {
    fn default() -> Self {
        Self::new()
    }
}

impl AppShowWatchRequest {
    pub const fn new() -> Self {
        Self {
            op: AppShowWatchOp::Watch,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum AppShowWatchOp {
    #[serde(rename = "app.show_watch")]
    Watch,
}

/// An item on the trusted Alfonso connection's page watch.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AppShowWatchEvent {
    Ready,
    Show { show: AppShow },
}
