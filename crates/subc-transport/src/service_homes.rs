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
    if let Some(folder) = value.map(PathBuf::from).filter(|path| path.is_absolute()) {
        return Ok(Some(folder));
    }
    let is_comment = |line: &str| line.trim_start().starts_with(['#', ';']);
    if definition
        .lines()
        .any(|line| line.contains(name) && !is_comment(line))
    {
        return Err(name);
    }
    Ok(None)
}

fn launchd_value(definition: &str, name: &str) -> Option<String> {
    let (_, rest) = definition.split_once(&format!("<key>{name}</key>"))?;
    let (value, _) = rest
        .trim_start()
        .strip_prefix("<string>")?
        .split_once("</string>")?;
    // Character references by number and CDATA sections aren't translated below.
    if value.contains("&#") || value.contains('<') {
        return None;
    }
    Some(
        value
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            // Last, because the text it stands for can look like the others.
            .replace("&amp;", "&"),
    )
}

fn systemd_value(definition: &str, name: &str) -> Option<String> {
    let start = format!("\"{name}=");
    let quoted = definition.lines().find_map(|line| {
        // systemd ignores spaces around the first equals sign.
        let (key, value) = line.split_once('=')?;
        if key.trim() != "Environment" {
            return None;
        }
        value.trim().strip_prefix(&start)?.strip_suffix('"')
    })?;
    let mut value = String::with_capacity(quoted.len());
    let mut characters = quoted.chars();
    while let Some(character) = characters.next() {
        value.push(match character {
            '\\' => match characters.next()? {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                other => other,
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
