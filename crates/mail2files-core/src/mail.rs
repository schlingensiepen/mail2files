//! Mail identifiers, envelopes and parsed mails.

use std::{fmt, str::FromStr, sync::Arc};

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use mail_parser::MessageParser;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::record::{MailRecord, received_from_id};

/// Identifier of an accepted mail: the instant of acceptance in
/// milliseconds and the first 8 hex digits of the SHA-256 of the raw mail
/// ([`MailId::hash`]). Every file name contains both, so a name never
/// stands for two different mails, and every copy can be checked.
///
/// Textual form `YYYY-MM-DD_HH-MM-SS.mmmZ_hhhhhhhh` (UTC). Ordering is
/// chronological. An id without hash (`YYYY-MM-DD_HH-MM-SS.mmmZ`) exists
/// only until [`Mail::new`] adds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MailId {
    at: Timestamp,
    hash: Option<u32>,
}

static LOCAL_ZONE: std::sync::OnceLock<TimeZone> = std::sync::OnceLock::new();

/// Sets the time zone of local dates and times in file names, once per
/// process (later calls with another zone are refused). Without it, the
/// system time zone is used.
pub fn set_local_zone(tz: TimeZone) -> Result<(), String> {
    let set = LOCAL_ZONE.get_or_init(|| tz.clone());
    if *set == tz {
        Ok(())
    } else {
        Err(format!(
            "time zone already set to {:?}",
            set.iana_name().unwrap_or("?")
        ))
    }
}

/// The time zone of local dates and times in file names.
pub fn local_zone() -> TimeZone {
    LOCAL_ZONE.get().cloned().unwrap_or_else(TimeZone::system)
}

/// The first 8 hex digits of the SHA-256 of `raw`, as a number.
pub fn short_hash(raw: &[u8]) -> u32 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(raw);
    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]])
}

/// Parses `hhhhhhhh` (8 lower-case hex digits).
pub fn parse_hash(text: &str) -> Option<u32> {
    if text.len() != 8
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    u32::from_str_radix(text, 16).ok()
}

impl MailId {
    /// Creates an id for an instant; sub-millisecond parts are dropped.
    pub fn at(instant: Timestamp) -> Self {
        let at = Timestamp::from_millisecond(instant.as_millisecond()).expect("in range");
        MailId { at, hash: None }
    }

    /// The same id with the content hash (see [`short_hash`]).
    pub fn with_hash(self, hash: u32) -> Self {
        MailId {
            hash: Some(hash),
            ..self
        }
    }

    /// The content hash.
    pub fn hash(&self) -> Option<u32> {
        self.hash
    }

    /// `hhhhhhhh`, the content hash in lower-case hex (empty without one).
    pub fn hash_text(&self) -> String {
        self.hash.map(|h| format!("{h:08x}")).unwrap_or_default()
    }

    /// The instant of acceptance.
    pub fn timestamp(&self) -> Timestamp {
        self.at
    }

    /// Local date and time in the zone of file names ([`local_zone`]).
    pub fn local(&self) -> DateTime {
        self.local_in(&local_zone())
    }

    /// Local date and time in `tz`.
    pub fn local_in(&self, tz: &TimeZone) -> DateTime {
        self.at.to_zoned_datetime(tz.clone()).datetime()
    }

    /// The milliseconds.
    pub fn millis(&self) -> u16 {
        self.at.subsec_millisecond() as u16
    }

    /// `YYYY` (local)
    pub fn year(&self) -> String {
        format!("{:04}", self.local().year())
    }

    /// `MM` (local)
    pub fn month(&self) -> String {
        format!("{:02}", self.local().month())
    }

    /// `DD` (local)
    pub fn day(&self) -> String {
        format!("{:02}", self.local().day())
    }

    /// `YYYY-MM-DD` (local)
    pub fn date(&self) -> String {
        date_text(self.local())
    }

    /// `HH-MM-SS` (local)
    pub fn clock(&self) -> String {
        clock_text(self.local())
    }

    /// `mmm`, the milliseconds.
    pub fn millis_text(&self) -> String {
        format!("{:03}", self.millis())
    }

    /// UTC `YYYY-MM-DD` and `HH-MM-SS.mmm`.
    pub fn utc_texts(&self) -> (String, String) {
        let utc = self.at.to_zoned_datetime(TimeZone::UTC).datetime();
        (
            date_text(utc),
            format!("{}.{}", clock_text(utc), self.millis_text()),
        )
    }

    /// Builds an id from UTC texts `YYYY-MM-DD` and `HH-MM-SS.mmm`.
    pub fn from_utc_texts(date: &str, time: &str) -> Option<Self> {
        let (clock, millis) = time.split_once('.')?;
        if millis.len() != 3 || !millis.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let civil = civil_from_texts(date, clock)?
            .with()
            .millisecond(millis.parse().ok()?)
            .build()
            .ok()?;
        let at = civil.to_zoned_datetime(TimeZone::UTC).ok()?.timestamp();
        Some(MailId::at(at))
    }
}

fn date_text(t: DateTime) -> String {
    format!("{:04}-{:02}-{:02}", t.year(), t.month(), t.day())
}

fn clock_text(t: DateTime) -> String {
    format!("{:02}-{:02}-{:02}", t.hour(), t.minute(), t.second())
}

fn civil_from_texts(date: &str, time: &str) -> Option<DateTime> {
    let (y, mo, d) = split3(date, '-')?;
    let (h, mi, s) = split3(time, '-')?;
    if y.len() != 4 || [mo, d, h, mi, s].iter().any(|p| p.len() != 2) {
        return None;
    }
    if ![y, mo, d, h, mi, s]
        .iter()
        .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    DateTime::new(
        y.parse().ok()?,
        mo.parse().ok()?,
        d.parse().ok()?,
        h.parse().ok()?,
        mi.parse().ok()?,
        s.parse().ok()?,
        0,
    )
    .ok()
}

fn split3(text: &str, sep: char) -> Option<(&str, &str, &str)> {
    let mut it = text.split(sep);
    let parts = (it.next()?, it.next()?, it.next()?);
    if it.next().is_some() {
        return None;
    }
    Some(parts)
}

impl fmt::Display for MailId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (date, time) = self.utc_texts();
        write!(f, "{date}_{time}Z")?;
        if self.hash.is_some() {
            write!(f, "_{}", self.hash_text())?;
        }
        Ok(())
    }
}

impl FromStr for MailId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.split('_').collect();
        let id = match parts.as_slice() {
            [date, time] => time
                .strip_suffix('Z')
                .and_then(|time| MailId::from_utc_texts(date, time)),
            [date, time, hash] => time
                .strip_suffix('Z')
                .and_then(|time| MailId::from_utc_texts(date, time))
                .zip(parse_hash(hash))
                .map(|(id, hash)| id.with_hash(hash)),
            _ => None,
        };
        id.ok_or_else(|| format!("invalid mail id {s:?}"))
    }
}

impl Serialize for MailId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MailId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        text.parse().map_err(de::Error::custom)
    }
}

/// SMTP envelope and connection data of a mail.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// Remote address of the client, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    /// Name given in HELO/EHLO.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helo: Option<String>,
    /// Reverse path (`MAIL FROM`), empty for the null sender.
    #[serde(default)]
    pub mail_from: String,
    /// Forward paths (`RCPT TO`).
    #[serde(default)]
    pub rcpt_to: Vec<String>,
}

/// One attachment of a mail, already transfer-decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// Sanitized file name, unique within the mail.
    pub filename: String,
    /// MIME type in lower case, e.g. `application/pdf`.
    pub content_type: String,
    /// Decoded content.
    pub data: Vec<u8>,
}

/// An accepted mail: its metadata, the raw message and the extracted
/// attachments.
#[derive(Debug, Clone)]
pub struct Mail {
    record: MailRecord,
    raw: Arc<Vec<u8>>,
    attachments: Arc<Vec<Attachment>>,
}

impl Mail {
    /// Creates a new mail at intake time: extracts the attachments and builds
    /// its metadata.
    /// An id without hash gets the hash of `raw`.
    pub fn new(id: MailId, received: jiff::Timestamp, envelope: Envelope, raw: Vec<u8>) -> Self {
        let id = if id.hash().is_some() {
            id
        } else {
            id.with_hash(short_hash(&raw))
        };
        let extracted = extract_attachments_checked(&raw);
        let parse_failed = extracted.is_none();
        let attachments = extracted.unwrap_or_default();
        let mut record = MailRecord::new(id, received, envelope, &raw, &attachments);
        record.parse_failed = parse_failed;
        Mail {
            record,
            raw: Arc::new(raw),
            attachments: Arc::new(attachments),
        }
    }

    /// The same mail under a different id (after an id conflict).
    pub(crate) fn with_id(&self, id: MailId) -> Self {
        let mut record = self.record.clone();
        record.id = id;
        Mail {
            record,
            raw: self.raw.clone(),
            attachments: self.attachments.clone(),
        }
    }

    /// Rebuilds a mail read from a trail, for copying between trails and
    /// for refilling targets. The receive time is derived from the id; the
    /// envelope is not known.
    pub fn from_trail(id: MailId, raw: Vec<u8>) -> Self {
        let mut mail = Mail::new(id, received_from_id(id), Envelope::default(), raw);
        mail.record.id = id;
        mail
    }

    /// Whether the raw mail matches the hash of its id. A copy that does
    /// not match is damaged.
    pub fn hash_matches(&self) -> bool {
        self.record.id.hash() == Some(short_hash(&self.raw))
    }

    /// Whether the MIME parser failed on this mail. Such a mail is kept in
    /// the trails but not delivered to other targets.
    pub fn parse_failed(&self) -> bool {
        self.record.parse_failed
    }

    /// The mail id.
    pub fn id(&self) -> MailId {
        self.record.id
    }

    /// Metadata.
    pub fn record(&self) -> &MailRecord {
        &self.record
    }

    /// The raw RFC 5322 message as received.
    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    /// The raw message as a shared buffer, for moving into worker threads
    /// without copying.
    pub fn raw_shared(&self) -> Arc<Vec<u8>> {
        self.raw.clone()
    }

    /// Extracted attachments (decoded, with unique sanitized names).
    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    /// The attachments as a shared list, for moving into worker threads
    /// without copying.
    pub fn attachments_shared(&self) -> Arc<Vec<Attachment>> {
        self.attachments.clone()
    }
}

/// Extracts all named attachments with non-empty content.
///
/// Never panics: should the MIME parser fail unexpectedly, the error is
/// logged and the mail is treated as having no attachments, so it is still
/// stored in the trails.
pub fn extract_attachments(raw: &[u8]) -> Vec<Attachment> {
    extract_attachments_checked(raw).unwrap_or_default()
}

/// Like [`extract_attachments`], but `None` if the parser failed.
pub fn extract_attachments_checked(raw: &[u8]) -> Option<Vec<Attachment>> {
    guarded(|| Some(extract_attachments_inner(raw)), || None)
}

/// Runs `f`, turning a panic into an error log and `fallback()`.
pub(crate) fn guarded<T>(f: impl FnOnce() -> T, fallback: impl FnOnce() -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => {
            tracing::error!("MIME parser failed; mail kept without attachments");
            fallback()
        }
    }
}

fn extract_attachments_inner(raw: &[u8]) -> Vec<Attachment> {
    #[cfg(test)]
    if raw
        .windows(TEST_PANIC_MARKER.len())
        .any(|w| w == TEST_PANIC_MARKER)
    {
        panic!("simulated parser failure");
    }
    let Some(message) = MessageParser::default().parse(raw) else {
        return Vec::new();
    };
    let mut out: Vec<Attachment> = Vec::new();
    for part in message.attachments() {
        let Some(name) = part.attachment_name() else {
            continue;
        };
        let data = part.decoded().into_owned();
        if data.is_empty() {
            continue;
        }
        let content_type = part
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".to_string())
            .to_ascii_lowercase();
        let base = sanitize_filename(name);
        let filename = unique_name(&base, &out);
        out.push(Attachment {
            filename,
            content_type,
            data,
        });
    }
    out
}

/// Longest sanitized file name in bytes. Leaves room for layout prefixes
/// and temporary-file affixes within the common 255-byte name limit.
pub const MAX_FILENAME_BYTES: usize = 150;

/// Test hook: a mail containing this header makes the parser panic.
#[cfg(test)]
pub(crate) const TEST_PANIC_MARKER: &[u8] = b"X-Test-Parser-Panic: yes";

/// Replaces characters that are unsafe in file names (also on SMB/CIFS
/// shares), trims leading dots and trailing dots and spaces, and limits the
/// name to [`MAX_FILENAME_BYTES`] bytes while keeping the extension.
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = trim_name(&cleaned);
    if trimmed.is_empty() {
        return "attachment".to_string();
    }
    if trimmed.len() <= MAX_FILENAME_BYTES {
        return trimmed.to_string();
    }
    let (stem, ext) = match trimmed.rfind('.') {
        Some(pos) if pos > 0 && trimmed.len() - pos <= 16 => (&trimmed[..pos], &trimmed[pos..]),
        _ => (trimmed, ""),
    };
    let budget = MAX_FILENAME_BYTES - ext.len();
    let mut cut = budget.min(stem.len());
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    let stem = trim_name(&stem[..cut]);
    let stem = if stem.is_empty() { "attachment" } else { stem };
    format!("{stem}{ext}")
}

fn trim_name(name: &str) -> &str {
    name.trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .trim()
}

fn unique_name(base: &str, existing: &[Attachment]) -> String {
    // Case-insensitive: many targets (SMB shares, macOS) do not
    // distinguish `A.pdf` from `a.pdf`.
    let taken = |n: &str| {
        existing
            .iter()
            .any(|a| a.filename.to_lowercase() == n.to_lowercase())
    };
    if !taken(base) {
        return base.to_string();
    }
    let (stem, ext) = match base.rfind('.') {
        Some(pos) if pos > 0 => (&base[..pos], &base[pos..]),
        _ => (base, ""),
    };
    (2..)
        .map(|i| format!("{stem} ({i}){ext}"))
        .find(|n| !taken(n))
        .expect("infinite iterator")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_builder::MessageBuilder;

    #[test]
    fn id_roundtrip_and_order() {
        let a: MailId = "2030-01-02_10-20-30.042Z_0badcafe".parse().unwrap();
        assert_eq!(a.to_string(), "2030-01-02_10-20-30.042Z_0badcafe");
        assert_eq!(a.utc_texts(), ("2030-01-02".into(), "10-20-30.042".into()));
        assert_eq!((a.millis(), a.millis_text()), (42, "042".to_string()));
        assert_eq!(a.hash_text(), "0badcafe");
        let b: MailId = "2030-01-02_10-20-30.043Z_00000000".parse().unwrap();
        let c: MailId = "2030-01-02_10-20-31.000Z".parse().unwrap();
        assert!(a < b && b < c);
        for bad in [
            "2030-13-02_10-20-30.042Z_0badcafe",
            "2030-01-02_10-20-30.42Z",
            "2030-01-02_10-20-30_0042",
            "2030-01-02_10-20-30",
            "2030-01-02_10-20-30.042Z_0BADCAFE",
            "2030-01-02_10-20-30.042Z_badcafe",
            "2030-01-02-10-20-30.042Z",
        ] {
            assert!(bad.parse::<MailId>().is_err(), "{bad}");
        }
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<MailId>(&json).unwrap(), a);
    }

    #[test]
    fn local_time_follows_the_time_zone() {
        let berlin = TimeZone::get("Europe/Berlin").unwrap();
        // Winter: UTC+1, summer: UTC+2.
        let winter: MailId = "2030-01-02_10-20-30.042Z".parse().unwrap();
        assert_eq!(
            winter.local_in(&berlin).to_string(),
            "2030-01-02T11:20:30.042"
        );
        let summer: MailId = "2030-07-02_10-20-30.042Z".parse().unwrap();
        assert_eq!(
            summer.local_in(&berlin).to_string(),
            "2030-07-02T12:20:30.042"
        );
    }

    #[test]
    fn new_mails_get_the_hash_of_their_content() {
        let id: MailId = "2030-01-02_10-20-30.042Z".parse().unwrap();
        let m = Mail::new(
            id,
            jiff::Timestamp::now(),
            Envelope::default(),
            b"x".to_vec(),
        );
        assert_eq!(m.id().hash(), Some(short_hash(b"x")));
        assert!(m.hash_matches());
        let forged = Mail::from_trail(m.id(), b"y".to_vec());
        assert!(!forged.hash_matches());
    }

    #[test]
    fn extracts_attachments_with_unique_names() {
        let raw = MessageBuilder::new()
            .from("scanner@example.org")
            .to("scans@example.org")
            .subject("Scan")
            .text_body("see attachment")
            .attachment("application/pdf", "scan.pdf", &b"%PDF-1"[..])
            .attachment("application/pdf", "scan.pdf", &b"%PDF-2"[..])
            .attachment("text/plain", "../evil/name.txt", &b"x"[..])
            .attachment("application/pdf", "empty.pdf", &b""[..])
            .write_to_vec()
            .unwrap();
        let atts = extract_attachments(&raw);
        let names: Vec<_> = atts.iter().map(|a| a.filename.as_str()).collect();
        assert_eq!(names, ["scan.pdf", "scan (2).pdf", "_evil_name.txt"]);
        assert_eq!(atts[0].content_type, "application/pdf");
        assert_eq!(atts[1].data, b"%PDF-2");
    }

    #[test]
    fn unique_names_are_case_insensitive() {
        let raw = MessageBuilder::new()
            .from("a@example.org")
            .to("b@example.org")
            .subject("s")
            .text_body("x")
            .attachment("application/pdf", "Scan.pdf", &b"1"[..])
            .attachment("application/pdf", "scan.PDF", &b"2"[..])
            .write_to_vec()
            .unwrap();
        let names: Vec<_> = extract_attachments(&raw)
            .into_iter()
            .map(|a| a.filename)
            .collect();
        assert_eq!(names, ["Scan.pdf", "scan (2).PDF"]);
    }

    #[test]
    fn long_and_odd_names_fit_file_system_limits() {
        let long = format!("{}.pdf", "ä".repeat(200));
        let name = sanitize_filename(&long);
        assert!(name.len() <= MAX_FILENAME_BYTES, "{}", name.len());
        assert!(name.ends_with(".pdf"));
        assert!(name.starts_with('ä'));
        assert_eq!(sanitize_filename("report. . "), "report");
        assert_eq!(
            sanitize_filename("x".repeat(400).as_str()).len(),
            MAX_FILENAME_BYTES
        );
    }

    #[test]
    fn parser_panics_are_contained() {
        let v: Vec<u8> = guarded(|| panic!("boom"), || vec![7]);
        assert_eq!(v, vec![7]);
        assert!(extract_attachments(b"\xff\xfe garbage without headers").is_empty());
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize_filename("a/b\\c.pdf"), "a_b_c.pdf");
        assert_eq!(sanitize_filename("  ..hidden "), "hidden");
        assert_eq!(sanitize_filename("..."), "attachment");
    }
}
