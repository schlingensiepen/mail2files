//! Sequence counter that survives restarts.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use crate::{fsutil::write_atomic, mail::SEQ_MODULO};

/// Hands out sequence numbers `0000`–`9999` (wrapping) and persists the next
/// value in a small file, so ids stay unique across restarts.
#[derive(Debug)]
pub struct SeqCounter {
    path: PathBuf,
    next: Mutex<u16>,
}

impl SeqCounter {
    /// Opens the counter file. If it does not exist, `seed` provides the
    /// starting value (for example derived from the trails).
    pub fn open(path: &Path, seed: impl FnOnce() -> u16) -> io::Result<Self> {
        let mut created = false;
        let next = match fs::read_to_string(path) {
            Ok(text) => text
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|n| *n < SEQ_MODULO)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid counter file {}", path.display()),
                    )
                })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                created = true;
                seed() % SEQ_MODULO
            }
            Err(e) => return Err(e),
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let counter = SeqCounter {
            path: path.to_path_buf(),
            next: Mutex::new(next),
        };
        // An existing file is left alone: another process may be using it.
        if created {
            counter.persist(next)?;
        }
        Ok(counter)
    }

    /// Returns the next sequence number and persists its successor.
    pub fn next(&self) -> io::Result<u16> {
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let current = *guard;
        let following = (current + 1) % SEQ_MODULO;
        self.persist(following)?;
        *guard = following;
        Ok(current)
    }

    /// The value the next call to [`SeqCounter::next`] returns.
    #[cfg(test)]
    pub fn peek(&self) -> u16 {
        *self.next.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn persist(&self, value: u16) -> io::Result<()> {
        write_atomic(&self.path, format!("{value}\n").as_bytes(), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_reopen_and_wraps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/counter");
        let c = SeqCounter::open(&path, || 9998).unwrap();
        assert_eq!(c.next().unwrap(), 9998);
        assert_eq!(c.next().unwrap(), 9999);
        assert_eq!(c.next().unwrap(), 0);
        drop(c);
        let c = SeqCounter::open(&path, || 5000).unwrap();
        assert_eq!(c.next().unwrap(), 1, "seed is ignored once the file exists");
    }

    #[test]
    fn rejects_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("counter");
        fs::write(&path, "garbage").unwrap();
        assert!(SeqCounter::open(&path, || 0).is_err());
    }
}
