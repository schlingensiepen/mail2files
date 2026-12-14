//! Target type `path`: stores the attachments of each mail in a directory.
//!
//! ```toml
//! [[target]]
//! name     = "scans"
//! type     = "path"
//! path     = "/srv/scans"
//! layout   = "{year}/[{date}] [{time}] [{seq}] {filename}"  # default
//! filter   = ["pdf", "image/*"]   # optional: extensions or MIME types
//! max_size = "10 GiB"             # optional: shrink above this size
//! max_age  = "90d"                # optional: shrink older mails
//! fsync    = true                 # optional, default true
//! allow_ambiguous_layout = false  # optional, see below
//! ```
//!
//! The layout must produce unique names (see [`Layout`]); otherwise the
//! configuration check fails. `allow_ambiguous_layout = true` forces such a
//! layout. A name clash with a file of different content is then resolved
//! by appending the current Unix time in milliseconds as hex to the file
//! stem (`scan-19b2f1c3a80.pdf`). Files of an ambiguous layout cannot be
//! mapped back to their mails, so the target cannot verify presence
//! (refill mode `missing` stores again) and cannot shrink.
//!
//! Files written by earlier mail2files versions
//! (`[YYYY-MM-DD] [HH-MM-SS] [NNNN] name`) are recognised as well, so they
//! count as present and can be shrunk.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use bytesize::ByteSize;
use mail2files_core::{
    Layout, Mail, MailId, MailRecord, Registry, ShrinkPolicy, Target, TargetError, TargetFactory,
    TargetInstance, async_trait,
    durations::parse_duration,
    fsutil::{
        create_dir_all_synced, is_temporary, remove_stale_temporaries, require_dir, write_new,
    },
    layout::{DEFAULT_LAYOUT, LEGACY_FILE_PATTERN},
    parse_params, toml,
};
use serde::Deserialize;

/// The type name used in `[[target]] type = "path"`.
pub const KIND: &str = "path";

/// Temporary files older than this are left-overs of crashes or abandoned
/// writes.
const STALE_TEMPORARY: std::time::Duration = std::time::Duration::from_secs(3600);

/// Directory depth searched when listing a target.
const MAX_DEPTH: usize = 8;

/// Registers the `path` type.
pub fn register(registry: &mut Registry) {
    registry.register(KIND, Arc::new(PathFactory));
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    path: PathBuf,
    #[serde(default)]
    layout: Option<String>,
    #[serde(default)]
    filter: Vec<String>,
    #[serde(default)]
    max_size: Option<ByteSize>,
    #[serde(default)]
    max_age: Option<String>,
    #[serde(default = "default_true")]
    fsync: bool,
    #[serde(default)]
    allow_ambiguous_layout: bool,
}

fn default_true() -> bool {
    true
}

/// Factory for [`PathTarget`].
pub struct PathFactory;

impl TargetFactory for PathFactory {
    fn is_journal(&self) -> bool {
        false
    }

    fn create(&self, _name: &str, params: toml::Table) -> Result<TargetInstance, String> {
        let p: Params = parse_params(params)?;
        if !p.path.is_absolute() {
            return Err(format!("path {:?} must be absolute", p.path));
        }
        let source = p.layout.as_deref().unwrap_or(DEFAULT_LAYOUT);
        let layout = if p.allow_ambiguous_layout {
            Layout::parse_allow_ambiguous(source)?
        } else {
            Layout::parse(source)
                .map_err(|e| format!("{e}; set allow_ambiguous_layout = true to force it"))?
        };
        let filter = p
            .filter
            .iter()
            .map(|f| Filter::parse(f))
            .collect::<Result<Vec<_>, _>>()?;
        let max_age = p
            .max_age
            .as_deref()
            .map(parse_duration)
            .transpose()
            .map_err(|e| format!("max_age: {e}"))?;
        if !layout.is_unique() && (p.max_size.is_some() || max_age.is_some()) {
            return Err(format!(
                "layout {source:?} does not produce unique names; max_size and max_age need a \
                 layout that does"
            ));
        }
        if !layout.is_unique() {
            tracing::warn!(layout = source, "layout does not produce unique names");
        }
        let shrink = (p.max_size.is_some() || max_age.is_some()).then_some(ShrinkPolicy {
            max_size: p.max_size.map(|s| s.as_u64()),
            max_age,
        });
        Ok(TargetInstance::Target(Arc::new(PathTarget {
            root: p.path,
            layout,
            filter,
            shrink,
            fsync: p.fsync,
        })))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Filter {
    Extension(String),
    Mime(String, Option<String>),
}

impl Filter {
    fn parse(text: &str) -> Result<Self, String> {
        let t = text.trim().to_ascii_lowercase();
        if t.is_empty() {
            return Err("empty filter entry".into());
        }
        match t.split_once('/') {
            Some((ty, sub)) if !ty.is_empty() && !sub.is_empty() => Ok(Filter::Mime(
                ty.to_string(),
                (sub != "*").then(|| sub.to_string()),
            )),
            Some(_) => Err(format!("invalid MIME type filter {text:?}")),
            None => Ok(Filter::Extension(t.trim_start_matches('.').to_string())),
        }
    }

    fn matches(&self, filename: &str, content_type: &str) -> bool {
        match self {
            Filter::Extension(ext) => filename
                .rsplit_once('.')
                .is_some_and(|(_, e)| e.eq_ignore_ascii_case(ext)),
            Filter::Mime(ty, sub) => match content_type.split_once('/') {
                Some((t, s)) => t == ty && sub.as_deref().is_none_or(|sub| sub == s),
                None => false,
            },
        }
    }
}

/// A directory target.
#[derive(Debug, Clone)]
pub struct PathTarget {
    root: PathBuf,
    layout: Layout,
    filter: Vec<Filter>,
    shrink: Option<ShrinkPolicy>,
    fsync: bool,
}

impl PathTarget {
    /// Creates a target without filter and shrinking.
    pub fn new(root: PathBuf, layout: Layout, fsync: bool) -> Self {
        PathTarget {
            root,
            layout,
            filter: Vec::new(),
            shrink: None,
            fsync,
        }
    }

    fn wanted(&self, filename: &str, content_type: &str) -> bool {
        self.filter.is_empty()
            || self
                .filter
                .iter()
                .any(|f| f.matches(filename, content_type))
    }

    fn identify(&self, path: &Path) -> Option<MailId> {
        let name = path.file_name()?.to_string_lossy();
        if is_temporary(&name) {
            return None;
        }
        let relative = path.strip_prefix(&self.root).ok()?;
        self.layout.match_path(relative).or_else(|| {
            Layout::parse(LEGACY_FILE_PATTERN)
                .ok()
                .and_then(|l| l.match_file_name(&name))
        })
    }

    /// Stores one file of a mail with an ambiguous layout: an existing file
    /// with the same content counts as stored, a clash gets a hex Unix
    /// millisecond suffix.
    fn write_ambiguous(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        if write_new(path, data, self.fsync)? || fs::read(path)? == data {
            return Ok(());
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (stem, ext) = match name.rfind('.') {
            Some(pos) if pos > 0 => (&name[..pos], &name[pos..]),
            _ => (name.as_str(), ""),
        };
        // A copy stored by an earlier attempt counts as stored (stores are
        // retried, so they must stay idempotent).
        if let Some(dir) = path.parent() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let other = entry.file_name();
                let other = other.to_string_lossy();
                let is_copy = other
                    .strip_prefix(stem)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .and_then(|rest| rest.strip_suffix(ext))
                    .is_some_and(|hex| {
                        !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
                    });
                if is_copy
                    && entry.file_type()?.is_file()
                    && entry.metadata()?.len() == data.len() as u64
                    && fs::read(entry.path())? == data
                {
                    return Ok(());
                }
            }
        }
        let mut millis = jiff::Timestamp::now().as_millisecond().max(0) as u64;
        loop {
            let candidate = path.with_file_name(format!("{stem}-{millis:x}{ext}"));
            if write_new(&candidate, data, self.fsync)? || fs::read(&candidate)? == data {
                return Ok(());
            }
            millis += 1;
        }
    }

    /// Walks the tree and reports every recognised file.
    fn walk(&self, mut visit: impl FnMut(MailId, &Path, u64)) -> io::Result<()> {
        let mut stack = vec![(self.root.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    if depth + 1 < MAX_DEPTH {
                        stack.push((entry.path(), depth + 1));
                    }
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let path = entry.path();
                if let Some(id) = self.identify(&path) {
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    visit(id, &path, size);
                }
            }
        }
        Ok(())
    }

    async fn blocking<R, F>(&self, f: F) -> Result<R, TargetError>
    where
        F: FnOnce(PathTarget) -> Result<R, TargetError> + Send + 'static,
        R: Send + 'static,
    {
        let this = self.clone();
        tokio::task::spawn_blocking(move || f(this))
            .await
            .map_err(|e| TargetError::Other(format!("worker failed: {e}")))?
    }
}

#[async_trait]
impl Target for PathTarget {
    async fn probe(&self) -> Result<(), TargetError> {
        self.blocking(|t| Ok(require_dir(&t.root)?)).await
    }

    async fn store(&self, mail: &Mail) -> Result<(), TargetError> {
        let id = mail.id();
        let attachments = mail.attachments_shared();
        self.blocking(move |t| {
            require_dir(&t.root)?;
            let mut modified = Vec::new();
            for attachment in attachments.iter() {
                if !t.wanted(&attachment.filename, &attachment.content_type) {
                    continue;
                }
                let path = t.root.join(t.layout.render(&id, &attachment.filename));
                if let Some(parent) = path.parent() {
                    create_dir_all_synced(parent, t.fsync)?;
                }
                if !t.layout.is_unique() {
                    t.write_ambiguous(&path, &attachment.data)?;
                    continue;
                }
                // Never replace an existing file: a different content means
                // the file was edited (or belongs to someone else).
                if !write_new(&path, &attachment.data, t.fsync)?
                    && fs::read(&path)? != attachment.data
                {
                    modified.push(path.display().to_string());
                }
            }
            if modified.is_empty() {
                Ok(())
            } else {
                // All other files of the mail are in place at this point.
                Err(TargetError::Conflict(format!(
                    "exists with different content: {}",
                    modified.join(", ")
                )))
            }
        })
        .await
    }

    async fn contains(&self, record: &MailRecord) -> Result<Option<bool>, TargetError> {
        if !self.layout.is_unique() {
            return Ok(None);
        }
        let record = record.clone();
        self.blocking(move |t| {
            require_dir(&t.root)?;
            for info in &record.attachments {
                if !t.wanted(&info.filename, &info.content_type) {
                    continue;
                }
                let path = t.root.join(t.layout.render(&record.id, &info.filename));
                match fs::metadata(&path) {
                    Ok(meta) if meta.len() == info.size => {}
                    Ok(_) => return Ok(Some(false)),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(false)),
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(Some(true))
        })
        .await
    }

    async fn maintenance(&self) -> Result<(), TargetError> {
        self.blocking(|t| {
            require_dir(&t.root)?;
            let mut stack = vec![(t.root.clone(), 0usize)];
            let mut removed = 0;
            while let Some((dir, depth)) = stack.pop() {
                removed += remove_stale_temporaries(&dir, STALE_TEMPORARY)?;
                if depth + 1 >= MAX_DEPTH {
                    continue;
                }
                for entry in fs::read_dir(&dir)? {
                    let entry = entry?;
                    if entry.file_type()?.is_dir() {
                        stack.push((entry.path(), depth + 1));
                    }
                }
            }
            if removed > 0 {
                tracing::info!(root = %t.root.display(), removed, "removed stale temporary files");
            }
            Ok(())
        })
        .await
    }

    fn shrink_policy(&self) -> Option<ShrinkPolicy> {
        self.shrink
    }

    async fn usage(&self) -> Result<BTreeMap<MailId, u64>, TargetError> {
        self.blocking(|t| {
            require_dir(&t.root)?;
            let mut usage: BTreeMap<MailId, u64> = BTreeMap::new();
            t.walk(|id, _, size| *usage.entry(id).or_default() += size)?;
            Ok(usage)
        })
        .await
    }

    async fn remove(&self, id: MailId) -> Result<(), TargetError> {
        self.blocking(move |t| {
            require_dir(&t.root)?;
            let mut files = Vec::new();
            t.walk(|found, path, _| {
                if found == id {
                    files.push(path.to_path_buf());
                }
            })?;
            for file in files {
                match fs::remove_file(&file) {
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
    use mail2files_core::Envelope;

    use super::*;

    fn mail(id: &str) -> Mail {
        let raw = mail_builder::MessageBuilder::new()
            .from("a@example.org")
            .to("b@example.org")
            .subject("t")
            .text_body("x")
            .attachment("application/pdf", "scan.pdf", &b"%PDF-1.4 content"[..])
            .attachment("image/png", "photo.png", &b"\x89PNG"[..])
            .write_to_vec()
            .unwrap();
        Mail::new(
            id.parse().unwrap(),
            jiff::Timestamp::now(),
            Envelope::default(),
            raw,
        )
    }

    fn create(root: &Path, extra: &str) -> Arc<dyn Target> {
        let text = format!("path = {:?}\n{extra}", root);
        let params: toml::Table = toml::from_str(&text).unwrap();
        match PathFactory.create("t", params).unwrap() {
            TargetInstance::Target(t) => t,
            TargetInstance::Journal(_) => unreachable!(),
        }
    }

    #[tokio::test]
    async fn stores_with_default_layout_and_lists() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(dir.path(), "");
        let m = mail("2030-01-02_10-20-30_0042");
        t.store(&m).await.unwrap();
        t.store(&m).await.unwrap();
        let pdf = dir
            .path()
            .join("2030/[2030-01-02] [10-20-30] [0042] scan.pdf");
        assert_eq!(fs::read(&pdf).unwrap(), b"%PDF-1.4 content");
        assert!(
            dir.path()
                .join("2030/[2030-01-02] [10-20-30] [0042] photo.png")
                .exists()
        );
        assert_eq!(t.contains(m.record()).await.unwrap(), Some(true));
        let usage = t.usage().await.unwrap();
        assert_eq!(usage[&m.id()], 16 + 4);
    }

    #[tokio::test]
    async fn custom_layout_and_filter() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(
            dir.path(),
            "layout = \"archive-{year}/{id} {filename}\"\nfilter = [\"PDF\"]",
        );
        let m = mail("2030-01-02_10-20-30_0001");
        t.store(&m).await.unwrap();
        let files: Vec<_> = fs::read_dir(dir.path().join("archive-2030"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(files, vec!["2030-01-02_10-20-30_0001 scan.pdf".to_string()]);
        let mime = create(dir.path(), "filter = [\"image/*\"]");
        let other = mail("2030-01-02_10-20-31_0002");
        mime.store(&other).await.unwrap();
        assert!(
            dir.path()
                .join("2030/[2030-01-02] [10-20-31] [0002] photo.png")
                .exists()
        );
        assert!(
            !dir.path()
                .join("2030/[2030-01-02] [10-20-31] [0002] scan.pdf")
                .exists()
        );
    }

    #[tokio::test]
    async fn recognises_legacy_files_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("archive-2030")).unwrap();
        fs::write(
            dir.path()
                .join("archive-2030/[2030-03-04] [11-22-33] [0001] scan_0001.pdf"),
            b"old",
        )
        .unwrap();
        fs::write(dir.path().join("archive-2030/unrelated.zip"), b"zip").unwrap();
        let t = create(
            dir.path(),
            "layout = \"{year}/{id}-{filename}\"\nmax_size = \"1 KiB\"",
        );
        let legacy: MailId = "2030-03-04_11-22-33_0001".parse().unwrap();
        let usage = t.usage().await.unwrap();
        assert_eq!(usage.keys().copied().collect::<Vec<_>>(), vec![legacy]);
        assert_eq!(
            t.shrink_policy(),
            Some(ShrinkPolicy {
                max_size: Some(1024),
                max_age: None
            })
        );
        t.remove(legacy).await.unwrap();
        assert!(t.usage().await.unwrap().is_empty());
        assert!(dir.path().join("archive-2030/unrelated.zip").exists());
    }

    #[tokio::test]
    async fn partial_mail_is_incomplete_and_completed_by_store() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(dir.path(), "");
        let m = mail("2030-01-02_10-20-30_0010");
        t.store(&m).await.unwrap();
        let png = dir
            .path()
            .join("2030/[2030-01-02] [10-20-30] [0010] photo.png");
        fs::remove_file(&png).unwrap();
        assert_eq!(t.contains(m.record()).await.unwrap(), Some(false));
        t.store(&m).await.unwrap();
        assert!(png.exists());
        assert_eq!(t.contains(m.record()).await.unwrap(), Some(true));
    }

    #[tokio::test]
    async fn existing_file_with_other_content_is_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(dir.path(), "");
        let m = mail("2030-01-02_10-20-30_0011");
        fs::create_dir_all(dir.path().join("2030")).unwrap();
        let pdf = dir
            .path()
            .join("2030/[2030-01-02] [10-20-30] [0011] scan.pdf");
        fs::write(&pdf, b"someone else's file").unwrap();
        assert!(matches!(t.store(&m).await, Err(TargetError::Conflict(_))));
        assert_eq!(fs::read(&pdf).unwrap(), b"someone else's file");
        assert!(
            dir.path()
                .join("2030/[2030-01-02] [10-20-30] [0011] photo.png")
                .exists(),
            "the other files of the mail are still stored"
        );
    }

    #[tokio::test]
    async fn missing_root_is_an_error_and_never_created() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("not-mounted");
        let t = create(&root, "");
        assert!(t.probe().await.is_err());
        assert!(t.store(&mail("2030-01-02_10-20-30_0003")).await.is_err());
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn date_in_directories_is_recognised() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(
            dir.path(),
            "layout = \"Scans-{year}/{month}/{day}/[{time}] [{seq}] {filename}\"\nmax_size = \"1 GiB\"",
        );
        let m = mail("2030-01-02_10-20-30_0042");
        t.store(&m).await.unwrap();
        assert!(
            dir.path()
                .join("Scans-2030/01/02/[10-20-30] [0042] scan.pdf")
                .exists()
        );
        assert_eq!(t.contains(m.record()).await.unwrap(), Some(true));
        assert_eq!(t.usage().await.unwrap()[&m.id()], 16 + 4);
        t.remove(m.id()).await.unwrap();
        assert!(t.usage().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn forced_ambiguous_layout_appends_hex_millis_on_clash() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(
            dir.path(),
            "layout = \"Scans-{year}/{filename}\"\nallow_ambiguous_layout = true",
        );
        let first = mail("2030-01-02_10-20-30_0001");
        t.store(&first).await.unwrap();
        t.store(&first).await.unwrap();
        let folder = dir.path().join("Scans-2030");
        let count = || fs::read_dir(&folder).unwrap().count();
        assert_eq!(count(), 2, "storing the same mail again adds nothing");
        assert_eq!(t.contains(first.record()).await.unwrap(), None);
        fs::write(folder.join("scan.pdf"), b"edited by someone").unwrap();
        t.store(&first).await.unwrap();
        assert_eq!(count(), 3);
        let suffixed: Vec<String> = fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("scan-"))
            .collect();
        assert_eq!(suffixed.len(), 1, "{suffixed:?}");
        let hex = suffixed[0]
            .strip_prefix("scan-")
            .and_then(|n| n.strip_suffix(".pdf"))
            .unwrap();
        assert!(u64::from_str_radix(hex, 16).is_ok(), "{hex}");
        assert_eq!(
            fs::read(folder.join(&suffixed[0])).unwrap(),
            b"%PDF-1.4 content"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        t.store(&first).await.unwrap();
        assert_eq!(count(), 3, "the suffixed copy counts as stored");
    }

    #[test]
    fn ambiguous_layout_needs_force_and_cannot_shrink() {
        let params = |extra: &str| -> toml::Table {
            toml::from_str(&format!("path = \"/srv/x\"\n{extra}")).unwrap()
        };
        let err = PathFactory
            .create("t", params("layout = \"{filename}\""))
            .err()
            .unwrap();
        assert!(err.contains("allow_ambiguous_layout"), "{err}");
        assert!(
            PathFactory
                .create(
                    "t",
                    params("layout = \"{filename}\"\nallow_ambiguous_layout = true")
                )
                .is_ok()
        );
        assert!(
            PathFactory
                .create(
                    "t",
                    params(
                        "layout = \"{filename}\"\nallow_ambiguous_layout = true\nmax_age = \"30d\""
                    )
                )
                .is_err()
        );
    }

    #[test]
    fn rejects_bad_params() {
        for extra in [
            "layout = \"{filename}\"",
            "filter = [\"/pdf\"]",
            "max_age = \"forever\"",
            "max_size = \"lots\"",
            "colour = \"blue\"",
        ] {
            let params: toml::Table =
                toml::from_str(&format!("path = \"/srv/x\"\n{extra}")).unwrap();
            assert!(PathFactory.create("t", params).is_err(), "{extra}");
        }
        let relative: toml::Table = toml::from_str("path = \"x\"").unwrap();
        assert!(PathFactory.create("t", relative).is_err());
    }
}
