//! A scratch directory for one test, removed when the test lets go of it.

use std::path::{Path, PathBuf};

/// A fresh directory under the system temp dir, removed when dropped. Its
/// name says which test file (`prefix`) and which test (`tag`) made it, and
/// carries the process id and random bits, so tests running side by side
/// never share one, and a crashed run's leftovers can be told apart.
///
/// Hold it for as long as the directory is used: the directory goes with the
/// value, so `let _ = Scratch::new(..)` would remove it at once.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new(prefix: &str, tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "nems-{prefix}-{tag}-{}-{:x}",
            std::process::id(),
            nems::library::random_u128() as u64
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// `library` inside, not made: a test that serves it leaves that to
    /// nems, and one that needs it there makes it.
    pub fn lib(&self) -> PathBuf {
        self.0.join("library")
    }

    /// `library` inside, made.
    pub fn create_lib(&self) -> PathBuf {
        self.create_dir("library")
    }

    /// A directory called `name` inside, made.
    pub fn create_dir(&self, name: &str) -> PathBuf {
        let dir = self.0.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
