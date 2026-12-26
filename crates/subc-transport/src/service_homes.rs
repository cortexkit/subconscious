//! Where the installed service keeps its data and its settings, for a program
//! whose own environment doesn't say it.
//!
//! A person can install CortexKit from a shell that sets `XDG_DATA_HOME` or
//! `XDG_CONFIG_HOME`. launchd and the systemd user manager don't read the
//! shell's start files, so `ck setup` writes these values into the definition of
//! the service. That file lies at a place that doesn't depend on them, which
//! also makes it the place where a program without the variables, such as one
//! that a desktop started, can learn them.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub const DATA_HOME: &str = "XDG_DATA_HOME";
pub const CONFIG_HOME: &str = "XDG_CONFIG_HOME";

/// The folders that a service definition names. Without a value, the service
/// uses the usual folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceHomes {
    pub data: Option<PathBuf>,
    pub config: Option<PathBuf>,
}

impl ServiceHomes {
    /// The folders in the text of a launchd or systemd definition, as `ck setup`
    /// writes it. Everything else in it is left alone.
    pub fn in_definition(definition: &str) -> Self {
        let folder = |name| folder(definition, name).ok().flatten();
        Self {
            data: folder(DATA_HOME),
            config: folder(CONFIG_HOME),
        }
    }

    /// Like [`Self::in_definition`], for a caller that acts on the service or
    /// writes its definition again. A variable that the definition mentions but
    /// whose folder can't be read is an error with the variable's name: taken as
    /// absent, the service would lose its folder.
    pub fn read_definition(definition: &str) -> Result<Self, &'static str> {
        Ok(Self {
            data: folder(definition, DATA_HOME)?,
            config: folder(definition, CONFIG_HOME)?,
        })
    }

    /// The folders that the installed service of the account with this home
    /// folder uses. `config_home` is another folder in which systemd may look
    /// for the definition.
    pub fn installed(home: &Path, config_home: Option<&Path>) -> Self {
        Self::installed_definition(home, config_home)
            .map(|definition| Self::in_definition(&definition))
            .unwrap_or_default()
    }

    /// The text of the definition that [`Self::installed`] reads.
    pub fn installed_definition(home: &Path, config_home: Option<&Path>) -> Option<String> {
        definition_places(home, config_home)
            .iter()
            .filter(|path| fs::symlink_metadata(path).is_ok_and(|found| found.is_file()))
            .find_map(|path| fs::read_to_string(path).ok())
    }

    /// The folders of the installed service that this process's environment
    /// doesn't have.
    pub fn missing_in_environment() -> Self {
        let own = |name| {
            env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let (data, config) = (own(DATA_HOME), own(CONFIG_HOME));
        match own("HOME") {
            Some(home) if data.is_none() || config.is_none() => Self::missing(&home, data, config),
            _ => Self::default(),
        }
    }

    fn missing(home: &Path, data: Option<PathBuf>, config: Option<PathBuf>) -> Self {
        let service = Self::installed(home, config.as_deref());
        // With another value in one variable, this process is meant for another
        // installation, such as a test's, and must not get half of this one.
        let is_another = |own: &Option<PathBuf>, service: &Option<PathBuf>, usual: &str| {
            own.as_ref()
                .is_some_and(|own| *own != service.clone().unwrap_or_else(|| home.join(usual)))
        };
        if is_another(&data, &service.data, ".local/share")
            || is_another(&config, &service.config, ".config")
        {
            return Self::default();
        }
        Self {
            data: service.data.filter(|_| data.is_none()),
            config: service.config.filter(|_| config.is_none()),
        }
    }

    /// Puts the folders of the installed service into the variables of this
    /// process where it has none, also for the programs that it starts.
    ///
    /// Call it before the first thread starts: other threads may read the variables.
    pub fn take_over() {
        let Self { data, config } = Self::missing_in_environment();
        for (name, folder) in [(DATA_HOME, data), (CONFIG_HOME, config)] {
            if let Some(folder) = folder {
                env::set_var(name, folder);
            }
        }
    }
}

fn definition_places(home: &Path, config_home: Option<&Path>) -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        return vec![home.join("Library/LaunchAgents/cortexkit.subc.plist")];
    }
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    config_home
        .filter(|folder| folder.is_absolute())
        .map(Path::to_path_buf)
        .into_iter()
        .chain([home.join(".config")])
        .map(|folder| folder.join("systemd/user/cortexkit-subc.service"))
        .collect()
}

/// The folder that `definition` names in the variable `name`, or an error with
/// the name when the definition mentions it in a way that can't be read.
fn folder(definition: &str, name: &'static str) -> Result<Option<PathBuf>, &'static str> {
    let value = if definition.trim_start().starts_with('<') {
        launchd_value(definition, name)
    } else {
        systemd_value(definition, name)
    };
    match value?.map(PathBuf::from) {
        Some(folder) if !folder.is_absolute() => Err(name),
        folder => Ok(folder),
    }
}

fn launchd_value(definition: &str, name: &'static str) -> Result<Option<String>, &'static str> {
    let definition = without_xml_comments(definition);
    match launchd_text(&definition, name).and_then(xml_text) {
        Some(value) => Ok(Some(value)),
        None if definition.contains(name) => Err(name),
        None => Ok(None),
    }
}

fn without_xml_comments(xml: &str) -> String {
    let mut kept = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some((before, comment)) = rest.split_once("<!--") {
        let Some((_, after)) = comment.split_once("-->") else {
            break;
        };
        kept.push_str(before);
        rest = after;
    }
    // A comment without an end stays, so that the file counts as unreadable.
    kept + rest
}

/// The text of the variable `name` in the environment that launchd gives the
/// service. `None` when it isn't there, or not in a way that is certain: launchd
/// takes a variable from no other place, and which of two values it takes isn't
/// documented.
fn launchd_text<'a>(definition: &'a str, name: &str) -> Option<&'a str> {
    // The open elements, each with the last key in it.
    let mut open: Vec<(&str, &str)> = Vec::new();
    let mut has_environment = false;
    let mut found = None;
    for part in definition.split('<').skip(1) {
        if part.starts_with("!--") || part.starts_with("![CDATA[") {
            return None;
        }
        // The XML declaration and the document type.
        if part.starts_with(['?', '!']) {
            continue;
        }
        let (tag, text) = part.split_once('>')?;
        if let Some(closed) = tag.strip_prefix('/') {
            if open.pop()?.0 != closed.trim_end() {
                return None;
            }
            continue;
        }
        let element = tag.trim_end_matches('/').split_whitespace().next()?;
        match open.as_mut_slice() {
            [.., (_, key)] if element == "key" => *key = text,
            [("plist", _), ("dict", "EnvironmentVariables")]
                if std::mem::replace(&mut has_environment, true) =>
            {
                return None;
            }
            [("plist", _), ("dict", "EnvironmentVariables"), ("dict", key)]
                if *key == name && (element != "string" || found.replace(text).is_some()) =>
            {
                return None;
            }
            _ => {}
        }
        if !tag.ends_with('/') {
            open.push((element, ""));
        }
    }
    found
}

fn xml_text(text: &str) -> Option<String> {
    // Character references by number aren't translated below.
    if text.contains("&#") {
        return None;
    }
    Some(
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            // Last, because the text it stands for can look like the others.
            .replace("&amp;", "&"),
    )
}

/// The value that systemd gives the service: the last one counts, and an empty
/// `Environment=` takes back all before it.
fn systemd_value(definition: &str, name: &'static str) -> Result<Option<String>, &'static str> {
    let mut value = Ok(None);
    let mut is_mentioned = false;
    let mut is_service = false;
    let mut goes_on = false;
    for line in definition.lines().map(str::trim_start) {
        // Also in the middle of a setting that has more than one line.
        if line.starts_with(['#', ';']) {
            continue;
        }
        let continues = std::mem::replace(&mut goes_on, line.ends_with('\\'));
        if continues {
            if line.contains(name) {
                value = Err(name);
            }
        } else if line.starts_with('[') {
            is_service = line.trim_end() == "[Service]";
        } else {
            // systemd ignores spaces around the first equals sign.
            match line.split_once('=') {
                Some((key, set)) if is_service && key.trim_end() == "Environment" => {
                    if set.trim().is_empty() {
                        value = Ok(None);
                    } else if set.contains(name) {
                        value = systemd_text(set.trim(), name).map(Some).ok_or(name);
                    }
                }
                _ => is_mentioned |= line.contains(name),
            }
        }
    }
    match value {
        Ok(None) if is_mentioned => Err(name),
        value => value,
    }
}

/// The value in `"name=value"`, as `ck setup` writes it. Other ways to write it,
/// and more than one variable in a line, aren't read.
fn systemd_text(set: &str, name: &str) -> Option<String> {
    let quoted = set
        .strip_prefix('"')?
        .strip_prefix(name)?
        .strip_prefix('=')?
        .strip_suffix('"')?;
    let mut value = String::with_capacity(quoted.len());
    let mut characters = quoted.chars();
    while let Some(character) = characters.next() {
        value.push(match character {
            '\\' => match characters.next()? {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                's' => ' ',
                other @ ('\\' | '"' | '\'') => other,
                // Character codes, and what systemd refuses.
                _ => return None,
            },
            // systemd replaces a single percent sign and the letter after it.
            '%' => characters.next().filter(|next| *next == '%')?,
            // The line sets more than this variable.
            '"' => return None,
            other => other,
        });
    }
    Some(value)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    fn some(path: &str) -> Option<PathBuf> {
        Some(PathBuf::from(path))
    }

    #[test]
    fn folders_are_read_from_both_kinds_of_definition() {
        let launchd = "<?xml version=\"1.0\"?>\n<plist><dict><key>Label</key><string>cortexkit.subc</string><key>EnvironmentVariables</key><dict>\n  <key>XDG_DATA_HOME</key>\n  <string>/Volumes/A &amp;amp; B</string><key>XDG_CONFIG_HOME</key><string>/etc/&lt;mine&gt;</string></dict></dict></plist>";
        assert_eq!(
            ServiceHomes::in_definition(launchd),
            ServiceHomes {
                data: some("/Volumes/A &amp; B"),
                config: some("/etc/<mine>"),
            }
        );
        let systemd = "[Service]\nExecStart=\"/x/ck-subc\"\nEnvironment=\"XDG_DATA_HOME=/srv/100%% \\\"mine\\\" \\\\ $x\"\n";
        assert_eq!(
            ServiceHomes::in_definition(systemd),
            ServiceHomes {
                data: some("/srv/100% \"mine\" \\ $x"),
                config: None,
            }
        );
        for without in [
            "",
            "<plist><dict/></plist>",
            "[Service]\nEnvironment=\"XDG_DATA_HOME=relative\"\n",
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/home/%u\"\n",
        ] {
            assert_eq!(
                ServiceHomes::in_definition(without),
                ServiceHomes::default(),
                "{without}"
            );
        }
    }

    #[test]
    fn a_folder_that_cannot_be_read_is_not_taken_as_absent() {
        let named = Ok(ServiceHomes {
            data: some("/srv/a = b"),
            config: None,
        });
        for spaced in [
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/srv/a = b\"\n",
            "[Service]\n  Environment = \"XDG_DATA_HOME=/srv/a = b\"  \n",
            "[Service]\n# not XDG_CONFIG_HOME\nEnvironment\t=\"XDG_DATA_HOME=/srv/a = b\"\n",
        ] {
            assert_eq!(ServiceHomes::read_definition(spaced), named, "{spaced}");
        }
        assert_eq!(
            ServiceHomes::read_definition("[Service]\nExecStart=\"/x/ck-subc\"\n"),
            Ok(ServiceHomes::default())
        );
        for unreadable in [
            "[Service]\nEnvironment=XDG_DATA_HOME=/srv/a\n",
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/srv/a\" \"B=c\"\n",
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/home/%u\"\n",
            "[Service]\nEnvironment=\"XDG_DATA_HOME=relative\"\n",
            "<plist><dict><key>XDG_DATA_HOME</key><string>/srv/&#97;</string></dict></plist>",
            "<plist><dict><key>XDG_DATA_HOME</key ><string>/srv/a</string></dict></plist>",
        ] {
            assert_eq!(
                ServiceHomes::read_definition(unreadable),
                Err(DATA_HOME),
                "{unreadable}"
            );
            assert_eq!(
                ServiceHomes::in_definition(unreadable),
                ServiceHomes::default(),
                "{unreadable}"
            );
        }
    }

    /// The definition in a launchd or systemd file counts as its service manager
    /// reads it, whatever a person left in the file besides.
    #[test]
    fn only_what_the_service_manager_reads_counts() {
        let launchd = |entries: &str, more: &str| {
            format!("<?xml version=\"1.0\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>EnvironmentVariables</key><dict>{entries}</dict>{more}<key>RunAtLoad</key><true/></dict></plist>\n")
        };
        let old = "<key>XDG_DATA_HOME</key><string>/old</string>";
        let current = "<key>XDG_DATA_HOME</key>\n<string>/current</string>";
        let named = |data: Option<&str>| {
            Ok(ServiceHomes {
                data: data.and_then(some),
                config: None,
            })
        };
        for (definition, data) in [
            (launchd(&format!("<!-- {old} -->{current}"), ""), Some("/current")),
            (launchd(&format!("<!--\n{old}\n-->\n{current}<!-- {old} -->"), ""), Some("/current")),
            (launchd(&format!("<!-- {old} -->"), ""), None),
            (launchd(&format!("<!-- <![CDATA[ -->{current}"), ""), Some("/current")),
            // Another dictionary isn't the environment of the service.
            (
                launchd(current, &format!("<key>Extra</key><dict>{old}</dict>")),
                Some("/current"),
            ),
            (
                format!("<plist><dict><key>Extra</key><dict><key>EnvironmentVariables</key><dict>{old}</dict></dict><key>EnvironmentVariables</key><dict>{current}</dict></dict></plist>"),
                Some("/current"),
            ),
            (
                "[Service]\n#Environment=\"XDG_DATA_HOME=/old\"\nEnvironment=\"XDG_DATA_HOME=/current\"\n ; Environment=\"XDG_DATA_HOME=/old\"\n".into(),
                Some("/current"),
            ),
            (
                "[Service]\nEnvironment=\"XDG_DATA_HOME=/old\"\nEnvironment=\"XDG_DATA_HOME=/current\"\n".into(),
                Some("/current"),
            ),
            (
                "[Service]\nEnvironment=XDG_DATA_HOME=/old\nEnvironment=\nEnvironment=\"XDG_DATA_HOME=/current\"\n".into(),
                Some("/current"),
            ),
            (
                "[Service]\nEnvironment=\"XDG_DATA_HOME=/old\"\nEnvironment=\n".into(),
                None,
            ),
            (
                "[Unit]\nEnvironment=\"XDG_DATA_HOME=/old\"\n[Service]\nEnvironment=\"XDG_DATA_HOME=/current\"\n[Install]\nEnvironment=\"XDG_DATA_HOME=/old\"\n".into(),
                Some("/current"),
            ),
            (
                "[Service]\nEnvironment=\"XDG_DATA_HOME=/a\\sb\\'c\"\n".into(),
                Some("/a b'c"),
            ),
        ] {
            assert_eq!(ServiceHomes::read_definition(&definition), named(data), "{definition}");
        }
        for unclear in [
            // Two values: neither is certain.
            launchd(&format!("{old}{current}"), ""),
            launchd(old, &format!("<key>EnvironmentVariables</key><dict>{current}</dict>")),
            launchd(&format!("{current}<!-- "), ""),
            launchd("<key>XDG_DATA_HOME</key><string><![CDATA[/a]]></string>", ""),
            launchd("<key>XDG_DATA_HOME</key><integer>1</integer>", ""),
            launchd("", current),
            // The last value counts, also when it's the one that can't be read.
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/old\"\nEnvironment=XDG_DATA_HOME=/current\n".into(),
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/old\"\nEnvironment=\"A=b\" \"XDG_DATA_HOME=/current\"\n".into(),
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/old\"\nEnvironment='XDG_DATA_HOME=/current'\n".into(),
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/old\"\nEnvironment=A=b \\\n# more\n\"XDG_DATA_HOME=/current\"\n".into(),
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/\\x41\"\n".into(),
        ] {
            assert_eq!(ServiceHomes::read_definition(&unclear), Err(DATA_HOME), "{unclear}");
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_process_gets_only_what_it_lacks_and_only_of_its_own_installation() {
        let root = ScratchDir::new("service-homes");
        let home = root.join("home");
        let missing = |data: Option<&str>, config: Option<&str>| {
            ServiceHomes::missing(&home, data.map(PathBuf::from), config.map(PathBuf::from))
        };
        assert_eq!(missing(None, None), ServiceHomes::default());

        let definition = definition_places(&home, None).remove(0);
        fs::create_dir_all(definition.parent().unwrap()).unwrap();
        let text = if cfg!(target_os = "macos") {
            "<plist><dict><key>EnvironmentVariables</key><dict><key>XDG_DATA_HOME</key><string>/other/data</string><key>XDG_CONFIG_HOME</key><string>/other/config</string></dict></dict></plist>"
        } else {
            "[Service]\nEnvironment=\"XDG_DATA_HOME=/other/data\"\nEnvironment=\"XDG_CONFIG_HOME=/other/config\"\n"
        };
        fs::write(&definition, text).unwrap();

        assert_eq!(
            missing(None, None),
            ServiceHomes {
                data: some("/other/data"),
                config: some("/other/config"),
            }
        );
        assert_eq!(
            missing(Some("/other/data"), None),
            ServiceHomes {
                data: None,
                config: some("/other/config"),
            }
        );
        assert_eq!(missing(Some("/a/test"), None), ServiceHomes::default());
        assert_eq!(missing(None, Some("/a/test")), ServiceHomes::default());
    }
}
