//! Target type `path`: stores the attachments of each mail in a directory.
//!
//! ```toml
//! [[target]]
//! name     = "scans"
//! type     = "path"
//! path     = "/srv/scans"
//! layout   = "{year}/[{date}] [{time}.{ms}] {filename}"  # default
//! filter   = ["pdf", "image/*"]   # optional: extensions or MIME types
//! fsync    = true                 # optional, default true
//! allow_ambiguous_layout = false  # optional, see below
//! ```
//!
//! **Names.** Every file name is derived from the mail id (the instant of
//! acceptance in milliseconds) through the layout; the layout must produce
//! unique names (see [`Layout`]), otherwise the configuration check fails.
//! An attachment is present if its file exists. Existing files are never
//! deleted, and overwritten in one case only:
//!
//! **Incomplete files.** A file under the attachment's name that holds a
//! strict beginning of the attachment (empty, or cut off by an earlier
//! failed write) is replaced in place by the complete file, written to a
//! temporary file and renamed over it. Nothing is lost: the trail holds the
//! complete content. Any other file of different content is left as it is.
//!
//! **Forced ambiguous layouts.** `allow_ambiguous_layout = true` forces a
//! layout that does not produce unique names. A name clash with a file of
//! different content is then resolved by appending the current Unix time in
//! milliseconds as hex to the file stem (`scan-19b2f1c3a80.pdf`). Such a
//! target cannot tell which mails it holds, so the reconcile worker stores
//! the mails of the window again (existing identical files are recognised
//! and kept).

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use mail2files_core::{
    Attachment, Layout, Mail, MailId, Missing, Registry, Target, TargetError, TargetFactory,
    TargetInstance, async_trait,
    fsutil::{
        create_dir_all_synced, remove_stale_temporaries, require_dir, write_atomic, write_new,
    },
    layout::DEFAULT_LAYOUT,
    parse_params, toml,
};
use serde::Deserialize;

/// The type name used in `[[target]] type = "path"`.
pub const KIND: &str = "path";

/// Temporary files older than this are left-overs of crashes or abandoned
/// writes.
const STALE_TEMPORARY: std::time::Duration = std::time::Duration::from_secs(3600);

/// Directory depth searched for stale temporary files.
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
        if !layout.is_unique() {
            tracing::warn!(layout = source, "layout does not produce unique names");
        }
        let filter = p
            .filter
            .iter()
            .map(|f| Filter::parse(f))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(TargetInstance::Target(Arc::new(PathTarget {
            root: p.path,
            layout,
            filter,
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
    fsync: bool,
}

/// Whether the file at `path` holds exactly `data` (size first).
fn same_content(path: &Path, data: &[u8]) -> io::Result<bool> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() == data.len() as u64 => {
            Ok(fs::read(path)? == data)
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the file at `path` holds a strict beginning of `data`: empty or
/// cut off, so that the complete `data` can replace it without loss.
fn is_incomplete(path: &Path, data: &[u8]) -> io::Result<bool> {
    // Not following symbolic links: only a regular file is ever replaced.
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() < data.len() as u64 => {
            Ok(data.starts_with(&fs::read(path)?))
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// What a target holds of one attachment, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Need {
    Present,
    /// Write the file (relative path).
    Write(PathBuf),
    /// Replace the incomplete file (relative path, its length).
    Repair(PathBuf, u64),
    /// Missing, but its name cannot be derived (description).
    Unmappable(String),
}

impl PathTarget {
    /// Creates a target without filter.
    pub fn new(root: PathBuf, layout: Layout, fsync: bool) -> Self {
        PathTarget {
            root,
            layout,
            filter: Vec::new(),
            fsync,
        }
    }

    fn wanted<'a>(&self, attachments: &'a [Attachment]) -> impl Iterator<Item = &'a Attachment> {
        attachments.iter().filter(|a| {
            self.filter.is_empty()
                || self
                    .filter
                    .iter()
                    .any(|f| f.matches(&a.filename, &a.content_type))
        })
    }

    /// What the target holds of this attachment: its file is present,
    /// missing, or incomplete (a strict beginning of the attachment).
    fn need(&self, id: &MailId, a: &Attachment) -> io::Result<Need> {
        if id.hash().is_none() {
            // Every mail accepted by the service carries its hash.
            return Ok(Need::Unmappable(format!(
                "{} (not mappable: id without content hash)",
                a.filename
            )));
        }
        let own = self.layout.render(id, &a.filename);
        let path = self.root.join(&own);
        if is_incomplete(&path, &a.data)? {
            let len = fs::symlink_metadata(&path)?.len();
            return Ok(Need::Repair(own, len));
        }
        Ok(if fs::symlink_metadata(&path).is_ok() {
            Need::Present
        } else {
            Need::Write(own)
        })
    }

    /// What the target needs for each wanted attachment, in order.
    fn needs(&self, id: &MailId, attachments: &[Attachment]) -> io::Result<Vec<Need>> {
        self.wanted(attachments).map(|a| self.need(id, a)).collect()
    }

    /// [`Missing`] of a mail from its needs.
    fn missing_of(needs: Vec<Need>, attachments: Vec<&Attachment>) -> Missing {
        let mut missing = Missing::default();
        for (need, a) in needs.into_iter().zip(attachments) {
            match need {
                Need::Present => {}
                Need::Write(path) => missing.writes.push(path.display().to_string()),
                Need::Repair(path, len) => missing.writes.push(format!(
                    "{} (repair: replaces incomplete file, {len} of {} bytes)",
                    path.display(),
                    a.data.len()
                )),
                Need::Unmappable(text) => missing.unmappable.push(text),
            }
        }
        missing
    }

    /// Stores one file of a mail with an ambiguous layout: an existing file
    /// with the same content counts as stored, a clash gets a hex Unix
    /// millisecond suffix.
    fn write_ambiguous(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        if write_new(path, data, self.fsync)? || fs::read(path)? == data {
            return Ok(());
        }
        if is_incomplete(path, data)? {
            write_atomic(path, data, self.fsync)?;
            tracing::info!(path = %path.display(), "replaced an incomplete file");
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
            if !t.layout.is_unique() {
                for a in t.wanted(&attachments) {
                    let path = t.root.join(t.layout.render(&id, &a.filename));
                    if let Some(parent) = path.parent() {
                        create_dir_all_synced(parent, t.fsync)?;
                    }
                    t.write_ambiguous(&path, &a.data)?;
                }
                return Ok(());
            }
            let needs = t.needs(&id, &attachments)?;
            for (a, need) in t.wanted(&attachments).zip(needs) {
                match need {
                    Need::Present | Need::Unmappable(_) => {}
                    Need::Write(relative) => {
                        let path = t.root.join(&relative);
                        if let Some(parent) = path.parent() {
                            create_dir_all_synced(parent, t.fsync)?;
                        }
                        // Never replaced. `false`: the name exists already -
                        // written concurrently with the same content, or a
                        // different file that is left as it is.
                        if !write_new(&path, &a.data, t.fsync)? && !same_content(&path, &a.data)? {
                            tracing::warn!(
                                mail = %id,
                                path = %path.display(),
                                "a different file already has this name; left as it is"
                            );
                        }
                    }
                    Need::Repair(relative, _) => {
                        let path = t.root.join(&relative);
                        // Checked again right before replacing: only a strict
                        // beginning of this attachment is ever overwritten.
                        if is_incomplete(&path, &a.data)? {
                            write_atomic(&path, &a.data, t.fsync)?;
                            tracing::info!(
                                mail = %id,
                                path = %path.display(),
                                "replaced an incomplete file"
                            );
                        }
                    }
                }
            }
            Ok(())
        })
        .await
    }

    async fn missing(&self, mail: &Mail) -> Result<Option<Missing>, TargetError> {
        let id = mail.id();
        if !self.layout.is_unique() {
            return Ok(None);
        }
        let attachments = mail.attachments_shared();
        self.blocking(move |t| {
            require_dir(&t.root)?;
            let needs = t.needs(&id, &attachments)?;
            Ok(Some(PathTarget::missing_of(
                needs,
                t.wanted(&attachments).collect(),
            )))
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
}

#[cfg(test)]
mod tests {
    use mail2files_core::Envelope;

    use super::*;

    /// Test ids get a fixed content hash, so expected names are readable.
    fn test_id(id: &str) -> MailId {
        let id: MailId = id.parse().unwrap();
        id.with_hash(0x0bad_cafe)
    }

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
            test_id(id),
            jiff::Timestamp::now(),
            Envelope::default(),
            raw,
        )
    }

    fn mail_with_pdf(id: &str, pdf: &[u8]) -> Mail {
        let raw = mail_builder::MessageBuilder::new()
            .from("a@example.org")
            .to("b@example.org")
            .subject("t")
            .text_body("x")
            .attachment("application/pdf", "scan.pdf", pdf)
            .write_to_vec()
            .unwrap();
        Mail::new(
            test_id(id),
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

    fn count_files(dir: &Path) -> usize {
        let mut n = 0;
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                n += count_files(&e.path());
            } else {
                n += 1;
            }
        }
        n
    }

    fn writes(m: Option<Missing>) -> Vec<String> {
        m.unwrap().writes
    }

    const FLAT: &str = "layout = \"[{date}] [{time}.{ms}] [{hash}] {filename}\"";

    #[tokio::test]
    async fn stores_with_default_layout_and_reports_complete() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(dir.path(), "");
        let m = mail("2030-01-02_10-20-30.042Z");
        assert_eq!(
            writes(t.missing(&m).await.unwrap()),
            vec![
                "2030/[2030-01-02] [10-20-30.042] [0badcafe] scan.pdf".to_string(),
                "2030/[2030-01-02] [10-20-30.042] [0badcafe] photo.png".to_string(),
            ]
        );
        t.store(&m).await.unwrap();
        t.store(&m).await.unwrap();
        let pdf = dir
            .path()
            .join("2030/[2030-01-02] [10-20-30.042] [0badcafe] scan.pdf");
        assert_eq!(fs::read(&pdf).unwrap(), b"%PDF-1.4 content");
        assert_eq!(count_files(dir.path()), 2);
        assert_eq!(t.missing(&m).await.unwrap(), Some(Missing::default()));
    }

    #[tokio::test]
    async fn two_mails_of_one_second_get_their_own_names() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(dir.path(), FLAT);
        let one = mail_with_pdf("2030-01-02_10-20-30.001Z", b"%PDF one");
        let two = mail_with_pdf("2030-01-02_10-20-30.002Z", b"%PDF two");
        t.store(&one).await.unwrap();
        t.store(&two).await.unwrap();
        assert_eq!(
            fs::read(
                dir.path()
                    .join("[2030-01-02] [10-20-30.001] [0badcafe] scan.pdf")
            )
            .unwrap(),
            b"%PDF one"
        );
        assert_eq!(
            fs::read(
                dir.path()
                    .join("[2030-01-02] [10-20-30.002] [0badcafe] scan.pdf")
            )
            .unwrap(),
            b"%PDF two"
        );
    }

    #[tokio::test]
    async fn custom_layout_and_filter() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(
            dir.path(),
            "layout = \"archive-{year}/{id} {filename}\"\nfilter = [\"PDF\"]",
        );
        let m = mail("2030-01-02_10-20-30.001Z");
        t.store(&m).await.unwrap();
        let files: Vec<_> = fs::read_dir(dir.path().join("archive-2030"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            files,
            vec!["2030-01-02_10-20-30.001Z_0badcafe scan.pdf".to_string()]
        );
        assert_eq!(t.missing(&m).await.unwrap(), Some(Missing::default()));
        let mime = create(dir.path(), "filter = [\"image/*\"]");
        mime.store(&mail("2030-01-02_10-20-31.002Z")).await.unwrap();
        assert!(
            dir.path()
                .join("2030/[2030-01-02] [10-20-31.002] [0badcafe] photo.png")
                .exists()
        );
        assert!(
            !dir.path()
                .join("2030/[2030-01-02] [10-20-31.002] [0badcafe] scan.pdf")
                .exists()
        );
    }

    #[tokio::test]
    async fn removed_file_is_written_again_and_others_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(dir.path(), "");
        let m = mail("2030-01-02_10-20-30.010Z");
        t.store(&m).await.unwrap();
        let png = dir
            .path()
            .join("2030/[2030-01-02] [10-20-30.010] [0badcafe] photo.png");
        fs::remove_file(&png).unwrap();
        assert_eq!(
            writes(t.missing(&m).await.unwrap()),
            vec!["2030/[2030-01-02] [10-20-30.010] [0badcafe] photo.png".to_string()]
        );
        t.store(&m).await.unwrap();
        assert!(png.exists());
        // A file edited by someone under the name: present, never replaced.
        let pdf = dir
            .path()
            .join("2030/[2030-01-02] [10-20-30.010] [0badcafe] scan.pdf");
        fs::write(&pdf, b"edited by someone, longer than the original").unwrap();
        assert_eq!(t.missing(&m).await.unwrap(), Some(Missing::default()));
        t.store(&m).await.unwrap();
        assert_eq!(
            fs::read(&pdf).unwrap(),
            b"edited by someone, longer than the original"
        );
    }

    #[tokio::test]
    async fn incomplete_file_under_its_name_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(dir.path(), "");
        let m = mail("2030-01-02_10-20-30.042Z");
        t.store(&m).await.unwrap();
        let pdf = dir
            .path()
            .join("2030/[2030-01-02] [10-20-30.042] [0badcafe] scan.pdf");
        fs::write(&pdf, b"%PDF").unwrap();
        assert_eq!(
            writes(t.missing(&m).await.unwrap()),
            vec![
                "2030/[2030-01-02] [10-20-30.042] [0badcafe] scan.pdf (repair: replaces incomplete file, 4 of 16 bytes)"
                    .to_string()
            ]
        );
        t.store(&m).await.unwrap();
        assert_eq!(fs::read(&pdf).unwrap(), b"%PDF-1.4 content");
        assert_eq!(count_files(dir.path()), 2);
        // Shorter but not a beginning: left alone.
        fs::write(&pdf, b"edited").unwrap();
        t.store(&m).await.unwrap();
        assert_eq!(fs::read(&pdf).unwrap(), b"edited");
    }

    #[tokio::test]
    async fn files_of_older_versions_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("[2030-01-02] [10-20-30] [0012] scan.pdf");
        fs::write(&old, b"").unwrap();
        let t = create(dir.path(), FLAT);
        let m = mail("2030-01-02_10-20-30.000Z");
        t.store(&m).await.unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"", "not ours, never touched");
        assert_eq!(count_files(dir.path()), 3);
    }

    #[tokio::test]
    async fn forced_ambiguous_layout_replaces_an_incomplete_file() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(
            dir.path(),
            "layout = \"Scans-{year}/{filename}\"\nallow_ambiguous_layout = true",
        );
        let folder = dir.path().join("Scans-2030");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("scan.pdf"), b"").unwrap();
        t.store(&mail("2030-01-02_10-20-30.001Z")).await.unwrap();
        assert_eq!(
            fs::read(folder.join("scan.pdf")).unwrap(),
            b"%PDF-1.4 content"
        );
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn forced_ambiguous_layout_appends_hex_millis_on_clash() {
        let dir = tempfile::tempdir().unwrap();
        let t = create(
            dir.path(),
            "layout = \"Scans-{year}/{filename}\"\nallow_ambiguous_layout = true",
        );
        let first = mail("2030-01-02_10-20-30.001Z");
        assert_eq!(t.missing(&first).await.unwrap(), None);
        t.store(&first).await.unwrap();
        t.store(&first).await.unwrap();
        let folder = dir.path().join("Scans-2030");
        let count = || fs::read_dir(&folder).unwrap().count();
        assert_eq!(count(), 2, "storing the same mail again adds nothing");
        fs::write(folder.join("scan.pdf"), b"edited by someone, and longer").unwrap();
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
        std::thread::sleep(std::time::Duration::from_millis(5));
        t.store(&first).await.unwrap();
        assert_eq!(count(), 3, "the suffixed copy counts as stored");
        assert_eq!(count(), 3);
    }

    #[tokio::test]
    async fn missing_root_is_an_error_and_never_created() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("not-mounted");
        let t = create(&root, "");
        assert!(t.probe().await.is_err());
        assert!(t.store(&mail("2030-01-02_10-20-30.003Z")).await.is_err());
        assert!(t.missing(&mail("2030-01-02_10-20-30.003Z")).await.is_err());
        assert!(!root.exists());
    }

    #[test]
    fn rejects_bad_params() {
        for extra in [
            "layout = \"{filename}\"",
            "filter = [\"/pdf\"]",
            "max_size = \"10 GiB\"",
            "max_age = \"30d\"",
            "colour = \"blue\"",
            "layout = \"[{date}] [{time}] [{seq}] {filename}\"",
            "legacy_layout = \"[{date}] [{time}.{ms}] [{hash}] {filename}\"",
            "layout = \"[{date}] [{time}.{ms}] {filename}\"",
        ] {
            let params: toml::Table =
                toml::from_str(&format!("path = \"/srv/x\"\n{extra}")).unwrap();
            assert!(PathFactory.create("t", params).is_err(), "{extra}");
        }
        let relative: toml::Table = toml::from_str("path = \"x\"").unwrap();
        assert!(PathFactory.create("t", relative).is_err());
        let err = PathFactory
            .create(
                "t",
                toml::from_str("path = \"/srv/x\"\nlayout = \"{filename}\"").unwrap(),
            )
            .err()
            .unwrap();
        assert!(err.contains("allow_ambiguous_layout"), "{err}");
    }
}
