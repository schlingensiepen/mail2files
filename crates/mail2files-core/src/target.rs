//! The plugin API: target traits, factories and the registry.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use async_trait::async_trait;
use serde::de::DeserializeOwned;

use crate::mail::{Mail, MailId};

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

/// A delivery target (for example a directory).
///
/// There is no stored delivery state: the target itself is the state. The
/// reconcile worker asks [`Target::missing`] which files of a mail the
/// target lacks and calls [`Target::store`] for those mails. Both must
/// recognise files that were stored earlier, and `store` must never delete
/// an existing file and overwrite one only if it is an incomplete copy of
/// the same content. A store that fails
/// half-way must return an error; it is retried later.
/// What a target lacks of one mail, as human-readable items (for example
/// relative paths).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Missing {
    /// What [`Target::store`] writes.
    pub writes: Vec<String>,
    /// What the target lacks but cannot name, so `store` leaves it out (for
    /// example a file of a mail of the oldest version whose name is not
    /// derivable).
    pub unmappable: Vec<String>,
}

impl Missing {
    /// Nothing to write and nothing unmappable.
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.unmappable.is_empty()
    }
}

#[async_trait]
pub trait Target: Send + Sync + 'static {
    /// Checks that the target is reachable and usable.
    async fn probe(&self) -> Result<(), TargetError>;

    /// Stores the parts of a mail (typically its attachments) that the
    /// target does not hold yet.
    async fn store(&self, mail: &Mail) -> Result<(), TargetError>;

    /// What the target lacks of this mail (see [`Missing`]); empty if the
    /// mail is complete. `None` if the target cannot tell: the reconcile
    /// worker then calls `store`, which must be idempotent.
    async fn missing(&self, _mail: &Mail) -> Result<Option<Missing>, TargetError> {
        Ok(None)
    }

    /// Housekeeping, called once per reconcile pass while the target is
    /// reachable (for example removing stale temporary files).
    async fn maintenance(&self) -> Result<(), TargetError> {
        Ok(())
    }
}

/// A trail: a plain directory of raw mails, one file per mail, written
/// before a mail is acknowledged. Trails are the source for refilling all
/// other targets; several trails replicate each other by file name.
#[async_trait]
pub trait Journal: Send + Sync + 'static {
    /// Checks that the trail is reachable and usable.
    async fn probe(&self) -> Result<(), TargetError>;

    /// Durably stores the raw mail under the name derived from its id.
    ///
    /// If that name exists already with the same content, nothing happens;
    /// with a different content nothing is overwritten and the result is
    /// [`TargetError::Conflict`]. On a conflict the service retries the
    /// acceptance with a new id.
    async fn append(&self, mail: &Mail) -> Result<(), TargetError>;

    /// Ids of all mails in the trail (including ids of the oldest
    /// version).
    async fn list(&self) -> Result<BTreeSet<MailId>, TargetError>;

    /// Reads the raw message.
    async fn read_raw(&self, id: MailId) -> Result<Vec<u8>, TargetError>;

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
    /// Whether this type is a trail. Trails take no `refill`.
    fn is_journal(&self) -> bool;

    /// Builds a target. `params` holds every key of the `[[target]]` entry
    /// except `name`, `type` and `refill`; unknown keys should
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
