use serde_json::Value;

use super::{App, Parts};

const SHELL: &str = "-opencode.tool.shell";
const PATCH: &str = "-opencode.tool.patch";

pub(super) fn aft(app: App) -> &'static str {
    match app {
        App::OpenCode => "@cortexkit/aft-opencode",
        App::Pi => "@cortexkit/aft-pi",
    }
}

fn magic_context(app: App) -> &'static str {
    match app {
        App::OpenCode => "@cortexkit/opencode-magic-context",
        App::Pi => "@cortexkit/pi-magic-context",
    }
}

pub(super) fn entry(app: App, value: &Value) -> Option<&str> {
    match value {
        Value::String(source) => Some(source.as_str()),
        Value::Array(values) => values.first()?.as_str(),
        Value::Object(object) => {
            // OpenCode 2 documents `package`; Pi calls the field `source`.
            // Do not guess if an OpenCode object gives both and they conflict.
            let source = object.get("source");
            let package = (app == App::OpenCode)
                .then(|| object.get("package"))
                .flatten();
            match (package, source) {
                (Some(package), Some(source)) if package != source => None,
                (Some(value), _) | (_, Some(value)) => value.as_str(),
                _ => None,
            }
        }
        _ => None,
    }
    .filter(|source| !source.is_empty())
}

pub(super) fn selected(
    app: App,
    value: &Value,
    parts: &Parts,
    removing_aft: bool,
) -> Option<&'static str> {
    let name = old_name(app, value)?;
    if name == aft(app) && parts.aft
        || name == magic_context(app) && parts.magic_context
        || removing_aft && name == SHELL && !parts.bash_off
        || removing_aft && name == PATCH && !parts.apply_patch_off
    {
        Some(name)
    } else {
        None
    }
}

pub(super) fn old_name(app: App, value: &Value) -> Option<&'static str> {
    if app == App::OpenCode {
        match value.as_str() {
            Some(SHELL) => return Some(SHELL),
            Some(PATCH) => return Some(PATCH),
            _ => {}
        }
    }
    let source = identity(entry(app, value)?);
    [aft(app), magic_context(app)]
        .into_iter()
        .find(|name| source.is_package(name))
}

#[derive(serde::Deserialize, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Identity {
    Registry(String),
    Path(String),
    Other(String),
}

impl Identity {
    fn is_package(&self, name: &str) -> bool {
        match self {
            Self::Registry(package) => package == name,
            Self::Path(path) => {
                path == name
                    || path
                        .strip_suffix(name)
                        .is_some_and(|parent| parent.ends_with('/'))
            }
            Self::Other(_) => false,
        }
    }

    pub(super) fn name(&self) -> &str {
        match self {
            Self::Registry(name) | Self::Path(name) | Self::Other(name) => name,
        }
    }
}

pub(super) fn is(app: App, value: &Value, expected: &Identity) -> bool {
    entry(app, value).is_some_and(|source| identity(source) == *expected)
}

pub(super) fn copied_plugin(app: App, value: &Value, expected: &Identity) -> bool {
    let Some(value) = entry(app, value) else {
        return false;
    };
    let source = identity(value);
    let Identity::Path(path) = &source else {
        return false;
    };
    source != *expected
        && (path.starts_with('/') || drive_path(path))
        && path.ends_with(&format!(
            "/cortexkit/thalamus-harness/personal/app/{}",
            app.wire()
        ))
}

pub(super) fn identity(source: &str) -> Identity {
    if let Some(name) = registry_name(source.strip_prefix("npm:").unwrap_or(source)) {
        return Identity::Registry(name.to_owned());
    }
    if let Some(url) = source.strip_prefix("file:") {
        if let Some(path) = file_path(url) {
            return Identity::Path(path);
        }
    } else if (source.contains(['/', '\\']) || source.starts_with('.'))
        && (!source.contains(':') || drive_path(source))
    {
        return Identity::Path(normalize_path(source));
    }
    Identity::Other(source.to_owned())
}

fn registry_name(spec: &str) -> Option<&str> {
    let prefix = usize::from(spec.starts_with('@'));
    let (name, version) = spec[prefix..]
        .split_once('@')
        .map_or((spec, None), |(name, version)| {
            (&spec[..name.len() + prefix], Some(version))
        });
    if version.is_some_and(|version| {
        version.trim().is_empty()
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-+_^~*<>=| ".contains(&byte))
    }) {
        return None;
    }
    let valid = |component: &str| {
        !component.is_empty()
            && component
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    let is_name = if let Some(scoped) = name.strip_prefix('@') {
        scoped
            .split_once('/')
            .is_some_and(|(scope, package)| valid(scope) && valid(package))
    } else {
        valid(name)
    };
    is_name.then_some(name)
}

fn drive_path(path: &str) -> bool {
    matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

fn normalize_path(path: &str) -> String {
    let path = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    path.strip_prefix("./").unwrap_or(&path).to_owned()
}

fn file_path(url: &str) -> Option<String> {
    let url = url.split(['?', '#']).next()?;
    let path = if let Some(authority) = url.strip_prefix("//") {
        if authority.starts_with('/') {
            authority.to_owned()
        } else {
            let (host, rest) = authority.split_once('/')?;
            if host.eq_ignore_ascii_case("localhost") {
                format!("/{rest}")
            } else {
                format!("//{host}/{rest}")
            }
        }
    } else {
        url.to_owned()
    };
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hi = char::from(bytes.next()?).to_digit(16)?;
            let lo = char::from(bytes.next()?).to_digit(16)?;
            let decoded_byte = (hi * 16 + lo) as u8;
            if matches!(decoded_byte, 0 | b'/' | b'\\') {
                return None;
            }
            decoded.push(decoded_byte);
        } else {
            decoded.push(byte);
        }
    }
    let path = std::str::from_utf8(&decoded).ok()?;
    let path = path
        .strip_prefix('/')
        .filter(|path| drive_path(path))
        .unwrap_or(path);
    Some(normalize_path(path))
}
