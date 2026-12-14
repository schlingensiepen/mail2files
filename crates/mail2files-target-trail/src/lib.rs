//! Target type `trail`: the journal of mail2files.
//!
//! Every accepted mail is stored as `<root>/<YYYY>/<id>.eml` together with
//! its record `<root>/<YYYY>/<id>.json` (metadata and receipts). The root
//! directory must exist; it is never created, so an unmounted network share
//! is detected instead of silently written into the mount point.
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
    Journal, Mail, MailId, MailRecord, Registry, TargetError, TargetFactory, TargetInstance,
    async_trait,
    fsutil::{
        create_dir_all_synced, is_temporary, remove_stale_temporaries, require_dir, write_atomic,
        write_new,
    },
    parse_params,
    record::sha256_hex,
    toml,
};
use serde::Deserialize;

/// Temporary files older than this are left-overs of crashes or abandoned
/// writes.
const STALE_TEMPORARY: std::time::Duration = std::time::Duration::from_secs(3600);

/// The type name used in `[[target]] type = "trail"`.
pub const KIND: &str = "trail";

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

    fn dir(&self, id: &MailId) -> PathBuf {
        self.root.join(id.year())
    }

    fn eml(&self, id: &MailId) -> PathBuf {
        self.dir(id).join(format!("{id}.eml"))
    }

    fn json(&self, id: &MailId) -> PathBuf {
        self.dir(id).join(format!("{id}.json"))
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

    fn read_record_sync(&self, id: MailId) -> Result<MailRecord, TargetError> {
        let path = self.json(&id);
        match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<MailRecord>(&bytes) {
                Ok(record) if record.id == id => Ok(record),
                _ => {
                    // Keep the damaged file for inspection; receipts in it
                    // may only be recoverable by hand (or from another
                    // trail, which the reconcile worker merges).
                    let backup = path.with_extension(format!(
                        "json.corrupt-{}",
                        jiff::Timestamp::now().as_second()
                    ));
                    tracing::error!(
                        mail = %id,
                        backup = %backup.display(),
                        "record is unreadable; kept as backup, rebuilt from the mail without receipts"
                    );
                    fs::rename(&path, &backup)?;
                    self.reconstruct(id)
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.reconstruct(id),
            Err(e) => Err(e.into()),
        }
    }

    fn reconstruct(&self, id: MailId) -> Result<MailRecord, TargetError> {
        match fs::read(self.eml(&id)) {
            Ok(raw) => Ok(MailRecord::reconstruct(id, &raw)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(TargetError::NotFound(id)),
            Err(e) => Err(e.into()),
        }
    }

    fn write_record_sync(&self, record: &MailRecord) -> Result<(), TargetError> {
        let json =
            serde_json::to_vec_pretty(record).map_err(|e| TargetError::Other(e.to_string()))?;
        write_atomic(&self.json(&record.id), &json, self.fsync)?;
        Ok(())
    }
}

fn is_year_dir(name: &str) -> bool {
    name.len() == 4 && name.bytes().all(|b| b.is_ascii_digit())
}

fn list_dir(root: &Path) -> io::Result<BTreeSet<MailId>> {
    let mut ids = BTreeSet::new();
    for year in fs::read_dir(root)? {
        let year = year?;
        if !year.file_type()?.is_dir() || !is_year_dir(&year.file_name().to_string_lossy()) {
            continue;
        }
        for entry in fs::read_dir(year.path())? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if is_temporary(&name) {
                continue;
            }
            if let Some(stem) = name.strip_suffix(".eml")
                && let Ok(id) = stem.parse::<MailId>()
            {
                ids.insert(id);
            }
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
        let record = mail.record().clone();
        self.blocking(move |t| {
            require_dir(&t.root)?;
            create_dir_all_synced(&t.dir(&id), t.fsync)?;
            let eml = t.eml(&id);
            // No-replace creation: of two concurrent writers of the same id
            // exactly one creates the file; the other compares content.
            if !write_new(&eml, &raw, t.fsync)? {
                let existing = fs::read(&eml)?;
                if sha256_hex(&existing) != record.sha256 {
                    return Err(TargetError::Conflict(format!(
                        "{} holds a different mail",
                        eml.display()
                    )));
                }
            }
            let record = if t.json(&id).exists() {
                let mut stored = t.read_record_sync(id)?;
                let before = stored.clone();
                stored.merge_receipts(&record.receipts);
                if stored == before {
                    return Ok(());
                }
                stored
            } else {
                record
            };
            t.write_record_sync(&record)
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
        self.blocking(move |t| match fs::read(t.eml(&id)) {
            Ok(raw) => Ok(raw),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(TargetError::NotFound(id)),
            Err(e) => Err(e.into()),
        })
        .await
    }

    async fn read_record(&self, id: MailId) -> Result<MailRecord, TargetError> {
        self.blocking(move |t| t.read_record_sync(id)).await
    }

    async fn write_record(&self, record: &MailRecord) -> Result<(), TargetError> {
        let record = record.clone();
        self.blocking(move |t| {
            if !t.eml(&record.id).exists() {
                return Err(TargetError::NotFound(record.id));
            }
            t.write_record_sync(&record)
        })
        .await
    }

    async fn maintenance(&self) -> Result<(), TargetError> {
        self.blocking(|t| {
            require_dir(&t.root)?;
            let mut removed = remove_stale_temporaries(&t.root, STALE_TEMPORARY)?;
            for entry in fs::read_dir(&t.root)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() && is_year_dir(&entry.file_name().to_string_lossy())
                {
                    removed += remove_stale_temporaries(&entry.path(), STALE_TEMPORARY)?;
                }
            }
            if removed > 0 {
                tracing::info!(root = %t.root.display(), removed, "removed stale temporary files");
            }
            Ok(())
        })
        .await
    }

    async fn discard(&self, id: MailId) -> Result<(), TargetError> {
        self.blocking(move |t| {
            for path in [t.json(&id), t.eml(&id)] {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use mail2files_core::{Envelope, Receipt, ReceiptSource};

    use super::*;

    fn mail(id: &str) -> Mail {
        let raw = mail_builder::MessageBuilder::new()
            .from("a@example.org")
            .to("b@example.org")
            .subject("t")
            .text_body("x")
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

    fn trail(dir: &Path) -> TrailTarget {
        TrailTarget::new(dir.to_path_buf(), false)
    }

    #[tokio::test]
    async fn append_list_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        t.probe().await.unwrap();
        let m = mail("2030-01-02_10-20-30_0042");
        t.append(&m).await.unwrap();
        assert!(
            dir.path()
                .join("2030/2030-01-02_10-20-30_0042.eml")
                .exists()
        );
        assert!(
            dir.path()
                .join("2030/2030-01-02_10-20-30_0042.json")
                .exists()
        );
        let ids = t.list().await.unwrap();
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), vec![m.id()]);
        assert_eq!(t.read_raw(m.id()).await.unwrap(), m.raw());
        assert_eq!(&t.read_record(m.id()).await.unwrap(), m.record());
    }

    #[tokio::test]
    async fn append_is_idempotent_and_merges_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        let mut m = mail("2030-01-02_10-20-30_0001");
        t.append(&m).await.unwrap();
        let mut receipts = BTreeMap::new();
        receipts.insert("scans".to_string(), Receipt::now(ReceiptSource::Refill));
        m.add_receipts(&receipts);
        t.append(&m).await.unwrap();
        let record = t.read_record(m.id()).await.unwrap();
        assert!(record.delivered_to("scans"));
        assert_eq!(t.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn different_mail_with_same_id_is_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        let first = mail("2030-01-02_10-20-30_0005");
        t.append(&first).await.unwrap();
        let other_raw = b"Subject: other\r\n\r\nbody\r\n".to_vec();
        let other = Mail::new(
            first.id(),
            jiff::Timestamp::now(),
            Envelope::default(),
            other_raw,
        );
        assert!(matches!(
            t.append(&other).await,
            Err(TargetError::Conflict(_))
        ));
        assert_eq!(
            t.read_raw(first.id()).await.unwrap(),
            first.raw(),
            "not overwritten"
        );
    }

    #[tokio::test]
    async fn concurrent_appends_of_different_mails_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        let id: MailId = "2030-01-02_10-20-30_0007".parse().unwrap();
        let mails: Vec<Mail> = (0..8)
            .map(|i| {
                let raw = format!("Subject: m{i}\r\n\r\nbody {i}\r\n").into_bytes();
                Mail::new(id, jiff::Timestamp::now(), Envelope::default(), raw)
            })
            .collect();
        let mut set = tokio::task::JoinSet::new();
        for m in mails.clone() {
            let t = t.clone();
            set.spawn(async move { t.append(&m).await });
        }
        let mut ok = 0;
        while let Some(r) = set.join_next().await {
            match r.unwrap() {
                Ok(()) => ok += 1,
                Err(TargetError::Conflict(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(ok, 1, "exactly one mail owns the id");
        let stored = t.read_raw(id).await.unwrap();
        let owner = mails
            .iter()
            .find(|m| m.raw() == stored)
            .expect("an intact mail");
        assert_eq!(
            t.read_record(id).await.unwrap().sha256,
            owner.record().sha256
        );
    }

    #[tokio::test]
    async fn maintenance_removes_stale_temporaries() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        t.append(&mail("2030-01-02_10-20-30_0008")).await.unwrap();
        let stale = dir.path().join("2030/.x.eml.1-1.part");
        fs::write(&stale, b"half").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();
        t.maintenance().await.unwrap();
        assert!(!stale.exists());
        assert_eq!(t.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn corrupt_record_is_kept_as_backup() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        let m = mail("2030-01-02_10-20-30_0006");
        t.append(&m).await.unwrap();
        let json = dir.path().join("2030/2030-01-02_10-20-30_0006.json");
        fs::write(&json, b"{ broken").unwrap();
        let record = t.read_record(m.id()).await.unwrap();
        assert_eq!(record.sha256, m.record().sha256);
        let backups = fs::read_dir(dir.path().join("2030"))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".json.corrupt-")
            })
            .count();
        assert_eq!(backups, 1);
    }

    #[tokio::test]
    async fn missing_record_is_reconstructed() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        let m = mail("2030-01-02_10-20-30_0002");
        t.append(&m).await.unwrap();
        fs::remove_file(dir.path().join("2030/2030-01-02_10-20-30_0002.json")).unwrap();
        let record = t.read_record(m.id()).await.unwrap();
        assert_eq!(record.sha256, m.record().sha256);
        assert!(record.receipts.is_empty());
    }

    #[tokio::test]
    async fn discard_and_missing_root() {
        let dir = tempfile::tempdir().unwrap();
        let t = trail(dir.path());
        let m = mail("2030-01-02_10-20-30_0003");
        t.append(&m).await.unwrap();
        t.discard(m.id()).await.unwrap();
        assert!(t.list().await.unwrap().is_empty());
        assert!(matches!(
            t.read_raw(m.id()).await,
            Err(TargetError::NotFound(_))
        ));
        let gone = trail(&dir.path().join("not-mounted"));
        assert!(gone.probe().await.is_err());
        assert!(gone.append(&m).await.is_err());
        assert!(
            !dir.path().join("not-mounted").exists(),
            "root is never created"
        );
    }

    #[test]
    fn factory_validates_params() {
        let ok: toml::Table = toml::from_str("path = \"/srv/trail\"").unwrap();
        assert!(TrailFactory.create("t", ok).is_ok());
        let relative: toml::Table = toml::from_str("path = \"trail\"").unwrap();
        assert!(TrailFactory.create("t", relative).is_err());
        let typo: toml::Table = toml::from_str("path = \"/srv/t\"\nfsynk = true").unwrap();
        let err = TrailFactory.create("t", typo).err().unwrap();
        assert!(err.contains("fsynk"), "{err}");
    }
}
