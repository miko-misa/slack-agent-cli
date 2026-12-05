//! `~/.config/slka`: ownership checks, the lock, and atomic replacement
//! (docs/DESIGN.md 3.4).

use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

const LOCK_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
    owner: u32,
}

/// The exclusive lock. Dropping it unlocks.
pub struct Lock {
    file: File,
    path: PathBuf,
}

fn local(path: &Path, what: impl std::fmt::Display) -> Error {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    Error::Local(format!("~/.config/slka ({name}): {what}"))
}

impl Store {
    /// Opens the directory, creating it when `create` is set. `None` means it
    /// does not exist, so nothing has been registered yet.
    pub fn open(home: &Path, create: bool) -> Result<Option<Store>> {
        let home = home.canonicalize().map_err(|e| Error::Local(format!("home directory: {e}")))?;
        let owner = fs::metadata(&home).map_err(|e| local(&home, e))?.uid();
        let wanted = home.join(".config").join("slka");
        // Check each step before making the next one, so that a link can never
        // make this create anything outside the home directory.
        let mut dir = home.clone();
        for step in [&home.join(".config"), &wanted] {
            match step.canonicalize() {
                Ok(real) => dir = real,
                Err(e) if e.kind() == ErrorKind::NotFound && !create => return Ok(None),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    DirBuilder::new().mode(0o700).create(step).map_err(|e| local(step, e))?;
                    dir = step.canonicalize().map_err(|e| local(step, e))?;
                }
                Err(e) => return Err(local(step, e)),
            }
            if !dir.starts_with(&home) {
                return Err(local(step, "resolves to a place outside your home directory"));
            }
        }
        let meta = fs::metadata(&dir).map_err(|e| local(&dir, e))?;
        if !meta.is_dir() {
            return Err(local(&dir, "is not a directory"));
        }
        let store = Store { dir, owner };
        store.check(&store.dir, &meta, "700")?;
        Ok(Some(store))
    }

    fn check(&self, path: &Path, meta: &Metadata, mode: &str) -> Result<()> {
        if meta.uid() != self.owner {
            return Err(local(path, "belongs to another user"));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(local(path, format!("is open to other users; run: chmod {mode}")));
        }
        Ok(())
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Checks an existing file before it is opened. Returns whether it exists.
    fn vet(&self, path: &Path) -> Result<bool> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(local(path, e)),
        };
        if !meta.is_file() {
            return Err(local(path, "is not a regular file"));
        }
        self.check(path, &meta, "600")?;
        Ok(true)
    }

    /// Reads a whole file. Missing files are empty. Bytes that are not UTF-8 can
    /// only come from damage; they become U+FFFD and the line is ignored later.
    pub fn read(&self, name: &str) -> Result<String> {
        let path = self.path(name);
        if !self.vet(&path)? {
            return Ok(String::new());
        }
        match fs::read(&path) {
            Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(local(&path, e)),
        }
    }

    /// Opens for reading and appending. Call only while holding the lock.
    pub fn open_append(&self, name: &str) -> Result<(File, String)> {
        let path = self.path(name);
        self.vet(&path)?;
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| local(&path, e))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|e| local(&path, e))?;
        Ok((file, String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Replaces a whole file. Call only while holding the lock.
    pub fn replace(&self, name: &str, text: &str) -> Result<()> {
        let path = self.path(name);
        self.vet(&path)?;
        let temp = self.path(&format!("{name}.new"));
        let write = || -> std::io::Result<()> {
            match fs::remove_file(&temp) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            fs::rename(&temp, &path)
        };
        write().map_err(|e| {
            let _ = fs::remove_file(&temp);
            local(&path, e)
        })
    }

    pub fn modified(&self) -> Option<std::time::SystemTime> {
        fs::metadata(&self.dir).and_then(|m| m.modified()).ok()
    }

    /// Waits at most 5 seconds, and never past the deadline of the command.
    pub fn lock(&self, deadline: Instant) -> Result<Lock> {
        let path = self.path("lock");
        self.vet(&path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|e| local(&path, e))?;
        let give_up = deadline.min(Instant::now() + LOCK_WAIT);
        loop {
            if Instant::now() >= deadline {
                return Err(local(&path, "no time left"));
            }
            match file.try_lock() {
                Ok(()) => return Ok(Lock { file, path }),
                Err(TryLockError::WouldBlock) if Instant::now() < give_up => {
                    sleep(Duration::from_millis(3));
                }
                Err(TryLockError::WouldBlock) => return Err(local(&path, "is in use by another slka")),
                Err(TryLockError::Error(e)) => return Err(local(&path, e)),
            }
        }
    }
}

impl Lock {
    /// True while the path still names the file that is locked here. If the
    /// directory was deleted or replaced, another process may hold a different
    /// lock, and numbers reserved under this one must not be shown.
    pub fn still_current(&self) -> bool {
        match (self.file.metadata(), fs::symlink_metadata(&self.path)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A home directory that is removed when the test ends.
    pub struct Home(pub PathBuf);

    impl Home {
        pub fn new() -> Home {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("slka-test-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Home(dir)
        }

        pub fn store(&self) -> Store {
            Store::open(&self.0, true).unwrap().unwrap()
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub fn soon() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    fn mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn creates_private_files() {
        let home = Home::new();
        assert!(Store::open(&home.0, false).unwrap().is_none());
        let store = home.store();
        store.replace("tokens", "a\n").unwrap();
        store.replace("tokens", "b\n").unwrap();
        assert_eq!(store.read("tokens").unwrap(), "b\n");
        assert_eq!(store.read("names").unwrap(), "");
        let meta = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        assert_eq!(meta(&store.dir), 0o700);
        assert_eq!(meta(&store.path("tokens")), 0o600);
        assert!(!store.path("tokens.new").exists());
    }

    #[test]
    fn refuses_unsafe_places() {
        let home = Home::new();
        let store = home.store();
        mode(&store.dir, 0o750);
        assert!(Store::open(&home.0, false).is_err());
        mode(&store.dir, 0o700);

        store.replace("tokens", "a\n").unwrap();
        mode(&store.path("tokens"), 0o644);
        assert!(store.read("tokens").is_err());
        fs::remove_file(store.path("tokens")).unwrap();
        fs::write(home.0.join("elsewhere"), "x").unwrap();
        mode(&home.0.join("elsewhere"), 0o600);
        symlink(home.0.join("elsewhere"), store.path("tokens")).unwrap();
        assert!(store.read("tokens").is_err());
        assert!(store.replace("tokens", "a").is_err());
    }

    #[test]
    fn refuses_a_parent_link_that_leaves_home() {
        let (home, outside) = (Home::new(), Home::new());
        DirBuilder::new().mode(0o700).create(outside.0.join("slka")).unwrap();
        symlink(&outside.0, home.0.join(".config")).unwrap();
        assert!(Store::open(&home.0, false).is_err());
        fs::remove_dir(outside.0.join("slka")).unwrap();
        assert!(Store::open(&home.0, true).is_err());
        assert!(!outside.0.join("slka").exists());
        // A link that stays inside the home directory is fine.
        let home = Home::new();
        fs::create_dir(home.0.join("dotfiles")).unwrap();
        symlink(home.0.join("dotfiles"), home.0.join(".config")).unwrap();
        home.store();
    }

    #[test]
    fn notices_a_replaced_lock() {
        let home = Home::new();
        let store = home.store();
        let lock = store.lock(soon()).unwrap();
        assert!(lock.still_current());
        fs::remove_dir_all(&store.dir).unwrap();
        assert!(!lock.still_current());
        let _other = home.store().lock(soon()).unwrap();
        assert!(!lock.still_current());
    }
}
