//! Metadata of a mail, derived from the raw message.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::mail::{Attachment, Envelope, MailId};

/// Metadata of a mail. It is not stored anywhere: the trail holds only the
/// raw message, and everything here can be derived from it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailRecord {
    /// Mail id.
    pub id: MailId,
    /// Receive time (for mails read from a trail: derived from the id in
    /// the local time zone).
    pub received: Timestamp,
    /// Envelope (empty for mails read from a trail).
    #[serde(default)]
    pub envelope: Envelope,
    /// Size of the raw message in bytes.
    pub size: u64,
    /// SHA-256 of the raw message (lower-case hex).
    pub sha256: String,
    /// The attachments that targets store.
    #[serde(default)]
    pub attachments: Vec<AttachmentInfo>,
    /// The MIME parser failed; the mail is kept in the trails only.
    #[serde(default)]
    pub parse_failed: bool,
}

/// Name, type, size and hash of one attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentInfo {
    /// Sanitized file name.
    pub filename: String,
    /// MIME type.
    pub content_type: String,
    /// Decoded size in bytes.
    pub size: u64,
    /// SHA-256 of the decoded content.
    pub sha256: String,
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

impl MailRecord {
    pub(crate) fn new(
        id: MailId,
        received: Timestamp,
        envelope: Envelope,
        raw: &[u8],
        attachments: &[Attachment],
    ) -> Self {
        MailRecord {
            id,
            received,
            envelope,
            size: raw.len() as u64,
            sha256: sha256_hex(raw),
            attachments: attachments
                .iter()
                .map(AttachmentInfo::from_attachment)
                .collect(),
            parse_failed: false,
        }
    }
}

/// Receive time of a mail read from a trail: its id in the local time zone.
pub(crate) fn received_from_id(id: MailId) -> Timestamp {
    id.time()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .map(|z| z.timestamp())
        .unwrap_or_else(|_| Timestamp::now())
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

    #[test]
    fn sha256_is_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
