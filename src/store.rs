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

/// Checks every folder from the root down to `dir`, `dir` included: each belongs
/// to `owner` or root, is not a link, and cannot be written by others unless it
/// is sticky like /tmp, where nobody can move what another user made. Going down
/// from the root means that each folder is trusted before anything in it is
/// looked at. `dir` must have no links in it, so a link found here means that
/// something was swapped in. Other processes of the same user are trusted; they
/// can read the token anyway.
fn trusted(dir: &Path, owner: u32) -> std::result::Result<(), String> {
    if !dir.is_absolute() {
        return Err("is not a full path".into());
    }
    let mut chain: Vec<&Path> = dir.ancestors().collect();
    chain.reverse();
    for path in chain {
        let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        let shown = || crate::render::clean_line(&path.to_string_lossy());
        if !meta.is_dir() {
            return Err(format!("{} is a link or not a directory", shown()));
        }
        if meta.uid() != owner && meta.uid() != 0 {
            return Err(format!("{} belongs to another user", shown()));
        }
        if meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0 {
            return Err(format!("{} can be changed by other users", shown()));
        }
    }
    Ok(())
}

/// Makes sure that no other user can change what `dir` names or put anything in
/// it: the folders above are `trusted`, and `dir` belongs to `owner` and only
/// `owner` can write to it.
pub fn guarded(dir: &Path, owner: u32) -> std::result::Result<(), String> {
    trusted(dir, owner)?;
    let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if meta.uid() != owner {
        return Err("belongs to another user".into());
    }
    if meta.mode() & 0o022 != 0 {
        return Err("can be changed by other users; run: chmod go-w on it".into());
    }
    Ok(())
}

/// A folder under the home directory that only its owner can open, such as
/// `~/.config/slka`. Each folder is checked before anything is made in it, so
/// that a link can never make this create anything outside the home directory.
/// `None` means it does not exist and `create` is off. Returns the folder and its
/// owner.
pub fn private_dir(home: &Path, steps: &[&str], create: bool) -> Result<Option<(PathBuf, u32)>> {
    let label = format!("~/{}", steps.join("/"));
    let fail = |what: &dyn std::fmt::Display| Error::Local(format!("{label}: {what}"));
    let home = home.canonicalize().map_err(|e| Error::Local(format!("home directory: {e}")))?;
    let owner = fs::metadata(&home).map_err(|e| fail(&e))?.uid();
    trusted(&home, owner).map_err(|e| Error::Local(format!("home directory: {e}")))?;
    let mut dir = home.clone();
    for (i, step) in steps.iter().enumerate() {
        let here = format!("~/{}", steps[..=i].join("/"));
        let fail = |what: &dyn std::fmt::Display| Error::Local(format!("{here}: {what}"));
        let next = dir.join(step);
        match next.canonicalize() {
            Ok(real) => dir = real,
            Err(e) if e.kind() == ErrorKind::NotFound && !create => return Ok(None),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Another slka may make it at the same moment; it is checked below.
                match DirBuilder::new().mode(0o700).create(&next) {
                    Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(fail(&e)),
                    _ => {}
                }
                dir = next.canonicalize().map_err(|e| fail(&e))?;
            }
            Err(e) => return Err(fail(&e)),
        }
        if !dir.starts_with(&home) {
            return Err(fail(&"resolves to a place outside your home directory"));
        }
        // Trusted before anything is made in it.
        trusted(&dir, owner).map_err(|e| fail(&e))?;
    }
    guarded(&dir, owner).map_err(|e| fail(&e))?;
    let meta = fs::metadata(&dir).map_err(|e| fail(&e))?;
    if meta.mode() & 0o077 != 0 {
        return Err(fail(&format!("is open to other users; run: chmod 700 {label}")));
    }
    Ok(Some((dir, owner)))
}

impl Store {
    /// Opens the directory, creating it when `create` is set. `None` means it
    /// does not exist, so nothing has been registered yet.
    pub fn open(home: &Path, create: bool) -> Result<Option<Store>> {
        let found = private_dir(home, &[".config", "slka"], create)?;
        Ok(found.map(|(dir, owner)| Store { dir, owner }))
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
    fn refuses_a_parent_that_others_can_change() {
        let home = Home::new();
        let store = home.store();
        let config = home.0.join(".config");
        mode(&config, 0o777);
        let error = Store::open(&home.0, false).unwrap_err();
        assert!(error.message().contains("/.config can be changed by other users"), "{error:?}");
        // A sticky folder such as /tmp is fine.
        mode(&config, 0o1777);
        Store::open(&home.0, false).unwrap().unwrap();
        mode(&config, 0o700);
        drop(store);
    }

    #[test]
    fn a_link_on_the_way_means_a_swap() {
        let home = Home::new();
        let real = home.0.canonicalize().unwrap();
        let owner = fs::metadata(&real).unwrap().uid();
        fs::create_dir(real.join("a")).unwrap();
        fs::create_dir(real.join("a/b")).unwrap();
        assert_eq!(guarded(&real.join("a/b"), owner), Ok(()));
        symlink(real.join("a"), real.join("link")).unwrap();
        assert!(
            guarded(&real.join("link/b"), owner).unwrap_err().ends_with("/link is a link or not a directory")
        );
        assert!(guarded(&real.join("link"), owner).unwrap_err().contains("is a link"));
        assert!(guarded(Path::new("a/b"), owner).is_err());
        assert!(guarded(&real.join("a/b"), owner + 1).unwrap_err().contains("another user"));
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
