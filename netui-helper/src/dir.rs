//! A directory that is open, and changes to what is in it.
//!
//! Every name is looked up in the open directory and is one entry of it, never a path. No
//! link is followed, and nothing that exists is overwritten.

use std::{
    ffi::OsString,
    fs::File,
    io::{self, Write},
    os::{fd::OwnedFd, unix::ffi::OsStringExt},
    path::{Path, PathBuf},
};

use rustix::{
    fs::{AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, ResolveFlags},
    io::Errno,
};

use crate::store::Error;

pub struct Dir(OwnedFd);

const OPEN: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// networkd does not run as root and has to read everything.
const DIRECTORY_MODE: Mode = Mode::from_raw_mode(0o755);
const FILE_MODE: Mode = Mode::from_raw_mode(0o644);

impl Dir {
    /// Opens the directory at `path`, in which no part may be a link.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let name = path.to_string_lossy();
        let fd = rustix::fs::openat2(CWD, path, OPEN, Mode::empty(), ResolveFlags::NO_SYMLINKS)
            .map_err(failed("open", &name))?;
        Self::checked(fd, &name)
    }

    /// Opens a directory in this one. `None` if there is nothing with this name.
    pub fn subdirectory(&self, name: &str) -> Result<Option<Self>, Error> {
        match rustix::fs::openat(&self.0, name, OPEN, Mode::empty()) {
            Ok(fd) => Self::checked(fd, name).map(Some),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::NOTDIR | Errno::LOOP) => Err(Error::Untrusted {
                name: name.into(),
                reason: "it is not a directory",
            }),
            Err(error) => Err(failed("open", name)(error)),
        }
    }

    fn checked(fd: OwnedFd, name: &str) -> Result<Self, Error> {
        let stat = rustix::fs::fstat(&fd).map_err(failed("check", name))?;
        let user = rustix::process::geteuid().as_raw();
        match objection(stat.st_uid, stat.st_mode, user) {
            None => Ok(Self(fd)),
            Some(reason) => Err(Error::Untrusted {
                name: name.into(),
                reason,
            }),
        }
    }

    pub fn names(&self) -> Result<Vec<OsString>, Error> {
        let read = || {
            rustix::fs::Dir::read_from(&self.0)?
                .map(|entry| Ok(OsString::from_vec(entry?.file_name().to_bytes().to_vec())))
                .collect::<Result<Vec<_>, Errno>>()
        };
        let mut names = read().map_err(failed("read", "the directory"))?;
        names.retain(|name| name != "." && name != "..");
        Ok(names)
    }

    /// What `name` is, if it exists. A link is reported as such.
    pub fn file_type(&self, name: &str) -> Result<Option<FileType>, Error> {
        match rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(FileType::from_raw_mode(stat.st_mode))),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(failed("check", name)(error)),
        }
    }

    pub fn link_target(&self, name: &str) -> Result<PathBuf, Error> {
        let target =
            rustix::fs::readlinkat(&self.0, name, Vec::new()).map_err(failed("read", name))?;
        Ok(OsString::from_vec(target.into_bytes()).into())
    }

    pub fn create_directory(&self, name: &str) -> Result<Self, Error> {
        step()?;
        rustix::fs::mkdirat(&self.0, name, DIRECTORY_MODE).map_err(failed("create", name))?;
        step()?;
        let fd =
            rustix::fs::openat(&self.0, name, OPEN, Mode::empty()).map_err(failed("open", name))?;
        // The umask may have taken some of it away.
        rustix::fs::fchmod(&fd, DIRECTORY_MODE).map_err(failed("create", name))?;
        Self::checked(fd, name)
    }

    pub fn create_file(&self, name: &str, text: &str) -> Result<(), Error> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        step()?;
        let fd =
            rustix::fs::openat(&self.0, name, flags, FILE_MODE).map_err(failed("create", name))?;
        step()?;
        rustix::fs::fchmod(&fd, FILE_MODE).map_err(failed("create", name))?;
        step()?;
        File::from(fd)
            .write_all(text.as_bytes())
            .map_err(failed("write", name))
    }

    pub fn create_link(&self, name: &str, target: &Path) -> Result<(), Error> {
        step()?;
        rustix::fs::symlinkat(target, &self.0, name).map_err(failed("create", name))
    }

    /// Renames `from`. Fails if `to` exists.
    pub fn rename(&self, from: &str, to: &str) -> Result<(), Error> {
        self.rename_with(from, to, RenameFlags::NOREPLACE)
    }

    /// Swaps two names at once: there is no moment at which one of them is missing.
    pub fn exchange(&self, one: &str, other: &str) -> Result<(), Error> {
        self.rename_with(one, other, RenameFlags::EXCHANGE)
    }

    fn rename_with(&self, from: &str, to: &str, flags: RenameFlags) -> Result<(), Error> {
        step()?;
        rustix::fs::renameat_with(&self.0, from, &self.0, to, flags).map_err(failed("rename", from))
    }

    /// Removes a file, or a link but not what it leads to.
    pub fn remove_file(&self, name: &str) -> Result<(), Error> {
        step()?;
        rustix::fs::unlinkat(&self.0, name, AtFlags::empty()).map_err(failed("remove", name))
    }

    /// Removes what is in a directory, and opens it. `None` if it does not exist.
    ///
    /// Only files and links are expected in it. Another directory makes this fail.
    pub fn empty_directory(&self, name: &str) -> Result<Option<Self>, Error> {
        let Some(directory) = self.subdirectory(name)? else {
            return Ok(None);
        };
        for entry in directory.names()? {
            step()?;
            rustix::fs::unlinkat(&directory.0, &entry, AtFlags::empty())
                .map_err(failed("remove", &format!("{name}/{}", entry.display())))?;
        }
        Ok(Some(directory))
    }

    /// Removes a directory and what is in it, if it exists.
    pub fn remove_directory(&self, name: &str) -> Result<(), Error> {
        if self.empty_directory(name)?.is_none() {
            return Ok(());
        }
        step()?;
        rustix::fs::unlinkat(&self.0, name, AtFlags::REMOVEDIR).map_err(failed("remove", name))
    }
}

/// Why a directory cannot be used, if others than `user` could have a say in what is in it.
fn objection(owner: u32, mode: u32, user: u32) -> Option<&'static str> {
    if owner != user {
        Some("it belongs to another user")
    } else if mode & 0o022 != 0 {
        Some("other users can write to it")
    } else {
        None
    }
}

fn failed<E: Into<io::Error>>(action: &'static str, name: &str) -> impl FnOnce(E) -> Error {
    move |error| Error::Io {
        action,
        name: name.into(),
        source: error.into(),
    }
}

/// Runs before every single change, so that tests can stop there.
#[cfg(not(test))]
fn step() -> Result<(), Error> {
    Ok(())
}

#[cfg(test)]
use stop::step;

/// Stops the current thread's work after a number of changes, as if it had been killed.
#[cfg(test)]
pub mod stop {
    use std::{cell::Cell, io};

    use crate::store::Error;

    thread_local! {
        static CHANGES_LEFT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub fn step() -> Result<(), Error> {
        match CHANGES_LEFT.get() {
            // Stays at zero: whoever was killed does not clean up either.
            Some(0) => Err(Error::Io {
                action: "continue",
                name: "after the stop".into(),
                source: io::Error::other("stopped by the test"),
            }),
            left => {
                CHANGES_LEFT.set(left.map(|left| left - 1));
                Ok(())
            }
        }
    }

    /// Runs `work` and stops it after `changes` changes. The flag is false if it was done
    /// before that, so that more changes would make no difference.
    pub fn after<T>(changes: usize, work: impl FnOnce() -> T) -> (T, bool) {
        CHANGES_LEFT.set(Some(changes));
        let result = work();
        let is_stopped = CHANGES_LEFT.replace(None) == Some(0);
        (result, is_stopped)
    }
}

#[cfg(test)]
mod tests {
    use super::objection;

    #[test]
    fn only_a_directory_that_nobody_else_can_change_is_used() {
        for mode in [0o40755, 0o40700, 0o40555] {
            assert_eq!(objection(0, mode, 0), None, "{mode:o}");
        }
        for mode in [0o40775, 0o40757, 0o40777, 0o41777, 0o40720, 0o40702] {
            assert_eq!(
                objection(0, mode, 0),
                Some("other users can write to it"),
                "{mode:o}"
            );
        }
        for (owner, user) in [(1000, 0), (0, 1000)] {
            assert_eq!(
                objection(owner, 0o40755, user),
                Some("it belongs to another user")
            );
        }
    }
}
