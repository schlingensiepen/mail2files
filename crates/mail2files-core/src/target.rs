//! The plugin API: target traits, factories and the registry.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use serde::de::DeserializeOwned;

use crate::{
    mail::{Mail, MailId},
    record::MailRecord,
};

/// Error of a target operation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TargetError {
    /// I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The target does not support this operation.
    #[error("operation not supported by this target")]
    Unsupported,
    /// The requested mail is not present.
    #[error("mail {0} not found")]
    NotFound(MailId),
    /// A different mail with the same id (or the same file name) already
    /// exists. Nothing was overwritten.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The operation exceeded the configured timeout.
    #[error("operation timed out")]
    Timeout,
    /// Any other failure.
    #[error("{0}")]
    Other(String),
}

/// Limits after which the reconcile worker removes the oldest mails from a
/// target. Removal only happens for mails that are safe in a trail and
/// confirmed by at least one target that does not shrink.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShrinkPolicy {
    /// Keep the target below this many bytes.
    pub max_size: Option<u64>,
    /// Remove mails older than this.
    pub max_age: Option<Duration>,
}

/// A delivery target (for example a directory).
///
/// Implementations must make [`Target::store`] idempotent: storing the same
/// mail twice must not create duplicates, and storing a mail that is only
/// partly present must complete it. The reconcile worker relies on this: it
/// stores every mail without a receipt again instead of guessing from
/// partial presence. A store that fails half-way must return an error; it
/// is retried later.
#[async_trait]
pub trait Target: Send + Sync + 'static {
    /// Checks that the target is reachable and usable.
    async fn probe(&self) -> Result<(), TargetError>;

    /// Stores a mail (typically its attachments).
    async fn store(&self, mail: &Mail) -> Result<(), TargetError>;

    /// Whether the mail described by `record` is **completely** present
    /// (every file it would store exists with the expected content size).
    /// `None` if the target cannot tell. Used by refill mode `missing` to
    /// restore mails that were removed from the target.
    async fn contains(&self, _record: &MailRecord) -> Result<Option<bool>, TargetError> {
        Ok(None)
    }

    /// Housekeeping, called once per reconcile pass while the target is
    /// reachable (for example removing stale temporary files).
    async fn maintenance(&self) -> Result<(), TargetError> {
        Ok(())
    }

    /// Shrink limits, if the target is configured to shrink.
    fn shrink_policy(&self) -> Option<ShrinkPolicy> {
        None
    }

    /// Bytes used per mail; required when [`Target::shrink_policy`] is set.
    async fn usage(&self) -> Result<BTreeMap<MailId, u64>, TargetError> {
        Err(TargetError::Unsupported)
    }

    /// Removes a mail; required when [`Target::shrink_policy`] is set.
    async fn remove(&self, _id: MailId) -> Result<(), TargetError> {
        Err(TargetError::Unsupported)
    }
}

/// A trail: the journal that holds every accepted mail and its record.
///
/// Trails are written before a mail is acknowledged and are the source for
/// refilling all other targets. Several trails replicate each other.
#[async_trait]
pub trait Journal: Send + Sync + 'static {
    /// Checks that the trail is reachable and usable.
    async fn probe(&self) -> Result<(), TargetError>;

    /// Durably stores the raw mail and its record.
    ///
    /// If a mail with the same id already exists, implementations compare
    /// the content (the record's SHA-256): the same mail only merges the
    /// receipts into the stored record; a different mail must not be
    /// overwritten and yields [`TargetError::Conflict`]. On a conflict the
    /// service retries the acceptance with a new id.
    async fn append(&self, mail: &Mail) -> Result<(), TargetError>;

    /// Ids of all mails in the trail.
    async fn list(&self) -> Result<BTreeSet<MailId>, TargetError>;

    /// Reads the raw message.
    async fn read_raw(&self, id: MailId) -> Result<Vec<u8>, TargetError>;

    /// Reads the record (reconstructing it from the raw message if needed).
    async fn read_record(&self, id: MailId) -> Result<MailRecord, TargetError>;

    /// Replaces the stored record.
    async fn write_record(&self, record: &MailRecord) -> Result<(), TargetError>;

    /// Deletes a mail; used to roll back a failed acceptance.
    async fn discard(&self, id: MailId) -> Result<(), TargetError>;

    /// Housekeeping, called once per reconcile pass while the trail is
    /// reachable (for example removing stale temporary files).
    async fn maintenance(&self) -> Result<(), TargetError> {
        Ok(())
    }
}

/// What a factory produces.
pub enum TargetInstance {
    /// A trail.
    Journal(Arc<dyn Journal>),
    /// Any other target.
    Target(Arc<dyn Target>),
}

/// Creates targets of one type from their `[[target]]` parameters.
pub trait TargetFactory: Send + Sync + 'static {
    /// Whether this type is a trail. Trails take no `refill` / `backfill`.
    fn is_journal(&self) -> bool;

    /// Builds a target. `params` holds every key of the `[[target]]` entry
    /// except `name`, `type`, `refill` and `backfill`; unknown keys should
    /// be rejected (see [`parse_params`]).
    fn create(&self, name: &str, params: toml::Table) -> Result<TargetInstance, String>;
}

/// Deserializes type-specific parameters. Use `#[serde(deny_unknown_fields)]`
/// on `T` to reject typos.
pub fn parse_params<T: DeserializeOwned>(params: toml::Table) -> Result<T, String> {
    toml::Value::Table(params)
        .try_into()
        .map_err(|e: toml::de::Error| e.message().to_string())
}

/// Target types known to a binary, by `type` name.
#[derive(Default, Clone)]
pub struct Registry {
    factories: BTreeMap<String, Arc<dyn TargetFactory>>,
}

impl Registry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a factory under a new type name.
    ///
    /// # Panics
    ///
    /// If the type name is already registered: replacing a type by accident
    /// (for example a built-in one) is a programming error. Use
    /// [`Registry::replace`] to override a type deliberately.
    pub fn register(&mut self, kind: &str, factory: Arc<dyn TargetFactory>) -> &mut Self {
        assert!(
            !self.factories.contains_key(kind),
            "target type {kind:?} is already registered; use Registry::replace to override it"
        );
        self.factories.insert(kind.to_string(), factory);
        self
    }

    /// Registers a factory, replacing an existing type of the same name.
    /// Returns the replaced factory, if any.
    pub fn replace(
        &mut self,
        kind: &str,
        factory: Arc<dyn TargetFactory>,
    ) -> Option<Arc<dyn TargetFactory>> {
        self.factories.insert(kind.to_string(), factory)
    }

    /// Looks up a factory.
    pub fn get(&self, kind: &str) -> Option<&Arc<dyn TargetFactory>> {
        self.factories.get(kind)
    }

    /// Registered type names.
    pub fn kinds(&self) -> impl Iterator<Item = &str> {
        self.factories.keys().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dummy;
    impl TargetFactory for Dummy {
        fn is_journal(&self) -> bool {
            false
        }
        fn create(&self, _: &str, _: toml::Table) -> Result<TargetInstance, String> {
            Err("unused".into())
        }
    }

    #[test]
    #[should_panic(expected = "already registered")]
    fn duplicate_registration_panics() {
        let mut r = Registry::new();
        r.register("x", Arc::new(Dummy));
        r.register("x", Arc::new(Dummy));
    }

    #[test]
    fn replace_is_explicit() {
        let mut r = Registry::new();
        assert!(r.replace("x", Arc::new(Dummy)).is_none());
        assert!(r.replace("x", Arc::new(Dummy)).is_some());
        assert_eq!(r.kinds().collect::<Vec<_>>(), ["x"]);
    }
}
