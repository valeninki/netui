//! Directories of a test's own, in place of those that networkd reads.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

use crate::{own_file::Directories, store::Store};

/// `etc`, `run`, `local` and `usr` stand for the four directories. The last two do not exist
/// until something is written to them.
pub struct TestDirectories {
    root: PathBuf,
}

impl TestDirectories {
    pub fn new() -> Self {
        static CREATED: AtomicU32 = AtomicU32::new(0);
        // `Store::open` refuses links in the path.
        let temporary = std::env::temp_dir().canonicalize().unwrap();
        let root = temporary.join(format!(
            "netui-helper-{}-{}",
            std::process::id(),
            CREATED.fetch_add(1, Ordering::Relaxed)
        ));
        for directory in ["etc", "run"] {
            let path = root.join(directory);
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { root }
    }

    pub fn all(&self) -> Directories {
        Directories {
            networkd: ["etc", "run", "local", "usr"]
                .map(|directory| self.path(directory))
                .into(),
            netui: self.path("run"),
        }
    }

    pub fn store(&self) -> Store {
        Store::open(&self.path("run")).unwrap()
    }

    /// `name` starts with one of the directories.
    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// The names in a directory, sorted.
    pub fn names(&self, directory: &str) -> Vec<String> {
        names_in(&self.path(directory))
    }
}

impl Drop for TestDirectories {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Nothing if there is no such directory.
pub fn names_in(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}
