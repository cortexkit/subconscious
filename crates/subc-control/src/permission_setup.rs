//! Closed permission guidance bodies for channel zero and management fixtures.
//!
//! Decode from the original JSON bytes, not a `serde_json::Value` collected
//! before dispatch: collecting a map first loses repeated keys.

use std::{
    collections::HashSet,
    fmt,
    marker::PhantomData,
    path::{Path, PathBuf},
    str::FromStr,
};

use serde::{
    de::{self, value::MapAccessDeserializer, Error as _},
    Deserialize, Deserializer, Serialize, Serializer,
};

use crate::{ops, RouteTargetPin};

/// A malformed body or invalid static permission setup selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionSetupInvalidParams;

impl fmt::Display for PermissionSetupInvalidParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid permission setup parameters")
    }
}

impl std::error::Error for PermissionSetupInvalidParams {}

fn decode_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Object<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a permission setup object")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    // A derived struct decoder also accepts positional arrays. Use a map-only
    // visitor and redact serde diagnostics that could quote input values or keys.
    deserializer
        .deserialize_map(Object(PhantomData))
        .map_err(|_| D::Error::custom(PermissionSetupInvalidParams))
}

macro_rules! closed_object {
    ($(#[$meta:meta])* pub struct $name:ident {
        $($(#[$attr:meta])* $vis:vis $field:ident: $ty:ty),* $(,)?
    } $(=> $validate:ident)?) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, Serialize)]
        #[non_exhaustive]
        pub struct $name {
            $($(#[$attr])* $vis $field: $ty),*
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Wire {
                    $($(#[$attr])* $field: $ty),*
                }

                let Wire { $($field),* } = decode_object(deserializer)?;
                let value = Self { $($field),* };
                $(value.$validate().map_err(D::Error::custom)?;)?
                Ok(value)
            }
        }
    };
}

macro_rules! vocabulary {
    ($(#[$meta:meta])* pub enum $name:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
        pub enum $name {
            $(#[serde(rename = $wire)] $variant),+
        }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $wire),+ }
            }
        }

        impl FromStr for $name {
            type Err = PermissionSetupInvalidParams;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($wire => Ok(Self::$variant),)+
                    _ => Err(PermissionSetupInvalidParams),
                }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)
                    .map_err(|_| D::Error::custom(PermissionSetupInvalidParams))?
                    .parse()
                    .map_err(D::Error::custom)
            }
        }
    }
}

macro_rules! opaque_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, PermissionSetupInvalidParams> {
                let value = value.into();
                if (1..=64).contains(&value.len())
                    && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                {
                    Ok(Self(value))
                } else {
                    Err(PermissionSetupInvalidParams)
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }

        impl FromStr for $name {
            type Err = PermissionSetupInvalidParams;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::new(value)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)
                    .map_err(|_| D::Error::custom(PermissionSetupInvalidParams))?;
                Self::new(value).map_err(D::Error::custom)
            }
        }
    }
}

macro_rules! tag {
    ($name:ident = $wire:literal) => {
        #[derive(Clone, Copy, PartialEq, Eq, Serialize)]
        enum $name {
            #[serde(rename = $wire)]
            Tag,
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                require(String::deserialize(deserializer)? == $wire).map_err(D::Error::custom)?;
                Ok(Self::Tag)
            }
        }
    };
}

mod status;
pub use status::*;

vocabulary! {
    /// The closed module vocabulary for permission guidance.
    pub enum PermissionSetupModule {
        Cerebellum => "cerebellum",
    }
}

vocabulary! {
    pub enum PermissionSetupFeature {
        ComputerUse => "computer-use",
        Calendar => "calendar",
        Reminders => "reminders",
        Contacts => "contacts",
        Mail => "mail",
        Messages => "messages",
    }
}

vocabulary! {
    pub enum PermissionSetupPermission {
        Accessibility => "accessibility",
        ScreenRecording => "screen-recording",
        InputMonitoring => "input-monitoring",
        Calendars => "calendars",
        Reminders => "reminders",
        Contacts => "contacts",
        FullDiskAccess => "full-disk-access",
    }
}

vocabulary! {
    /// A program identifier, not a path or a caller-selected filename.
    pub enum PermissionSetupProgram {
        Cerebellum => "ck-cerebellum",
        CerebellumPim => "ck-cerebellum-pim",
        CerebellumFda => "ck-cerebellum-fda",
    }
}

opaque_id!(
    /// An opaque request ID scoped to a service epoch.
    PermissionSetupRequestId
);
opaque_id!(
    /// An opaque ID for a verified installation, not an authority token.
    PermissionSetupInstallId
);

/// One row of the closed macOS permission table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionSetupRow {
    pub module_id: PermissionSetupModule,
    pub feature: PermissionSetupFeature,
    pub permission: PermissionSetupPermission,
    pub program: PermissionSetupProgram,
}

/// The wire vocabulary is available on every target. Only macOS serves these rows.
pub const PERMISSION_SETUP_MACOS_ROWS: [PermissionSetupRow; 8] = {
    use PermissionSetupFeature as F;
    use PermissionSetupPermission as P;
    use PermissionSetupProgram as Program;

    const fn row(feature: F, permission: P, program: Program) -> PermissionSetupRow {
        PermissionSetupRow {
            module_id: PermissionSetupModule::Cerebellum,
            feature,
            permission,
            program,
        }
    }

    [
        row(F::ComputerUse, P::Accessibility, Program::Cerebellum),
        row(F::ComputerUse, P::ScreenRecording, Program::Cerebellum),
        row(F::ComputerUse, P::InputMonitoring, Program::Cerebellum),
        row(F::Calendar, P::Calendars, Program::CerebellumPim),
        row(F::Reminders, P::Reminders, Program::CerebellumPim),
        row(F::Contacts, P::Contacts, Program::CerebellumPim),
        row(F::Mail, P::FullDiskAccess, Program::CerebellumFda),
        row(F::Messages, P::FullDiskAccess, Program::CerebellumFda),
    ]
};

fn program_for(
    feature: PermissionSetupFeature,
    permission: PermissionSetupPermission,
) -> Option<PermissionSetupProgram> {
    PERMISSION_SETUP_MACOS_ROWS
        .iter()
        .find(|row| row.feature == feature && row.permission == permission)
        .map(|row| row.program)
}

fn require(valid: bool) -> Result<(), PermissionSetupInvalidParams> {
    valid.then_some(()).ok_or(PermissionSetupInvalidParams)
}

fn unique<T>(values: &[T], same: impl Fn(&T, &T) -> bool) -> bool {
    values
        .iter()
        .enumerate()
        .all(|(index, item)| !values[..index].iter().any(|other| same(item, other)))
}

fn validate_permissions(
    feature: PermissionSetupFeature,
    permissions: &[PermissionSetupPermission],
) -> Result<(), PermissionSetupInvalidParams> {
    require(
        (1..=3).contains(&permissions.len())
            && permissions
                .iter()
                .all(|&p| program_for(feature, p).is_some())
            && unique(permissions, PartialEq::eq),
    )
}

closed_object! {
    /// The same pin as `route.open`, with a closed object decoder local to setup.
    pub struct PermissionSetupTarget {
        pub incarnation: String,
        pub spawn: u64,
    }
}

impl From<RouteTargetPin> for PermissionSetupTarget {
    fn from(pin: RouteTargetPin) -> Self {
        Self {
            incarnation: pin.incarnation,
            spawn: pin.spawn,
        }
    }
}

impl From<PermissionSetupTarget> for RouteTargetPin {
    fn from(pin: PermissionSetupTarget) -> Self {
        Self {
            incarnation: pin.incarnation,
            spawn: pin.spawn,
        }
    }
}

tag!(ShowOp = "permission.setup_show");
tag!(WithdrawOp = "permission.setup_withdraw");
tag!(InventoryOp = "permission.setup_inventory");
tag!(ResolveOp = "permission.setup_resolve");
tag!(WatchOp = "permission.setup_watch");

macro_rules! op_only {
    ($(#[$meta:meta])* $name:ident, $tag:ident, $op:ident) => {
        closed_object! {
            $(#[$meta])*
            pub struct $name { op: $tag }
        }

        impl $name {
            pub const OP: &'static str = ops::$op;

            pub fn new() -> Self {
                Self { op: $tag::Tag }
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }
    };
}

closed_object! {
    /// Ask the service to show setup guidance; this grants no permissions.
    pub struct PermissionSetupShowRequest {
        op: ShowOp,
        pub feature: PermissionSetupFeature,
        pub permissions: Vec<PermissionSetupPermission>,
    } => validate
}

impl PermissionSetupShowRequest {
    pub const OP: &'static str = ops::PERMISSION_SETUP_SHOW;

    pub fn new(
        feature: PermissionSetupFeature,
        permissions: Vec<PermissionSetupPermission>,
    ) -> Result<Self, PermissionSetupInvalidParams> {
        let value = Self {
            op: ShowOp::Tag,
            feature,
            permissions,
        };
        value.validate()?;
        Ok(value)
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        validate_permissions(self.feature, &self.permissions)
    }
}

closed_object! {
    pub struct PermissionSetupShowReply {
        op: ShowOp,
        pub request_id: PermissionSetupRequestId,
        pub remaining_ms: u64,
    }
}

impl PermissionSetupShowReply {
    pub fn new(request_id: PermissionSetupRequestId, remaining_ms: u64) -> Self {
        Self {
            op: ShowOp::Tag,
            request_id,
            remaining_ms,
        }
    }
}

closed_object! {
    pub struct PermissionSetupWithdrawRequest {
        op: WithdrawOp,
        pub request_id: PermissionSetupRequestId,
    }
}

impl PermissionSetupWithdrawRequest {
    pub const OP: &'static str = ops::PERMISSION_SETUP_WITHDRAW;

    pub fn new(request_id: PermissionSetupRequestId) -> Self {
        Self {
            op: WithdrawOp::Tag,
            request_id,
        }
    }
}

op_only!(
    PermissionSetupWithdrawReply,
    WithdrawOp,
    PERMISSION_SETUP_WITHDRAW
);
op_only!(
    PermissionSetupInventoryRequest,
    InventoryOp,
    PERMISSION_SETUP_INVENTORY
);
op_only!(PermissionSetupWatchRequest, WatchOp, PERMISSION_SETUP_WATCH);

closed_object! {
    pub struct PermissionSetupInventoryReply {
        op: InventoryOp,
        pub modules: Vec<PermissionSetupInventoryModule>,
    } => validate
}

impl PermissionSetupInventoryReply {
    pub fn new(modules: Vec<PermissionSetupInventoryModule>) -> Self {
        Self {
            op: InventoryOp::Tag,
            modules,
        }
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        let mut registrations = HashSet::new();
        require(self.modules.iter().all(|module| {
            registrations.insert((
                module.module_id,
                &module.target.incarnation,
                module.target.spawn,
            ))
        }))
    }
}

closed_object! {
    pub struct PermissionSetupInventoryModule {
        pub module_id: PermissionSetupModule,
        pub target: PermissionSetupTarget,
        pub rows: Vec<PermissionSetupInventoryRow>,
    } => validate
}

impl PermissionSetupInventoryModule {
    pub fn new(
        module_id: PermissionSetupModule,
        target: PermissionSetupTarget,
        rows: Vec<PermissionSetupInventoryRow>,
    ) -> Self {
        Self {
            module_id,
            target,
            rows,
        }
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        require(
            self.rows.len() <= PERMISSION_SETUP_MACOS_ROWS.len()
                && unique(&self.rows, |a, b| {
                    a.feature == b.feature && a.permission == b.permission
                }),
        )
    }
}

// Serde otherwise treats an absent Option field and a present null alike.
fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

closed_object! {
    pub struct PermissionSetupInventoryRow {
        pub feature: PermissionSetupFeature,
        pub permission: PermissionSetupPermission,
        pub program: PermissionSetupProgram,
        #[serde(deserialize_with = "required_nullable")]
        pub install_id: Option<PermissionSetupInstallId>,
    } => validate
}

impl PermissionSetupInventoryRow {
    pub fn new(row: PermissionSetupRow, install_id: Option<PermissionSetupInstallId>) -> Self {
        Self {
            feature: row.feature,
            permission: row.permission,
            program: row.program,
            install_id,
        }
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        require(program_for(self.feature, self.permission) == Some(self.program))
    }
}

closed_object! {
    pub struct PermissionSetupResolveRequest {
        op: ResolveOp,
        pub module_id: PermissionSetupModule,
        pub target: PermissionSetupTarget,
        pub feature: PermissionSetupFeature,
        pub permission: PermissionSetupPermission,
        pub install_id: PermissionSetupInstallId,
    } => validate
}

impl PermissionSetupResolveRequest {
    pub const OP: &'static str = ops::PERMISSION_SETUP_RESOLVE;

    pub fn new(
        module_id: PermissionSetupModule,
        target: PermissionSetupTarget,
        feature: PermissionSetupFeature,
        permission: PermissionSetupPermission,
        install_id: PermissionSetupInstallId,
    ) -> Result<Self, PermissionSetupInvalidParams> {
        let value = Self {
            op: ResolveOp::Tag,
            module_id,
            target,
            feature,
            permission,
            install_id,
        };
        value.validate()?;
        Ok(value)
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        require(program_for(self.feature, self.permission).is_some())
    }
}

closed_object! {
    /// Freshly verified file facts for the requested inventory row.
    pub struct PermissionSetupResolveReply {
        op: ResolveOp,
        pub install_id: PermissionSetupInstallId,
        pub program: PermissionSetupProgram,
        /// The regular file of the program, with links resolved. It can lie in an
        /// app: see [`PermissionSetupResolveReply::app_path`].
        pub path: PathBuf,
        pub sha256: String,
        pub device: u64,
        pub inode: u64,
        pub mtime_sec: i64,
        #[serde(serialize_with = "write_fraction")]
        pub mtime_nsec: u32,
        pub ctime_sec: i64,
        #[serde(serialize_with = "write_fraction")]
        pub ctime_nsec: u32,
    } => validate
}

/// File metadata taken from the same observation as the verified digest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PermissionSetupFileIdentity {
    pub device: u64,
    pub inode: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: u32,
}

impl fmt::Debug for PermissionSetupFileIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PermissionSetupFileIdentity")
            .finish_non_exhaustive()
    }
}

impl PermissionSetupResolveReply {
    pub fn new(
        install_id: PermissionSetupInstallId,
        program: PermissionSetupProgram,
        path: PathBuf,
        sha256: String,
        identity: PermissionSetupFileIdentity,
    ) -> Result<Self, PermissionSetupInvalidParams> {
        let value = Self {
            op: ResolveOp::Tag,
            install_id,
            program,
            path,
            sha256,
            device: identity.device,
            inode: identity.inode,
            mtime_sec: identity.mtime_sec,
            mtime_nsec: identity.mtime_nsec,
            ctime_sec: identity.ctime_sec,
            ctime_nsec: identity.ctime_nsec,
        };
        value.validate()?;
        Ok(value)
    }

    /// The folder of the app around the program, when `path` is
    /// `<app>/Contents/MacOS/<program>` and the folder's name ends in `.app`.
    /// macOS shows such a program by the name of this folder, so this is what a
    /// person recognises in System Settings. `None` for a plain program file.
    pub fn app_path(&self) -> Option<&Path> {
        let app = self
            .path
            .parent()
            .filter(|folder| folder.ends_with("Contents/MacOS"))?
            .parent()?
            .parent()?;
        // `.app` alone is a hidden folder without an ending.
        (app.extension()? == "app").then_some(app)
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        require(
            valid_fraction(self.mtime_nsec)
                && valid_fraction(self.ctime_nsec)
                && self.sha256.len() == 64
                && self
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                && self.valid_wire_path(),
        )
    }

    fn valid_wire_path(&self) -> bool {
        // Resolve reports a macOS path even when a peer decodes the wire on Windows.
        let Some(path) = self.path.to_str().and_then(|path| path.strip_prefix('/')) else {
            return false;
        };
        let mut components = path.rsplit('/');
        components.next() == Some(self.program.as_str())
            && components.all(|dir| !matches!(dir, "" | "." | "..") && !dir.contains('\0'))
    }
}

fn valid_fraction(value: u32) -> bool {
    value < 1_000_000_000
}

fn write_fraction<S: Serializer>(value: &u32, serializer: S) -> Result<S::Ok, S::Error> {
    use serde::ser::Error as _;
    require(valid_fraction(*value)).map_err(S::Error::custom)?;
    serializer.serialize_u32(*value)
}

closed_object! {
    /// Every watch push is an authoritative full snapshot, including an empty one.
    pub struct PermissionSetupWatchSnapshot {
        op: WatchOp,
        pub requests: Vec<PermissionSetupPendingRequest>,
    } => validate
}

impl PermissionSetupWatchSnapshot {
    pub fn new(requests: Vec<PermissionSetupPendingRequest>) -> Self {
        Self {
            op: WatchOp::Tag,
            requests,
        }
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        require(
            self.requests.len() <= 16
                && unique(&self.requests, |a, b| {
                    a.request_id == b.request_id
                        || (a.module_id == b.module_id
                            && a.target == b.target
                            && a.feature == b.feature)
                }),
        )
    }
}

closed_object! {
    pub struct PermissionSetupPendingRequest {
        pub request_id: PermissionSetupRequestId,
        pub module_id: PermissionSetupModule,
        pub target: PermissionSetupTarget,
        pub feature: PermissionSetupFeature,
        pub permissions: Vec<PermissionSetupPermission>,
        pub remaining_ms: u64,
    } => validate
}

impl PermissionSetupPendingRequest {
    pub fn new(
        request_id: PermissionSetupRequestId,
        module_id: PermissionSetupModule,
        target: PermissionSetupTarget,
        feature: PermissionSetupFeature,
        permissions: Vec<PermissionSetupPermission>,
        remaining_ms: u64,
    ) -> Self {
        Self {
            request_id,
            module_id,
            target,
            feature,
            permissions,
            remaining_ms,
        }
    }

    fn validate(&self) -> Result<(), PermissionSetupInvalidParams> {
        validate_permissions(self.feature, &self.permissions)
    }
}
