//! The files of all profiles in networkd's directory.
//!
//! For the network "Home" on `wlan0`:
//!
//! ```text
//! 00-netui-wifi-486f6d65-wlan0.network    -> 00-netui-wifi-486f6d65-wlan0.network.d/base
//! 00-netui-wifi-486f6d65-wlan0.network.d/
//!   base                                  -> the user's own file
//!   10-<name>.conf                        -> each drop-in of that file
//!   99-netui.conf                         the profile
//!   not-kept                              empty, only until the change is kept
//! 00-netui-wifi-486f6d65-wlan0.network.d.swap/
//! ```
//!
//! networkd reads neither `not-kept` nor the `.swap` directory. A new version is written to
//! `.swap` and then trades places with the version in use, which stays there until the new
//! one is kept. `not-kept` travels with the new version, so after a crash it tells which of
//! the two is which.
//!
//! What networkd has loaded can differ from the files while there is a `.swap` directory, and
//! resolved may not have started over yet. It is therefore removed only after both are done
//! ([`Store::clean_up`]).

use std::{
    io,
    path::{Path, PathBuf},
};

use rustix::fs::FileType;
use thiserror::Error;

use crate::{
    InterfaceName, Link, Profile, Ssid,
    dir::Dir,
    file::{self, Base},
};

#[derive(Debug, Error)]
pub enum Error {
    #[error("Cannot {action} {name}: {source}")]
    Io {
        action: &'static str,
        name: String,
        source: io::Error,
    },
    #[error("{name} cannot be used: {reason}")]
    Untrusted { name: String, reason: &'static str },
    #[error("The last change to this profile has not been kept or undone yet")]
    NotKeptYet,
    #[error("There is no change to keep or undo")]
    NothingToKeep,
    /// The profile is out of use, but networkd may still have it loaded.
    #[error("Some files of the profile are left: {0}")]
    Leftovers(Box<Self>),
}

/// The `.network` file that a link uses without netui. The caller has made sure that these
/// are networkd's own paths. They are absolute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnFile {
    pub path: PathBuf,
    /// In any order: networkd sorts them by name.
    pub drop_ins: Vec<PathBuf>,
    pub base: Base,
}

/// What [`Store::recover`] has found.
#[derive(Debug)]
pub struct Recovery {
    /// Links for which networkd may have loaded something else than what is there now.
    pub changed: Vec<Link>,
    /// Why some profiles are not finished. The next recovery tries again. Their links are in
    /// `changed` as well if networkd no longer finds the profile.
    pub failures: Vec<Error>,
}

impl Recovery {
    pub fn must_reload(&self) -> bool {
        !self.changed.is_empty()
    }
}

/// The names that belong to one profile.
struct Names {
    file: String,
    directory: String,
    swap: String,
}

pub(crate) const PREFIX: &str = "00-netui-";
const FILE: &str = ".network";
const DIRECTORY: &str = ".network.d";
const SWAP: &str = ".network.d.swap";

const BASE: &str = "base";
const PROFILE: &str = "99-netui.conf";
const NOT_KEPT: &str = "not-kept";

impl Names {
    /// The SSID is written in hex, so it cannot become part of a path.
    fn new(link: &Link) -> Self {
        let profile = match link {
            Link::Ethernet { interface } => format!("{PREFIX}ether-{}", interface.as_str()),
            Link::Wifi { interface, ssid } => {
                let ssid: String = ssid.as_str().bytes().map(|b| format!("{b:02x}")).collect();
                format!("{PREFIX}wifi-{ssid}-{}", interface.as_str())
            }
        };
        Self {
            file: format!("{profile}{FILE}"),
            directory: format!("{profile}{DIRECTORY}"),
            swap: format!("{profile}{SWAP}"),
        }
    }

    /// Where the link that networkd reads as a file leads to.
    fn target(&self) -> PathBuf {
        Path::new(&self.directory).join(BASE)
    }

    /// The link that one of its names belongs to. `None` for names that netui does not use.
    fn link_of(name: &str) -> Option<Link> {
        let profile = name.strip_prefix(PREFIX)?;
        // No two of these can be the end of the same name.
        let profile = [FILE, DIRECTORY, SWAP]
            .into_iter()
            .find_map(|end| profile.strip_suffix(end))?;
        let link = match profile.split_once('-')? {
            ("ether", interface) => Link::Ethernet {
                interface: InterfaceName::new(interface).ok()?,
            },
            ("wifi", rest) => {
                let (ssid, interface) = rest.split_once('-')?;
                Link::Wifi {
                    interface: InterfaceName::new(interface).ok()?,
                    ssid: Ssid::new(&from_hex(ssid)?).ok()?,
                }
            }
            _ => return None,
        };

        // Refuses other spellings, such as capital letters in the hex digits.
        let names = Self::new(&link);
        [names.file, names.directory, names.swap]
            .iter()
            .any(|known| known == name)
            .then_some(link)
    }
}

/// The name of the file that networkd reports for a link whose profile is in use.
pub fn file_name(link: &Link) -> String {
    Names::new(link).file
}

/// The link whose profile is in the file `name`, see [`file_name`]. `None` for every other name.
pub fn link_of_file(name: &str) -> Option<Link> {
    Names::link_of(name).filter(|link| file_name(link) == name)
}

fn from_hex(digits: &str) -> Option<Vec<u8>> {
    digits
        .as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Version {
    Kept,
    NotKept,
}

/// What there is of a profile.
struct Found {
    /// Whether networkd reads the version in use.
    is_linked: bool,
    in_use: Option<Version>,
    swap: Option<Version>,
}

/// Holds networkd's directory open.
///
/// After [`apply`](Self::apply), [`undo`](Self::undo) and [`remove`](Self::remove), networkd
/// has to load the files and resolved has to start over, followed by
/// [`clean_up`](Self::clean_up).
pub struct Store {
    directory: Dir,
}

impl Store {
    /// The directory must belong to the user that runs this, which is root for the helper,
    /// and nobody else may be able to write to it. No part of `path` may be a link.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let directory = Dir::open(path)?;
        Ok(Self { directory })
    }

    /// The user's own file that the profile with the file `name` is based on. `None` if
    /// `name` is not one of netui's.
    pub fn base_of(&self, name: &str) -> Result<Option<PathBuf>, Error> {
        let Some(link) = Names::link_of(name) else {
            return Ok(None);
        };
        let directory = Names::new(&link).directory;
        match self.directory.subdirectory(&directory)? {
            Some(version) => version.link_target(BASE).map(Some),
            None => Err(Error::Untrusted {
                name: name.into(),
                reason: "it was removed. Run \"networkctl reload\"",
            }),
        }
    }

    /// Puts a profile into use, for now. It has to be kept, or it is undone.
    ///
    /// If this fails, everything is as before.
    pub fn apply(&mut self, link: &Link, profile: &Profile, own: &OwnFile) -> Result<(), Error> {
        let names = Names::new(link);
        if self.look(&names)?.in_use == Some(Version::NotKept) {
            return Err(Error::NotKeptYet);
        }
        // What is left of an earlier change that networkd may not have loaded. `.swap` then has
        // to stay, or `recover` could not tell.
        let has_leftovers = self.settle(&names)?;

        let applied = self.replace(&names, &file::write(link, profile, own.base), own);
        if applied.is_err() && self.settle(&names).is_ok() && !has_leftovers {
            // What cannot be removed now is found by the next change or `recover`.
            let _ = self.directory.remove_directory(&names.swap);
        }
        applied
    }

    fn replace(&self, names: &Names, text: &str, own: &OwnFile) -> Result<(), Error> {
        let new = match self.directory.empty_directory(&names.swap)? {
            Some(emptied) => emptied,
            None => self.directory.create_directory(&names.swap)?,
        };
        new.create_file(NOT_KEPT, "")?;
        new.create_link(BASE, &own.path)?;
        for drop_in in &own.drop_ins {
            let name = drop_in.file_name().unwrap_or_default().to_string_lossy();
            // The number puts them before the profile, and leaves their order as it is.
            new.create_link(&format!("10-{name}"), drop_in)?;
        }
        new.create_file(PROFILE, text)?;

        let found = self.look(names)?;
        if found.in_use.is_some() {
            self.directory.exchange(&names.swap, &names.directory)?;
        } else {
            self.directory.rename(&names.swap, &names.directory)?;
        }
        if !found.is_linked {
            self.directory.create_link(&names.file, &names.target())?;
        }
        Ok(())
    }

    /// Makes the last change to a profile permanent. The version before it is removed.
    pub fn keep(&mut self, link: &Link) -> Result<(), Error> {
        let names = Names::new(link);
        self.require_not_kept(&names)?;
        if let Some(in_use) = self.directory.subdirectory(&names.directory)? {
            in_use.remove_file(NOT_KEPT)?;
        }
        // It is kept from here on. An old version that cannot be removed does no harm, and is
        // found by the next change or `recover`.
        let _ = self.directory.remove_directory(&names.swap);
        Ok(())
    }

    /// Goes back to the version before the last change, or to no profile if there was none.
    pub fn undo(&mut self, link: &Link) -> Result<(), Error> {
        let names = Names::new(link);
        self.require_not_kept(&names)?;
        self.settle(&names).map(drop)
    }

    /// Takes a profile out of use for good. The user's own file applies again.
    ///
    /// Returns whether networkd has to load the files. It has to after [`Error::Leftovers`] as
    /// well, and the next change or `recover` finishes such a removal. After any other error, the
    /// profile is as before.
    pub fn remove(&mut self, link: &Link) -> Result<bool, Error> {
        let names = Names::new(link);
        let found = self.look(&names)?;
        if found.in_use == Some(Version::NotKept) {
            return Err(Error::NotKeptYet);
        }
        if found.is_linked {
            self.directory.remove_file(&names.file)?;
        }
        let settled = self.settle(&names);
        let has_leftovers = settled.map_err(|error| Error::Leftovers(error.into()))?;
        Ok(found.is_linked || has_leftovers)
    }

    /// Removes versions that are no longer in use, once networkd has loaded the others and
    /// resolved has started over. After that, [`recover`](Self::recover) finds nothing to do.
    pub fn clean_up(&mut self) -> Result<(), Error> {
        let mut result = Ok(());
        for link in self.links()? {
            // One that fails does not stop the others.
            result = result.and(self.clean_up_one(&Names::new(&link)));
        }
        result
    }

    fn clean_up_one(&self, names: &Names) -> Result<(), Error> {
        if self.look(names)?.in_use == Some(Version::NotKept) {
            // The other version is still needed to undo this one.
            return Ok(());
        }
        self.directory.remove_directory(&names.swap)
    }

    /// Undoes every change that was not kept, and finishes what was interrupted. To be called
    /// at the start, when nobody is left who could keep a change.
    pub fn recover(&mut self) -> Result<Recovery, Error> {
        let mut recovery = Recovery {
            changed: Vec::new(),
            failures: Vec::new(),
        };
        for link in self.links()? {
            let names = Names::new(&link);
            let is_changed = self.settle(&names).unwrap_or_else(|error| {
                recovery.failures.push(error);
                self.is_out_of_use(&names)
            });
            if is_changed {
                recovery.changed.push(link);
            }
        }
        Ok(recovery)
    }

    /// Whether networkd would no longer find a profile that could not be settled. It may still
    /// have it loaded.
    ///
    /// Otherwise the version in use is one that was not kept. networkd may not have loaded that
    /// yet, and must not be made to.
    fn is_out_of_use(&self, names: &Names) -> bool {
        self.look(names).is_ok_and(|found| !found.is_linked)
    }

    /// Leaves a kept version in use, or none. Returns whether networkd may have loaded
    /// anything else.
    ///
    /// Can be stopped after any change and started again.
    fn settle(&self, names: &Names) -> Result<bool, Error> {
        let found = self.look(names)?;
        match (found.in_use, found.swap) {
            (Some(Version::NotKept), Some(Version::Kept)) => {
                self.directory.exchange(&names.swap, &names.directory)?;
            }
            (Some(Version::NotKept), _) => {
                if found.is_linked {
                    self.directory.remove_file(&names.file)?;
                }
                self.set_aside(names)?;
            }
            // Its removal was interrupted.
            (Some(Version::Kept), _) if !found.is_linked => self.set_aside(names)?,
            (_, None) => return Ok(false),
            (_, Some(_)) => {}
        }
        Ok(true)
    }

    /// Moves the version in use, which networkd no longer reads, out of the way.
    fn set_aside(&self, names: &Names) -> Result<(), Error> {
        self.directory.remove_directory(&names.swap)?;
        self.directory.rename(&names.directory, &names.swap)
    }

    fn require_not_kept(&self, names: &Names) -> Result<(), Error> {
        match self.look(names)?.in_use {
            Some(Version::NotKept) => Ok(()),
            _ => Err(Error::NothingToKeep),
        }
    }

    /// Fails if a name is taken by something that netui does not create.
    fn look(&self, names: &Names) -> Result<Found, Error> {
        let is_linked = match self.directory.file_type(&names.file)? {
            None => false,
            Some(FileType::Symlink)
                if self.directory.link_target(&names.file)? == names.target() =>
            {
                true
            }
            Some(_) => {
                return Err(Error::Untrusted {
                    name: names.file.clone(),
                    reason: "netui did not create it",
                });
            }
        };
        Ok(Found {
            is_linked,
            in_use: self.version(&names.directory)?,
            swap: self.version(&names.swap)?,
        })
    }

    fn version(&self, name: &str) -> Result<Option<Version>, Error> {
        let Some(directory) = self.directory.subdirectory(name)? else {
            return Ok(None);
        };
        Ok(Some(match directory.file_type(NOT_KEPT)? {
            Some(_) => Version::NotKept,
            None => Version::Kept,
        }))
    }

    /// The links that have a profile, or what is left of one.
    fn links(&self) -> Result<Vec<Link>, Error> {
        let mut links = Vec::new();
        for name in self.directory.names()? {
            if let Some(link) = name.to_str().and_then(Names::link_of)
                && !links.contains(&link)
            {
                links.push(link);
            }
        }
        Ok(links)
    }
}

#[cfg(test)]
mod tests;
