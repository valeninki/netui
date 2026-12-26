//! Finds the `.network` file that a link uses without netui, and what it says about the
//! settings that a profile replaces.
//!
//! networkd tells which file a link uses. Once a profile is in use, that is netui's own file,
//! and the user's is the one behind it.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs, io, mem,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::{
    Profile,
    file::{Base, Dhcp},
    store::{self, OwnFile, PREFIX, Store},
};

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] store::Error),
    #[error("{} is not in a directory for .network files", .0.display())]
    Elsewhere(PathBuf),
    #[error("{} is based on another file of netui's", .0.display())]
    BasedOnNetui(PathBuf),
    #[error("Cannot read {}: {source}", path.display())]
    Unreadable { path: PathBuf, source: io::Error },
    #[error(
        "{} already sets {what}, so the profile can only change DNS servers and DoT",
        path.display()
    )]
    AlreadySet { path: PathBuf, what: &'static str },
}

/// Where `.network` files are. Only the helper's `main` knows the real directories.
#[derive(Debug, Clone)]
pub struct Directories {
    /// Those that networkd reads. A file in one of them hides those of the same name in the
    /// ones after it.
    pub networkd: Vec<PathBuf>,
    /// The one of them that netui's files go to.
    pub netui: PathBuf,
}

impl Directories {
    /// The user's own file for a link that uses the file `reported`, as networkd says.
    ///
    /// Fails if `profile` cannot be used together with that file.
    pub fn find(
        &self,
        store: &Store,
        reported: &Path,
        profile: &Profile,
    ) -> Result<OwnFile, Error> {
        let reported_file = self.locate(reported)?;
        let base = self.base_of(store, reported_file)?;
        let (directory, name) = match &base {
            Some(base) => {
                let file = self.locate(base)?;
                if self.base_of(store, file)?.is_some() {
                    return Err(Error::BasedOnNetui(reported.into()));
                }
                file
            }
            None => reported_file,
        };

        let path = directory.join(name);
        let drop_ins = self.drop_ins(name)?;
        let mut settings = Settings::default();
        settings.read(&path, &read(&path)?);
        for drop_in in &drop_ins {
            match read(drop_in) {
                Ok(text) => settings.read(drop_in, &text),
                // networkd skips links that lead nowhere.
                Err(Error::Unreadable { source, .. })
                    if source.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }

        if profile.address.is_some() {
            settings.require_no_address()?;
        }
        Ok(OwnFile {
            path,
            drop_ins,
            base: settings.base(),
        })
    }

    /// Whether any of the user's files is for certain Wi-Fi networks only. networkd then knows
    /// which file a network uses only once the link is connected to it.
    ///
    /// Files that cannot be read are left out. netui asks this without being root.
    pub fn depend_on_network(&self) -> bool {
        let mut files = BTreeMap::new();
        for directory in &self.networkd {
            for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
                let name = entry.file_name();
                let is_own = !name.as_bytes().starts_with(PREFIX.as_bytes());
                if is_own && name.as_bytes().ends_with(b".network") {
                    files.entry(name).or_insert(entry.path());
                }
            }
        }

        files.into_iter().any(|(name, path)| {
            let drop_ins = self.drop_ins(&name).unwrap_or_default();
            let mut texts = std::iter::once(path)
                .chain(drop_ins)
                .filter_map(|path| read(&path).ok());
            texts.any(|text| {
                let mut is_for_networks = false;
                for_each_setting(&text, |section, key, value| {
                    is_for_networks |=
                        section == "Match" && matches!(key, "SSID" | "BSSID") && !value.is_empty();
                });
                is_for_networks
            })
        })
    }

    /// The directory and the name of a file. The directory is spelled as in `self`, while
    /// networkd reports where it really is.
    fn locate<'a>(&'a self, file: &'a Path) -> Result<(&'a Path, &'a OsStr), Error> {
        let locate = || {
            let (parent, name) = (file.parent()?, file.file_name()?);
            let is_parent = |directory: &&PathBuf| {
                *directory == parent
                    || directory
                        .canonicalize()
                        .is_ok_and(|directory| directory == parent)
            };
            Some((self.networkd.iter().find(is_parent)?.as_path(), name))
        };
        locate().ok_or_else(|| Error::Elsewhere(file.into()))
    }

    /// What a file of netui's is based on. `None` for any other file.
    fn base_of(
        &self,
        store: &Store,
        (directory, name): (&Path, &OsStr),
    ) -> Result<Option<PathBuf>, Error> {
        match name.to_str() {
            Some(name) if directory == self.netui => Ok(store.base_of(name)?),
            _ => Ok(None),
        }
    }

    /// The drop-ins that networkd reads for the file `name`, in its order.
    fn drop_ins(&self, name: &OsStr) -> Result<Vec<PathBuf>, Error> {
        let mut directory_name = name.to_owned();
        directory_name.push(".d");

        let mut found = BTreeMap::new();
        for directory in &self.networkd {
            let directory = directory.join(&directory_name);
            let unreadable = |source| Error::Unreadable {
                path: directory.clone(),
                source,
            };
            let entries = match fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(unreadable(error)),
            };
            for entry in entries {
                let name = entry.map_err(unreadable)?.file_name();
                let is_hidden = name.as_bytes().starts_with(b".");
                if name.as_bytes().ends_with(b".conf") && !is_hidden {
                    let path = directory.join(&name);
                    found.entry(name).or_insert(path);
                }
            }
        }
        Ok(found.into_values().collect())
    }
}

/// networkd skips lines that are not UTF-8. None of the settings here can be in one.
fn read(path: &Path) -> Result<String, Error> {
    match fs::read(path) {
        Ok(text) => Ok(String::from_utf8_lossy(&text).into_owned()),
        Err(source) => Err(Error::Unreadable {
            path: path.into(),
            source,
        }),
    }
}

/// What a file and its drop-ins say about the settings that a static address replaces.
#[derive(Default)]
struct Settings {
    dhcp: Option<Dhcp>,
    route_metric: Option<u32>,
    /// From `[DHCP]`, the old name of the section. It counts only if there is no other.
    old_route_metric: Option<u32>,
    /// The file that sets an IPv4 address.
    address: Option<PathBuf>,
    /// The file that sets an IPv4 gateway.
    gateway: Option<PathBuf>,
}

impl Settings {
    fn read(&mut self, path: &Path, text: &str) {
        for_each_setting(text, |section, key, value| match (section, key) {
            ("Network", "DHCP") => self.dhcp = parse_dhcp(value).or(self.dhcp),
            ("DHCPv4", "RouteMetric") => {
                self.route_metric = value.parse().ok().or(self.route_metric);
            }
            ("DHCP", "RouteMetric") => {
                self.old_route_metric = value.parse().ok().or(self.old_route_metric);
            }
            // These clear everything that was set before, in any section.
            ("Network", "Address") if value.is_empty() => self.address = None,
            ("Network", "Gateway") if value.is_empty() => self.gateway = None,
            ("Network" | "Address", "Address") if is_ipv4(value) => {
                self.address = Some(path.into());
            }
            ("Network" | "Route" | "NextHop", "Gateway") if is_ipv4(value) => {
                self.gateway = Some(path.into());
            }
            _ => {}
        });
    }

    fn base(&self) -> Base {
        Base {
            dhcp: self.dhcp.unwrap_or(Dhcp::No),
            route_metric: self.route_metric.or(self.old_route_metric),
        }
    }

    /// networkd would use the address of the file as well as that of the profile. A gateway
    /// could only be cleared together with all other routes.
    fn require_no_address(&self) -> Result<(), Error> {
        for (path, what) in [
            (&self.address, "an IP address"),
            (&self.gateway, "a gateway"),
        ] {
            if let Some(path) = path.clone() {
                return Err(Error::AlreadySet { path, what });
            }
        }
        Ok(())
    }
}

/// Whether an `Address=` or `Gateway=` is for IPv4. A profile leaves IPv6 alone.
fn is_ipv4(value: &str) -> bool {
    !value.is_empty() && !value.contains(':') && value != "_ipv6ra"
}

/// `config_parse_dhcp` of systemd. `None` if networkd ignores the line.
fn parse_dhcp(value: &str) -> Option<Dhcp> {
    Some(match value {
        "ipv4" | "v4" => Dhcp::Ipv4,
        "ipv6" | "v6" => Dhcp::Ipv6,
        "both" => Dhcp::Yes,
        "none" => Dhcp::No,
        _ => match value.to_ascii_lowercase().as_str() {
            "yes" | "y" | "true" | "t" | "on" | "1" => Dhcp::Yes,
            "no" | "n" | "false" | "f" | "off" | "0" => Dhcp::No,
            _ => return None,
        },
    })
}

/// Calls `each` with the section, key and value of every setting. Reads the lines as
/// `config_parse` of systemd does.
fn for_each_setting(text: &str, mut each: impl FnMut(&str, &str, &str)) {
    let mut section = String::new();
    let mut parse = |line: &str| {
        let line = line.trim();
        if let Some(header) = line.strip_prefix('[') {
            section = header.trim_end_matches(']').into();
        } else if let Some((key, value)) = line.split_once('=') {
            each(&section, key.trim_end(), value.trim_start());
        }
    };

    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut line = String::new();
    for part in text.lines() {
        if part.trim_start().starts_with(['#', ';']) {
            continue;
        }
        line += part;
        // A backslash at the end continues the line, unless it is itself escaped.
        let backslashes = line.bytes().rev().take_while(|byte| *byte == b'\\');
        if backslashes.count() % 2 == 1 {
            line.pop();
            line.push(' ');
        } else {
            parse(&mem::take(&mut line));
        }
    }
    parse(&line);
}

#[cfg(test)]
mod tests;
