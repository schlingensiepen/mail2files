//! One-time import of trails written by older mail2files versions.
//!
//! Older versions stored the raw mail as `[YYYY-MM-DD] [HH-MM-SS] scan.eml`
//! (later `[YYYY-MM-DD] [HH-MM-SS] [NNNN] scan.eml`) in a flat directory.
//! The earliest versions used maildir names (`<unix seconds>.M…P…Q….<host>`);
//! their date and time are taken from the Unix time in the local time zone.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use mail_parser::MessageParser;
use tracing::{info, warn};

use crate::{
    mail::{Envelope, Mail, MailId},
    record::{Receipt, ReceiptSource},
    service::Service,
};

/// Result of an import.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportReport {
    /// Mails written into the trails.
    pub imported: usize,
    /// Mails already present in a trail.
    pub skipped: usize,
    /// Files that could not be imported, with the reason.
    pub failed: Vec<(PathBuf, String)>,
    /// Files whose names were not recognised (not imported).
    pub unrecognised: Vec<PathBuf>,
}

struct Candidate {
    path: PathBuf,
    date: String,
    time: String,
    seq: Option<String>,
}

/// Parses `[date] [time] [NNNN] name.eml` or `[date] [time] name.eml`.
fn parse_legacy_name(name: &str) -> Option<(String, String, Option<String>)> {
    let stem = name.strip_suffix(".eml")?;
    let rest = stem.strip_prefix('[')?;
    let (date, rest) = rest.split_once("] [")?;
    let (time, rest) = rest.split_once(']')?;
    let rest = rest.strip_prefix(' ')?;
    let seq = rest
        .strip_prefix('[')
        .and_then(|r| r.split_once(']'))
        .map(|(s, _)| s.to_string())
        .filter(|s| s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()));
    MailId::from_parts(date, time, seq.as_deref().unwrap_or("0000"))?;
    Some((date.to_string(), time.to_string(), seq))
}

/// Parses a maildir name `<unix seconds>.M<usec>P<pid>Q<n>.<host>` into
/// local date and time.
fn parse_maildir_name(name: &str) -> Option<(String, String, Option<String>)> {
    let (secs, rest) = name.split_once('.')?;
    if secs.len() < 9 || secs.len() > 11 || !secs.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let unique = rest.strip_prefix('M')?.split_once('.')?.0;
    let (usec, rest) = unique.split_once('P')?;
    let (pid, queue) = rest.split_once('Q')?;
    if [usec, pid, queue]
        .iter()
        .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let local = jiff::Timestamp::from_second(secs.parse().ok()?)
        .ok()?
        .to_zoned_datetime(jiff::tz::TimeZone::system());
    Some((
        local.strftime("%Y-%m-%d").to_string(),
        local.strftime("%H-%M-%S").to_string(),
        None,
    ))
}

fn collect(
    dir: &Path,
    depth: usize,
    out: &mut Vec<Candidate>,
    unknown: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() && depth > 0 {
            collect(&path, depth - 1, out, unknown)?;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // Hidden files and files of the current trail format (for example
        // when the old trail directory is also the new trail) are skipped.
        let current = [".eml", ".json"].iter().any(|ext| {
            name.strip_suffix(ext)
                .is_some_and(|stem| stem.parse::<MailId>().is_ok())
        });
        if name.starts_with('.') || current {
            continue;
        }
        match parse_legacy_name(&name).or_else(|| parse_maildir_name(&name)) {
            Some((date, time, seq)) => out.push(Candidate {
                path,
                date,
                time,
                seq,
            }),
            None => unknown.push(path),
        }
    }
    Ok(())
}

/// Assigns ids: an explicit sequence number is kept; files without one get
/// `0000`, `0001`, … within the same second, ordered by file name, so a
/// repeated import yields the same ids.
fn assign_ids(mut candidates: Vec<Candidate>) -> Vec<(MailId, PathBuf)> {
    // Explicit sequence numbers first, so generated ones avoid them; a
    // duplicate gets the next free number of the same second.
    candidates.sort_by(|a, b| (a.seq.is_none(), &a.path).cmp(&(b.seq.is_none(), &b.path)));
    let mut used: BTreeSet<MailId> = BTreeSet::new();
    let mut out = Vec::new();
    for c in candidates {
        let start: u16 = c.seq.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0);
        let id = (start..crate::mail::SEQ_MODULO)
            .filter_map(|n| MailId::from_parts(&c.date, &c.time, &format!("{n:04}")))
            .find(|id| !used.contains(id));
        if let Some(id) = id {
            used.insert(id);
            out.push((id, c.path));
        }
    }
    out.sort();
    out
}

fn envelope_from_headers(raw: &[u8]) -> Envelope {
    let mut envelope = Envelope::default();
    if let Some(msg) = MessageParser::default().parse(raw) {
        if let Some(from) = msg.from().and_then(|l| l.first()).and_then(|m| m.address()) {
            envelope.mail_from = from.to_string();
        }
        if let Some(to) = msg.to() {
            envelope.rcpt_to = to
                .mailboxes()
                .filter_map(|m| m.address().map(str::to_string))
                .collect();
        }
    }
    envelope
}

impl Service {
    /// Imports legacy trail files from `dir` (and one level of
    /// sub-directories) into all available trails.
    ///
    /// With `mark_delivered`, every other target gets an `import` receipt,
    /// so the reconcile worker does not deliver these old mails again.
    pub async fn import_legacy_trail(
        &self,
        dir: &Path,
        mark_delivered: bool,
    ) -> io::Result<ImportReport> {
        let mut report = ImportReport::default();
        if !mark_delivered {
            let refilled: Vec<&str> = self
                .engine()
                .sinks
                .iter()
                .filter(|s| s.refill != crate::config::RefillMode::None)
                .map(|s| s.slot.name.as_str())
                .collect();
            if !refilled.is_empty() {
                warn!(
                    targets = ?refilled,
                    "imported mails are not marked delivered: they will be delivered again; \
                     files written by the old version keep their old names, so these targets \
                     will hold duplicates"
                );
            }
        }
        let mut candidates = Vec::new();
        collect(dir, 1, &mut candidates, &mut report.unrecognised)?;
        let engine = self.engine();

        let mut existing: BTreeSet<MailId> = BTreeSet::new();
        let mut usable = Vec::new();
        for journal in &engine.journals {
            match journal.call(|j| async move { j.list().await }).await {
                Ok(ids) => {
                    existing.extend(ids);
                    usable.push(journal.clone());
                }
                Err(e) => {
                    warn!(trail = %journal.name, error = %e, "trail unavailable, not imported there")
                }
            }
        }
        if usable.is_empty() {
            return Err(io::Error::other("no trail available"));
        }

        for (id, path) in assign_ids(candidates) {
            if existing.contains(&id) {
                report.skipped += 1;
                continue;
            }
            let raw = match fs::read(&path) {
                Ok(raw) => raw,
                Err(e) => {
                    report.failed.push((path, e.to_string()));
                    continue;
                }
            };
            let received = id
                .time()
                .to_zoned_datetime(jiff::tz::TimeZone::system())
                .map(|z| z.timestamp())
                .unwrap_or_else(|_| jiff::Timestamp::now());
            let envelope = envelope_from_headers(&raw);
            let mut mail = Mail::new(id, received, envelope, raw);
            if mark_delivered {
                let receipts: BTreeMap<String, Receipt> = engine
                    .sinks
                    .iter()
                    .map(|s| {
                        (
                            s.slot.name.clone(),
                            Receipt {
                                at: received,
                                source: ReceiptSource::Import,
                                removed_at: None,
                            },
                        )
                    })
                    .collect();
                mail.add_receipts(&receipts);
            }
            let mail = Arc::new(mail);
            let mut ok = 0;
            let mut last_error = String::new();
            for journal in &usable {
                let copy = mail.clone();
                match journal
                    .call(move |j| async move { j.append(&copy).await })
                    .await
                {
                    Ok(()) => ok += 1,
                    Err(e) => last_error = e.to_string(),
                }
            }
            if ok > 0 {
                existing.insert(id);
                report.imported += 1;
            } else {
                report.failed.push((path, last_error));
            }
        }
        info!(
            imported = report.imported,
            skipped = report.skipped,
            failed = report.failed.len(),
            "legacy trail import finished"
        );
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_maildir_names() {
        let (date, time, seq) = parse_maildir_name("1760615412.M694844P356Q9.cronicle").unwrap();
        let expected = jiff::Timestamp::from_second(1_760_615_412)
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::system());
        assert_eq!(date, expected.strftime("%Y-%m-%d").to_string());
        assert_eq!(time, expected.strftime("%H-%M-%S").to_string());
        assert_eq!(seq, None);
        for bad in [
            "scan.pdf",
            "1760615412.cronicle",
            "1760615412.M1P2.cronicle",
            "17606.M1P2Q3.cronicle",
            "1760615412.MxP2Q3.cronicle",
        ] {
            assert!(parse_maildir_name(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn parses_legacy_names() {
        assert_eq!(
            parse_legacy_name("[2030-03-04] [11-22-33] scan.eml"),
            Some(("2030-03-04".into(), "11-22-33".into(), None))
        );
        assert_eq!(
            parse_legacy_name("[2030-03-04] [11-22-33] [0007] scan.eml"),
            Some(("2030-03-04".into(), "11-22-33".into(), Some("0007".into())))
        );
        assert_eq!(parse_legacy_name("scan.eml"), None);
        assert_eq!(parse_legacy_name("[2030-03-04] [11-22-33] scan.pdf"), None);
        assert_eq!(parse_legacy_name("[2026-13-05] [11-22-33] scan.eml"), None);
    }

    #[test]
    fn explicit_and_generated_ids_never_collide() {
        let c = |name: &str| {
            let (date, time, seq) = parse_legacy_name(name).unwrap();
            Candidate {
                path: PathBuf::from(name),
                date,
                time,
                seq,
            }
        };
        let ids = assign_ids(vec![
            c("[2030-03-04] [11-22-33] a.eml"),
            c("[2030-03-04] [11-22-33] [0000] b.eml"),
            c("[2030-03-04] [11-22-33] [0000] c.eml"),
        ]);
        let unique: BTreeSet<MailId> = ids.iter().map(|(id, _)| *id).collect();
        assert_eq!(unique.len(), 3, "{ids:?}");
        assert_eq!(
            ids[0].1,
            PathBuf::from("[2030-03-04] [11-22-33] [0000] b.eml")
        );
    }

    #[test]
    fn assigns_stable_ids_within_a_second() {
        let c = |name: &str| {
            let (date, time, seq) = parse_legacy_name(name).unwrap();
            Candidate {
                path: PathBuf::from(name),
                date,
                time,
                seq,
            }
        };
        let ids = assign_ids(vec![
            c("[2030-03-04] [11-22-33] scan.eml"),
            c("[2030-03-04] [11-22-33] scan2.eml"),
            c("[2030-03-04] [11-22-34] [0042] scan.eml"),
        ]);
        let texts: Vec<String> = ids.iter().map(|(id, _)| id.to_string()).collect();
        assert_eq!(
            texts,
            [
                "2030-03-04_11-22-33_0000",
                "2030-03-04_11-22-33_0001",
                "2030-03-04_11-22-34_0042"
            ]
        );
    }
}
