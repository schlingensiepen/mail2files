//! Mail identifiers, envelopes and parsed mails.

use std::{fmt, str::FromStr, sync::Arc};

use jiff::civil::DateTime;
use mail_parser::MessageParser;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::record::{AttachmentInfo, MailRecord, sha256_hex};

/// Identifier of an accepted mail: local receive time (seconds) plus a
/// sequence number `0000`–`9999`.
///
/// Textual form: `YYYY-MM-DD_HH-MM-SS_NNNN`. Ordering is chronological.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MailId {
    time: DateTime,
    seq: u16,
}

/// Highest sequence number plus one; sequence numbers wrap around.
pub const SEQ_MODULO: u16 = 10_000;

impl MailId {
    /// Creates an id; sub-second parts of `time` are dropped.
    pub fn new(time: DateTime, seq: u16) -> Result<Self, String> {
        if seq >= SEQ_MODULO {
            return Err(format!("sequence number {seq} out of range"));
        }
        let time = time
            .with()
            .subsec_nanosecond(0)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(MailId { time, seq })
    }

    /// Builds an id from separate date (`YYYY-MM-DD`), time (`HH-MM-SS`)
    /// and sequence (`NNNN`) texts.
    pub fn from_parts(date: &str, time: &str, seq: &str) -> Option<Self> {
        let (y, mo, d) = split3(date, '-')?;
        let (h, mi, s) = split3(time, '-')?;
        if y.len() != 4 || [mo, d, h, mi, s].iter().any(|p| p.len() != 2) || seq.len() != 4 {
            return None;
        }
        if !seq.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let dt = DateTime::new(
            y.parse().ok()?,
            mo.parse().ok()?,
            d.parse().ok()?,
            h.parse().ok()?,
            mi.parse().ok()?,
            s.parse().ok()?,
            0,
        )
        .ok()?;
        MailId::new(dt, seq.parse().ok()?).ok()
    }

    /// Local receive time.
    pub fn time(&self) -> DateTime {
        self.time
    }

    /// Sequence number.
    pub fn seq(&self) -> u16 {
        self.seq
    }

    /// `YYYY`
    pub fn year(&self) -> String {
        format!("{:04}", self.time.year())
    }

    /// `MM`
    pub fn month(&self) -> String {
        format!("{:02}", self.time.month())
    }

    /// `DD`
    pub fn day(&self) -> String {
        format!("{:02}", self.time.day())
    }

    /// `YYYY-MM-DD`
    pub fn date(&self) -> String {
        format!("{}-{}-{}", self.year(), self.month(), self.day())
    }

    /// `HH-MM-SS`
    pub fn clock(&self) -> String {
        format!(
            "{:02}-{:02}-{:02}",
            self.time.hour(),
            self.time.minute(),
            self.time.second()
        )
    }

    /// `NNNN`
    pub fn seq_text(&self) -> String {
        format!("{:04}", self.seq)
    }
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
        write!(f, "{}_{}_{}", self.date(), self.clock(), self.seq_text())
    }
}

impl FromStr for MailId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (date, time, seq) = split3(s, '_').ok_or_else(|| format!("invalid mail id {s:?}"))?;
        MailId::from_parts(date, time, seq).ok_or_else(|| format!("invalid mail id {s:?}"))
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

/// An accepted mail: its record (metadata and receipts), the raw message
/// and the extracted attachments.
#[derive(Debug, Clone)]
pub struct Mail {
    record: MailRecord,
    raw: Arc<Vec<u8>>,
    attachments: Arc<Vec<Attachment>>,
}

impl Mail {
    /// Creates a new mail at intake time: extracts the attachments and builds
    /// a fresh record without receipts.
    pub fn new(id: MailId, received: jiff::Timestamp, envelope: Envelope, raw: Vec<u8>) -> Self {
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

    /// Rebuilds a mail from a stored record and the raw message, for
    /// copying between trails and for refilling targets.
    pub fn from_record(mut record: MailRecord, raw: Vec<u8>) -> Self {
        let extracted = extract_attachments_checked(&raw);
        record.parse_failed |= extracted.is_none();
        let attachments = extracted.unwrap_or_default();
        Mail {
            record,
            raw: Arc::new(raw),
            attachments: Arc::new(attachments),
        }
    }

    /// Adds receipts to the record (merging with existing ones).
    pub fn add_receipts(
        &mut self,
        receipts: &std::collections::BTreeMap<String, crate::record::Receipt>,
    ) {
        self.record.merge_receipts(receipts);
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

    /// Metadata and receipts.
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

impl AttachmentInfo {
    pub(crate) fn from_attachment(a: &Attachment) -> Self {
        AttachmentInfo {
            filename: a.filename.clone(),
            content_type: a.content_type.clone(),
            size: a.data.len() as u64,
            sha256: sha256_hex(&a.data),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_builder::MessageBuilder;

    #[test]
    fn id_roundtrip_and_order() {
        let a: MailId = "2030-01-02_10-20-30_0042".parse().unwrap();
        assert_eq!(a.to_string(), "2030-01-02_10-20-30_0042");
        assert_eq!(a.date(), "2030-01-02");
        assert_eq!(a.clock(), "10-20-30");
        assert_eq!(a.seq(), 42);
        let b: MailId = "2030-01-02_10-20-30_0043".parse().unwrap();
        let c: MailId = "2030-01-02_10-20-31_0000".parse().unwrap();
        assert!(a < b && b < c);
        assert!("2030-13-02_10-20-30_0042".parse::<MailId>().is_err());
        assert!("2030-01-02_10-20-30_86".parse::<MailId>().is_err());
        assert!("2030-01-02-10-20-30-0042".parse::<MailId>().is_err());
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<MailId>(&json).unwrap(), a);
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
