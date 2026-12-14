//! The per-mail record stored next to each mail in a trail.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::mail::{Attachment, Envelope, MailId};

/// Current version of the record format.
pub const RECORD_VERSION: u32 = 1;

/// Metadata of a mail plus the receipts of all targets that received it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailRecord {
    /// Format version.
    pub version: u32,
    /// Mail id.
    pub id: MailId,
    /// Receive time (UTC).
    pub received: Timestamp,
    /// SMTP envelope.
    #[serde(default)]
    pub envelope: Envelope,
    /// Size of the raw message in bytes.
    pub size: u64,
    /// SHA-256 of the raw message.
    pub sha256: String,
    /// Extracted attachments.
    #[serde(default)]
    pub attachments: Vec<AttachmentInfo>,
    /// Receipts by target name.
    #[serde(default)]
    pub receipts: BTreeMap<String, Receipt>,
    /// The MIME parser failed on this mail: it is kept in the trails, but
    /// not delivered to other targets (no attachments could be extracted).
    #[serde(default, skip_serializing_if = "is_false")]
    pub parse_failed: bool,
    /// The record was rebuilt from the raw mail because the stored one was
    /// missing or unreadable (envelope and receipts are unknown).
    #[serde(default, skip_serializing_if = "is_false")]
    pub reconstructed: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Summary of one attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentInfo {
    /// Sanitized file name.
    pub filename: String,
    /// MIME type.
    pub content_type: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 of the content.
    pub sha256: String,
}

/// Confirmation that a target stored a mail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// When the target confirmed the mail.
    pub at: Timestamp,
    /// How the mail got there.
    pub source: ReceiptSource,
    /// Set when the mail was later removed from the target on purpose
    /// (shrinking). Such a mail is never refilled into that target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_at: Option<Timestamp>,
}

/// Origin of a receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ReceiptSource {
    /// Delivered right after acceptance.
    Intake,
    /// Delivered later by the reconcile worker.
    Refill,
    /// Found already present in the target.
    Found,
    /// Marked delivered while importing a legacy trail.
    Import,
    /// The target already holds a file of this mail with different
    /// content, typically edited by a user (for example OCR applied in
    /// place). The file is left alone and counts as delivered.
    Modified,
}

impl Receipt {
    /// A receipt with the current time.
    pub fn now(source: ReceiptSource) -> Self {
        Receipt {
            at: Timestamp::now(),
            source,
            removed_at: None,
        }
    }
}

impl MailRecord {
    pub(crate) fn new(
        id: MailId,
        received: Timestamp,
        envelope: Envelope,
        raw: &[u8],
        attachments: &[Attachment],
    ) -> Self {
        MailRecord {
            version: RECORD_VERSION,
            id,
            received,
            envelope,
            size: raw.len() as u64,
            sha256: sha256_hex(raw),
            attachments: attachments
                .iter()
                .map(AttachmentInfo::from_attachment)
                .collect(),
            receipts: BTreeMap::new(),
            parse_failed: false,
            reconstructed: false,
        }
    }

    /// Rebuilds a record from the raw message when the stored record is
    /// missing or unreadable. Envelope data and receipts are lost; the
    /// receive time is derived from the id in the local time zone.
    pub fn reconstruct(id: MailId, raw: &[u8]) -> Self {
        let received = id
            .time()
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .map(|z| z.timestamp())
            .unwrap_or_else(|_| Timestamp::now());
        let attachments = crate::mail::extract_attachments_checked(raw);
        let mut record = MailRecord::new(
            id,
            received,
            Envelope::default(),
            raw,
            attachments.as_deref().unwrap_or_default(),
        );
        record.parse_failed = attachments.is_none();
        record.reconstructed = true;
        record
    }

    /// Merges the receipts of `other` into `self`: the earliest confirmation
    /// wins, a removal mark is kept if either side has one.
    pub fn merge_receipts(&mut self, other: &BTreeMap<String, Receipt>) {
        for (name, theirs) in other {
            match self.receipts.get_mut(name) {
                None => {
                    self.receipts.insert(name.clone(), theirs.clone());
                }
                Some(ours) => {
                    if theirs.at < ours.at {
                        ours.at = theirs.at;
                        ours.source = theirs.source;
                    }
                    ours.removed_at = match (ours.removed_at, theirs.removed_at) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                }
            }
        }
    }

    /// Whether `target` has confirmed this mail (and it was not removed).
    pub fn delivered_to(&self, target: &str) -> bool {
        self.receipts
            .get(target)
            .is_some_and(|r| r.removed_at.is_none())
    }
}

/// Lower-case hex SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn merge_keeps_earliest_and_removal() {
        let id: MailId = "2026-01-02_03-04-05_0001".parse().unwrap();
        let mut a = MailRecord::reconstruct(id, b"Subject: x\r\n\r\nbody\r\n");
        a.receipts.insert(
            "scans".into(),
            Receipt {
                at: ts("2026-01-02T03:05:00Z"),
                source: ReceiptSource::Refill,
                removed_at: None,
            },
        );
        let mut other = BTreeMap::new();
        other.insert(
            "scans".into(),
            Receipt {
                at: ts("2026-01-02T03:04:06Z"),
                source: ReceiptSource::Intake,
                removed_at: Some(ts("2026-02-01T00:00:00Z")),
            },
        );
        other.insert("archive".into(), Receipt::now(ReceiptSource::Found));
        a.merge_receipts(&other);
        let r = &a.receipts["scans"];
        assert_eq!(r.at, ts("2026-01-02T03:04:06Z"));
        assert_eq!(r.source, ReceiptSource::Intake);
        assert!(r.removed_at.is_some());
        assert!(!a.delivered_to("scans"));
        assert!(a.delivered_to("archive"));
        let json = serde_json::to_string(&a).unwrap();
        let back: MailRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn sha256_is_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
