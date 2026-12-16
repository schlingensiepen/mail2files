//! File system helpers shared by target plugins.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static LINK_FALLBACK_WARNED: AtomicBool = AtomicBool::new(false);

/// Writes `data` to `path` atomically: the bytes go to a hidden temporary
/// file with a unique name in the same directory, which is (optionally)
/// synced and then renamed over the destination. With `fsync` the directory
/// is synced as well, so the new name survives a crash. Concurrent writers
/// never share a temporary file; the last rename wins.
pub fn write_atomic(path: &Path, data: &[u8], fsync: bool) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".{}-{unique}.part", std::process::id()));
    let tmp = dir.join(tmp_name);
    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(data)?;
        if fsync {
            file.sync_all()?;
        }
        drop(file);
        fs::rename(&tmp, path)?;
        if fsync {
            sync_dir(dir)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Creates `path` with `data` only if nothing exists under that name yet,
/// atomically and without ever replacing an existing file (no-replace
/// semantics via a hard link from a fully written temporary file). Returns
/// `Ok(true)` if the file was created, `Ok(false)` if it already existed.
///
/// On file systems without hard links the complete temporary file is
/// renamed to `path` after an exists check: the file still appears only
/// complete, but no-replace then holds only against writers outside that
/// short window.
pub fn write_new(path: &Path, data: &[u8], fsync: bool) -> io::Result<bool> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    if path.exists() {
        return Ok(false);
    }
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".{}-{unique}.part", std::process::id()));
    let tmp = dir.join(tmp_name);
    {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        if let Err(e) = file
            .write_all(data)
            .and_then(|()| if fsync { file.sync_all() } else { Ok(()) })
        {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    let created = match fs::hard_link(&tmp, path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp);
            true
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp);
            false
        }
        Err(e) => {
            // File systems without hard links (e.g. some SMB/CIFS shares):
            // fall back to an exists check plus rename. The complete file
            // still appears atomically under its final name, but the
            // no-replace guarantee only holds against other writers that
            // are not racing within this short window.
            if !LINK_FALLBACK_WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    dir = %dir.display(),
                    error = %e,
                    "hard links not supported, falling back to check-and-rename"
                );
            }
            if path.exists() {
                let _ = fs::remove_file(&tmp);
                false
            } else if let Err(e) = fs::rename(&tmp, path) {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            } else {
                true
            }
        }
    };
    if created && fsync {
        sync_dir(dir)?;
    }
    Ok(created)
}

/// Removes temporary files of [`write_atomic`] / [`write_new`] in `dir`
/// (not recursive) that are older than `max_age`, left behind by a crash or
/// an abandoned write. Returns the number of removed files.
pub fn remove_stale_temporaries(dir: &Path, max_age: std::time::Duration) -> io::Result<usize> {
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !is_temporary(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > max_age);
        if meta.is_file() && old && fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Syncs a directory so that renames and new entries are durable.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    match File::open(dir) {
        Ok(handle) => match handle.sync_all() {
            Ok(()) => Ok(()),
            // Some file systems do not support syncing directories.
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
            Err(e) if e.raw_os_error() == Some(22) => Ok(()),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Creates `dir` and all missing parents. With `fsync`, the parent of every
/// newly created directory is synced, so the new entries survive a crash.
pub fn create_dir_all_synced(dir: &Path, fsync: bool) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cursor = Some(dir);
    while let Some(p) = cursor {
        if p.exists() {
            break;
        }
        missing.push(p.to_path_buf());
        cursor = p.parent();
    }
    fs::create_dir_all(dir)?;
    if fsync {
        for created in missing.iter().rev() {
            if let Some(parent) = created.parent() {
                sync_dir(parent)?;
            }
        }
    }
    Ok(())
}

/// Fails unless `root` exists and is a directory.
///
/// Targets never create their root directory: if a network mount is missing,
/// creating the root would silently write into the empty mount point.
pub fn require_dir(root: &Path) -> io::Result<()> {
    let meta = fs::metadata(root)?;
    if meta.is_dir() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a directory", root.display()),
        ))
    }
}

/// Whether a file name belongs to a temporary file written by [`write_atomic`].
pub fn is_temporary(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".part")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_content_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_atomic(&path, b"one", true).unwrap();
        write_atomic(&path, b"two", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1);
        assert!(is_temporary(".a.txt.123-4.part"));
        assert!(!is_temporary("a.txt"));
    }

    #[test]
    fn concurrent_writers_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        write_atomic(&path, format!("writer {i}").as_bytes(), false).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert!(fs::read_to_string(&path).unwrap().starts_with("writer "));
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no temp files left"
        );
    }

    #[test]
    fn write_new_never_replaces_under_concurrency() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mail.eml");
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    write_new(&path, format!("mail {i}").as_bytes(), false).unwrap()
                })
            })
            .collect();
        let created: usize = handles
            .into_iter()
            .map(|h| usize::from(h.join().unwrap()))
            .sum();
        assert_eq!(created, 1, "exactly one writer wins");
        let winner = fs::read_to_string(&path).unwrap();
        assert!(!write_new(&path, b"other", true).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), winner, "never replaced");
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no temp files left"
        );
    }

    #[test]
    fn removes_only_stale_temporaries() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join(".a.eml.1-1.part");
        let fresh = dir.path().join(".b.eml.1-2.part");
        let normal = dir.path().join("c.eml");
        for p in [&stale, &fresh, &normal] {
            fs::write(p, b"x").unwrap();
        }
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();
        File::options()
            .write(true)
            .open(&normal)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let removed =
            remove_stale_temporaries(dir.path(), std::time::Duration::from_secs(3600)).unwrap();
        assert_eq!(removed, 1);
        assert!(!stale.exists() && fresh.exists() && normal.exists());
    }

    #[test]
    fn creates_nested_directories() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b/c");
        create_dir_all_synced(&nested, true).unwrap();
        assert!(nested.is_dir());
        create_dir_all_synced(&nested, true).unwrap();
    }

    #[test]
    fn require_dir_rejects_missing_root() {
        let dir = tempfile::tempdir().unwrap();
        assert!(require_dir(dir.path()).is_ok());
        assert!(require_dir(&dir.path().join("missing")).is_err());
    }
}
