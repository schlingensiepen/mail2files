//! In-memory targets for tests.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;

use crate::{
    mail::{Mail, MailId},
    target::{Journal, Missing, Registry, Target, TargetError, TargetFactory, TargetInstance},
};

fn offline() -> TargetError {
    TargetError::Other("offline".into())
}

#[derive(Default)]
pub struct MemJournal {
    pub mails: Mutex<BTreeMap<MailId, Vec<u8>>>,
    pub offline: AtomicBool,
    /// Delay of `append` in milliseconds (simulates a slow mount).
    pub append_delay_ms: AtomicU64,
    /// `discard` fails.
    pub discard_fails: AtomicBool,
}

impl MemJournal {
    pub fn set_online(&self, online: bool) {
        self.offline.store(!online, Ordering::SeqCst);
    }
    fn check(&self) -> Result<(), TargetError> {
        if self.offline.load(Ordering::SeqCst) {
            Err(offline())
        } else {
            Ok(())
        }
    }
    pub fn ids(&self) -> Vec<MailId> {
        self.mails.lock().unwrap().keys().copied().collect()
    }
    pub fn raw(&self, id: MailId) -> Vec<u8> {
        self.mails.lock().unwrap()[&id].clone()
    }
}

#[async_trait]
impl Journal for MemJournal {
    async fn probe(&self) -> Result<(), TargetError> {
        self.check()
    }
    async fn append(&self, mail: &Mail) -> Result<(), TargetError> {
        self.check()?;
        let delay = self.append_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let mut mails = self.mails.lock().unwrap();
        match mails.get(&mail.id()) {
            // An incomplete copy is replaced, as by the trail target.
            Some(raw) if raw.len() < mail.raw().len() && mail.raw().starts_with(raw) => {
                mails.insert(mail.id(), mail.raw().to_vec());
                Ok(())
            }
            Some(raw) if raw.as_slice() != mail.raw() => {
                Err(TargetError::Conflict("different mail".into()))
            }
            Some(_) => Ok(()),
            None => {
                mails.insert(mail.id(), mail.raw().to_vec());
                Ok(())
            }
        }
    }
    async fn list(&self) -> Result<BTreeSet<MailId>, TargetError> {
        self.check()?;
        Ok(self.mails.lock().unwrap().keys().copied().collect())
    }
    async fn read_raw(&self, id: MailId) -> Result<Vec<u8>, TargetError> {
        self.check()?;
        self.mails
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or(TargetError::NotFound(id))
    }
    async fn discard(&self, id: MailId) -> Result<(), TargetError> {
        if self.discard_fails.load(Ordering::SeqCst) {
            return Err(TargetError::Other("permission denied".into()));
        }
        self.mails.lock().unwrap().remove(&id);
        Ok(())
    }
}

#[derive(Default)]
pub struct MemSink {
    pub present: Mutex<BTreeSet<MailId>>,
    /// Present, but some of its files are missing.
    pub partial: Mutex<BTreeSet<MailId>>,
    /// Mails whose store always fails.
    pub failing: Mutex<BTreeSet<MailId>>,
    pub missing_delay_ms: AtomicU64,
    pub stores: AtomicUsize,
    pub offline: AtomicBool,
    /// `missing` answers `None` (cannot tell).
    pub unlisted: AtomicBool,
    pub store_delay_ms: AtomicU64,
    /// Raw message of the last store per mail.
    pub stored_raw: Mutex<BTreeMap<MailId, Vec<u8>>>,
}

impl MemSink {
    pub fn set_online(&self, online: bool) {
        self.offline.store(!online, Ordering::SeqCst);
    }
    fn check(&self) -> Result<(), TargetError> {
        if self.offline.load(Ordering::SeqCst) {
            Err(offline())
        } else {
            Ok(())
        }
    }
    pub fn ids(&self) -> Vec<MailId> {
        self.present.lock().unwrap().iter().copied().collect()
    }
    pub fn delete(&self, id: MailId) {
        self.present.lock().unwrap().remove(&id);
    }
    pub fn stores(&self) -> usize {
        self.stores.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Target for MemSink {
    async fn probe(&self) -> Result<(), TargetError> {
        self.check()
    }
    async fn store(&self, mail: &Mail) -> Result<(), TargetError> {
        self.check()?;
        let delay = self.store_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if self.failing.lock().unwrap().contains(&mail.id()) {
            return Err(TargetError::Other("file name too long".into()));
        }
        self.stores.fetch_add(1, Ordering::SeqCst);
        self.stored_raw
            .lock()
            .unwrap()
            .insert(mail.id(), mail.raw().to_vec());
        self.present.lock().unwrap().insert(mail.id());
        self.partial.lock().unwrap().remove(&mail.id());
        Ok(())
    }
    async fn missing(&self, mail: &Mail) -> Result<Option<Missing>, TargetError> {
        self.check()?;
        let delay = self.missing_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if self.unlisted.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let id = mail.id();
        let present = self.present.lock().unwrap().contains(&id);
        let partial = self.partial.lock().unwrap().contains(&id);
        Ok(Some(if present && !partial {
            Missing::default()
        } else {
            Missing {
                writes: vec![format!("{id}")],
                unmappable: Vec::new(),
            }
        }))
    }
}

/// Factory handing out pre-created instances by target name.
#[derive(Default)]
pub struct MemFactory {
    journal: bool,
    journals: Mutex<BTreeMap<String, Arc<MemJournal>>>,
    sinks: Mutex<BTreeMap<String, Arc<MemSink>>>,
}

impl TargetFactory for MemFactory {
    fn is_journal(&self) -> bool {
        self.journal
    }
    fn create(&self, name: &str, params: toml::Table) -> Result<TargetInstance, String> {
        if let Some(key) = params.keys().next() {
            return Err(format!("unknown field `{key}`"));
        }
        if self.journal {
            let j = self
                .journals
                .lock()
                .unwrap()
                .entry(name.into())
                .or_default()
                .clone();
            Ok(TargetInstance::Journal(j))
        } else {
            let s = self
                .sinks
                .lock()
                .unwrap()
                .entry(name.into())
                .or_default()
                .clone();
            Ok(TargetInstance::Target(s))
        }
    }
}

/// A registry with `mem-trail` and `mem` types plus handles to the
/// instances, keyed by target name.
pub struct Fixture {
    pub registry: Registry,
    journals: Arc<MemFactory>,
    sinks: Arc<MemFactory>,
}

impl Fixture {
    pub fn new() -> Self {
        let journals = Arc::new(MemFactory {
            journal: true,
            ..Default::default()
        });
        let sinks = Arc::new(MemFactory::default());
        let mut registry = Registry::new();
        registry.register("mem-trail", journals.clone());
        registry.register("mem", sinks.clone());
        Fixture {
            registry,
            journals,
            sinks,
        }
    }
    pub fn journal(&self, name: &str) -> Arc<MemJournal> {
        self.journals
            .journals
            .lock()
            .unwrap()
            .entry(name.into())
            .or_default()
            .clone()
    }
    pub fn sink(&self, name: &str) -> Arc<MemSink> {
        self.sinks
            .sinks
            .lock()
            .unwrap()
            .entry(name.into())
            .or_default()
            .clone()
    }
}
