//! Whether this computer's C library is new enough for the Linux app.
//!
//! CortexKit's own programs run on older systems than the app does. The system
//! refuses to start a program that needs a newer glibc, so setup reads that need
//! from the downloaded program before it puts the app in place.

use std::fmt;

/// The version of a system or of a part of it, such as glibc. Its numbers are
/// compared one by one: 2.9 is older than 2.35.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Version(Vec<u32>);

impl Version {
    pub(super) fn parse(text: &str) -> Option<Self> {
        text.split('.')
            .map(|number| number.parse().ok())
            .collect::<Option<Vec<_>>>()
            .map(Self)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (at, number) in self.0.iter().enumerate() {
            if at > 0 {
                formatter.write_str(".")?;
            }
            write!(formatter, "{number}")?;
        }
        Ok(())
    }
}

/// Why the app can't run here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Unmet {
    needs: Version,
    /// `None` on a system without glibc.
    has: Option<Version>,
}

impl Unmet {
    #[cfg(test)]
    pub(super) fn sample() -> Self {
        Self {
            needs: Version(vec![2, 38]),
            has: Some(Version(vec![2, 35])),
        }
    }

    pub(super) fn needs(&self) -> &Version {
        &self.needs
    }

    pub(super) fn cause(&self) -> cortexkit_causes::Cause {
        crate::causes::setup::system_too_old(
            "linux",
            self.has.as_ref().map(ToString::to_string),
            Some(self.needs.to_string()),
        )
    }

    /// The need and what this computer has. `app` names the app, with its
    /// version if there is another one beside it.
    fn compared(&self, app: &str) -> String {
        let needs = &self.needs;
        match &self.has {
            Some(has) => format!(
                "{app} needs a newer Linux than this one (glibc {needs} or newer, this computer has {has})"
            ),
            None => format!(
                "{app} needs a Linux with glibc {needs} or newer, and this computer has no glibc"
            ),
        }
    }

    /// What a person reads when the app was left out of an installation.
    pub(super) fn left_out(&self) -> String {
        format!(
            "{}. CortexKit itself works here, and you can use Alfonso on another computer.",
            self.compared("Alfonso")
        )
    }

    /// What a person reads when an installed app stays at its version.
    pub(super) fn stays(&self, version: &str) -> String {
        format!(
            "{}, so the Alfonso you have stays installed.",
            self.compared(&format!("Alfonso {version}"))
        )
    }
}

enum Running {
    Glibc(Version),
    NoGlibc,
    /// The version can't be read, or this isn't Linux.
    Unknown,
}

fn running() -> Running {
    #[cfg(feature = "test-support")]
    if let Ok(version) = std::env::var("CK_TEST_GLIBC_VERSION") {
        return Version::parse(&version).map_or(Running::NoGlibc, Running::Glibc);
    }
    if !cfg!(target_os = "linux") {
        return Running::Unknown;
    }
    let Some(version) = subc_os::glibc_version() else {
        return Running::NoGlibc;
    };
    Version::parse(&version).map_or_else(
        || {
            super::presentation::log(format!("could not read this glibc version: {version:?}"));
            Running::Unknown
        },
        Running::Glibc,
    )
}

/// Compare `needs` with this computer. A version that can't be read holds
/// nothing up.
pub(super) fn unmet(needs: Version) -> Option<Unmet> {
    let has = match running() {
        Running::Glibc(has) if has < needs => Some(has),
        Running::NoGlibc => None,
        Running::Glibc(_) | Running::Unknown => return None,
    };
    Some(Unmet { needs, has })
}

/// Why the programs of an extracted app archive can't run here, if they can't.
/// They are only read. A file that can't be read holds nothing up.
#[cfg(target_os = "linux")]
pub(super) fn unmet_by(app: &std::path::Path) -> Option<Unmet> {
    let programs = std::iter::once(app.to_owned()).chain(super::desktop::helper_paths(app));
    let needs = programs
        .filter(|program| program.is_file())
        .filter_map(|program| {
            elf::needs(&program).unwrap_or_else(|error| {
                super::presentation::log(format!(
                    "could not read which glibc {} needs: {error}",
                    program.display()
                ));
                None
            })
        })
        .max()?;
    unmet(needs)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn unmet_by(_app: &std::path::Path) -> Option<Unmet> {
    None
}

#[cfg(target_os = "linux")]
mod elf {
    use std::{error::Error, fs::File, path::Path};

    use object::{
        elf::FileHeader64,
        read::{elf::FileHeader as _, ReadCache, StringTable},
        Endianness,
    };

    use super::Version;

    /// The newest glibc that `program` asks for. `None` for a static program and
    /// for one of another C library.
    ///
    /// The mark for an optional (weak) need is ignored: not every linker writes
    /// it, so the same app could have another answer on another processor.
    pub(super) fn needs(program: &Path) -> Result<Option<Version>, Box<dyn Error>> {
        // The app's main program is large. The cache reads only the few parts
        // of the file that are looked at.
        let data = ReadCache::new(File::open(program)?);
        let data = &data;
        let header = FileHeader64::<Endianness>::parse(data)?;
        let endian = header.endian()?;
        let sections = header.sections(endian, data)?;
        let Some((mut libraries, names)) = sections.gnu_verneed(endian, data)? else {
            return Ok(None);
        };
        let names: StringTable<'_, _> = sections.strings(endian, data, names)?;
        let mut newest = None;
        while let Some((_, mut versions)) = libraries.next()? {
            while let Some(version) = versions.next()? {
                let name = std::str::from_utf8(version.name(endian, names)?)?;
                newest = newest.max(name.strip_prefix("GLIBC_").and_then(Version::parse));
            }
        }
        Ok(newest)
    }
}

#[cfg(test)]
mod tests;
