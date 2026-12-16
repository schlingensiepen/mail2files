//! Target type `trail`: the journal of mail2files.
//!
//! A trail is a plain, flat directory of raw mails, one file per mail,
//! named after the instant of acceptance in UTC with milliseconds and the
//! first 8 hex digits of the SHA-256 of the mail:
//! `[YYYY-MM-DD] [HH-MM-SS.mmmZ] [hhhhhhhh] scan.eml`. The mail is stored
//! exactly as received; the hash lets every copy be checked. There is
//! nothing else in a trail: no index, no metadata files. Every other file
//! in the directory (for example the trail of an older version) is ignored
//! and left as it is. The root directory must exist;
//! it is never created, so an unmounted network share is detected instead
//! of silently written into the mount point.
//!
//! ```toml
//! [[target]]
//! name  = "trail-local"
//! type  = "trail"
//! path  = "/srv/mail2files/trail"
//! fsync = true          # optional, default true
//! ```

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use mail2files_core::{
    Journal, Mail, MailId, Registry, TargetError, TargetFactory, TargetInstance, async_trait,
    fsutil::{is_temporary, remove_stale_temporaries, require_dir, write_atomic, write_new},
    mail::parse_hash,
    parse_params, toml,
};
use serde::Deserialize;

/// Temporary files older than this are left-overs of crashes or abandoned
/// writes.
const STALE_TEMPORARY: std::time::Duration = std::time::Duration::from_secs(3600);

/// The type name used in `[[target]] type = "trail"`.
pub const KIND: &str = "trail";

/// Last part of every trail file name.
const SUFFIX: &str = " scan.eml";

/// Registers the `trail` type.
pub fn register(registry: &mut Registry) {
    registry.register(KIND, Arc::new(TrailFactory));
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    path: PathBuf,
    #[serde(default = "default_true")]
    fsync: bool,
}

fn default_true() -> bool {
    true
}

/// Factory for [`TrailTarget`].
pub struct TrailFactory;

impl TargetFactory for TrailFactory {
    fn is_journal(&self) -> bool {
        true
    }

    fn create(&self, _name: &str, params: toml::Table) -> Result<TargetInstance, String> {
        let params: Params = parse_params(params)?;
        if !params.path.is_absolute() {
            return Err(format!("path {:?} must be absolute", params.path));
        }
        Ok(TargetInstance::Journal(Arc::new(TrailTarget::new(
            params.path,
            params.fsync,
        ))))
    }
}

/// The trail file name of a mail.
pub fn file_name(id: &MailId) -> String {
    let (date, time) = id.utc_texts();
    format!("[{date}] [{time}Z] [{}]{SUFFIX}", id.hash_text())
}

/// Parses a trail file name; `None` for any other file.
pub fn parse_file_name(name: &str) -> Option<MailId> {
    let inner = name
        .strip_suffix(SUFFIX)?
        .strip_prefix('[')?
        .strip_suffix(']')?;
    let [date, time, hash] = inner.split("] [").collect::<Vec<_>>()[..] else {
        return None;
    };
    let id = MailId::from_utc_texts(date, time.strip_suffix('Z')?)?.with_hash(parse_hash(hash)?);
    // Only the canonical spelling counts, so that names map one to one.
    (file_name(&id) == name).then_some(id)
}

/// A trail in a directory.
#[derive(Debug, Clone)]
pub struct TrailTarget {
    root: PathBuf,
    fsync: bool,
}

impl TrailTarget {
    /// Creates a trail rooted at `root`.
    pub fn new(root: PathBuf, fsync: bool) -> Self {
        TrailTarget { root, fsync }
    }

    fn path(&self, id: &MailId) -> PathBuf {
        self.root.join(file_name(id))
    }

    async fn blocking<R, F>(&self, f: F) -> Result<R, TargetError>
    where
        F: FnOnce(TrailTarget) -> Result<R, TargetError> + Send + 'static,
        R: Send + 'static,
    {
        let this = self.clone();
        tokio::task::spawn_blocking(move || f(this))
            .await
            .map_err(|e| TargetError::Other(format!("worker failed: {e}")))?
    }
}

fn list_dir(root: &Path) -> io::Result<BTreeSet<MailId>> {
    let mut ids = BTreeSet::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_temporary(&name) || !entry.file_type()?.is_file() {
            continue;
        }
        if let Some(id) = parse_file_name(&name) {
            ids.insert(id);
        }
    }
    Ok(ids)
}

#[async_trait]
impl Journal for TrailTarget {
    async fn probe(&self) -> Result<(), TargetError> {
        self.blocking(|t| Ok(require_dir(&t.root)?)).await
    }

    async fn append(&self, mail: &Mail) -> Result<(), TargetError> {
        let id = mail.id();
        let raw = mail.raw_shared();
        self.blocking(move |t| {
            require_dir(&t.root)?;
            let path = t.path(&id);
            // No-replace creation: of two concurrent writers of the same id
            // exactly one creates the file; the other compares content.
            if write_new(&path, &raw, t.fsync)? {
                return Ok(());
            }
            let existing = fs::read(&path)?;
            if existing == *raw {
                return Ok(());
            }
            // An empty or cut-off copy of this very mail (strict beginning)
            // is replaced by the complete one; nothing is lost.
            if existing.len() < raw.len() && raw.starts_with(&existing) {
                write_atomic(&path, &raw, t.fsync)?;
                tracing::info!(path = %path.display(), "replaced an incomplete trail file");
                return Ok(());
            }
            Err(TargetError::Conflict(format!(
                "{} holds a different mail",
                path.display()
            )))
        })
        .await
    }

    async fn list(&self) -> Result<BTreeSet<MailId>, TargetError> {
        self.blocking(|t| {
            require_dir(&t.root)?;
            Ok(list_dir(&t.root)?)
        })
        .await
    }

    async fn read_raw(&self, id: MailId) -> Result<Vec<u8>, TargetError> {
        self.blocking(move |t| match fs::read(t.path(&id)) {
            Ok(raw) => Ok(raw),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(TargetError::NotFound(id)),
            Err(e) => Err(e.into()),
        })
        .await
    }

    async fn maintenance(&self) -> Result<(), TargetError> {
        self.blocking(|t| {
            require_dir(&t.root)?;
            let removed = remove_stale_temporaries(&t.root, STALE_TEMPORARY)?;
            if removed > 0 {
                tracing::info!(root = %t.root.display(), removed, "removed stale temporary files");
            }
            Ok(())
        })
        .await
    }

    async fn discard(&self, id: MailId) -> Result<(), TargetError> {
        self.blocking(move |t| match fs::remove_file(t.path(&id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use mail2files_core::Envelope;

    use super::*;

    fn mail_with(id: &str, body: &str) -> Mail {
        let raw = mail_builder::MessageBuilder::new()
            .from("a@example.org")
            .to("b@example.org")
            .subject("t")
            .text_body(body)
            .attachment("application/pdf", "scan.pdf", &b"%PDF"[..])
            .write_to_vec()
            .unwrap();
        Mail::new(
            id.parse().unwrap(),
            jiff::Timestamp::now(),
            Envelope::default(),
            raw,
        )
    }

    fn mail(id: &str) -> Mail {
        mail_with(id, "x")
    }

    fn trail(dir: &Path) -> TrailTarget {
        TrailTarget::new(dir.to_path_buf(), false)
    }

    #[test]
    fn names_round_trip() {
        let id: MailId = "2026-12-14_08-15-05.095Z_0badcafe".parse().unwrap();
        assert_eq!(
            file_name(&id),
            "[2026-12-14] [08-15-05.095Z] [0badcafe] scan.eml"
        );
        assert_eq!(parse_file_name(&file_name(&id)), Some(id));
        for other in [
            "[2026-12-14] [08-15-05] scan.eml",
            "[2026-12-14] [08-15-05] [0095] scan.eml",
            "[2026-12-14] [08-15-05.095Z] scan.eml",
            "1760615412.M694844P356Q9.cronicle",
            "[2026-12-14] [08-15-05] [95] scan.eml",
            "[2026-12-14] [08-15-05.095Z] [0BADCAFE] scan.eml",
            "[2026-12-14] [08-15-05.095Z] [0badcaf] scan.eml",
            "[2026-12-14] [08-15-05] [0badcafe] scan.eml",
            "[2026-12-14] [08-15-05] other.eml",
            "[2026-12-14] [08-15-05]  scan.eml",
            "2026/2026-12-14_08-15-05.000Z.eml",
        ] {
            assert_eq!(parse_file_name(other), None, "{other}");
        }
    }

    #[tokio::test]
    async fn append_list_read_discard() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        let m = mail("2030-01-02_10-20-30.042Z");
        t.append(&m).await.unwrap();
        t.append(&m).await.unwrap();
        let name = format!(
            "[2030-01-02] [10-20-30.042Z] [{}] scan.eml",
            m.id().hash_text()
        );
        assert!(dir.path().join(name).exists());
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "nothing but the mail"
        );
        assert_eq!(
            t.list().await.unwrap().into_iter().collect::<Vec<_>>(),
            vec![m.id()]
        );
        assert_eq!(t.read_raw(m.id()).await.unwrap(), m.raw());
        t.discard(m.id()).await.unwrap();
        t.discard(m.id()).await.unwrap();
        assert!(t.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn incomplete_copy_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        let m = mail("2030-01-02_10-20-30.042Z");
        let path = dir.path().join(file_name(&m.id()));
        fs::write(&path, b"").unwrap();
        t.append(&m).await.unwrap();
        assert_eq!(fs::read(&path).unwrap(), m.raw());
        fs::write(&path, &m.raw()[..10]).unwrap();
        t.append(&m).await.unwrap();
        assert_eq!(fs::read(&path).unwrap(), m.raw());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn different_content_is_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        // Only possible with a forged id: the hash differs with the content.
        t.append(&mail_with("2030-01-02_10-20-30.001Z_0badcafe", "a"))
            .await
            .unwrap();
        assert!(matches!(
            t.append(&mail_with("2030-01-02_10-20-30.001Z_0badcafe", "b"))
                .await,
            Err(TargetError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn other_files_are_ignored_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        // The trail of an older version, a maildir file and a folder.
        let old = dir.path().join("[2026-04-04] [21-15-18] scan.eml");
        fs::write(&old, b"Subject: old\r\n\r\nx\r\n").unwrap();
        fs::write(dir.path().join("1760615412.M694844P356Q9.cronicle"), b"x").unwrap();
        fs::create_dir(dir.path().join("2026")).unwrap();
        let t = trail(dir.path());
        assert!(t.list().await.unwrap().is_empty());
        let m = mail("2030-01-02_10-20-30.003Z");
        t.append(&m).await.unwrap();
        assert_eq!(
            t.list().await.unwrap().into_iter().collect::<Vec<_>>(),
            vec![m.id()]
        );
        assert_eq!(fs::read(&old).unwrap(), b"Subject: old\r\n\r\nx\r\n");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
    }

    #[tokio::test]
    async fn missing_root_is_an_error_and_never_created() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("not-mounted");
        let t = trail(&root);
        assert!(t.probe().await.is_err());
        assert!(t.append(&mail("2030-01-02_10-20-30.003Z")).await.is_err());
        assert!(!root.exists());
    }

    #[test]
    fn rejects_bad_params() {
        let relative: toml::Table = toml::from_str("path = \"x\"").unwrap();
        assert!(TrailFactory.create("t", relative).is_err());
        let unknown: toml::Table = toml::from_str("path = \"/x\"\nlayout = \"y\"").unwrap();
        assert!(TrailFactory.create("t", unknown).is_err());
    }
}
