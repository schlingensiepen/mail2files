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
    record::MailRecord,
    target::{Journal, Registry, ShrinkPolicy, Target, TargetError, TargetFactory, TargetInstance},
};

fn offline() -> TargetError {
    TargetError::Other("offline".into())
}

#[derive(Default)]
pub struct MemJournal {
    pub mails: Mutex<BTreeMap<MailId, (Vec<u8>, MailRecord)>>,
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
    pub fn record(&self, id: MailId) -> MailRecord {
        self.mails.lock().unwrap()[&id].1.clone()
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
        match mails.get_mut(&mail.id()) {
            Some((raw, _)) if raw.as_slice() != mail.raw() => {
                return Err(TargetError::Conflict("different mail".into()));
            }
            Some((_, record)) => record.merge_receipts(&mail.record().receipts),
            None => {
                mails.insert(mail.id(), (mail.raw().to_vec(), mail.record().clone()));
            }
        }
        Ok(())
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
            .map(|(raw, _)| raw.clone())
            .ok_or(TargetError::NotFound(id))
    }
    async fn read_record(&self, id: MailId) -> Result<MailRecord, TargetError> {
        self.check()?;
        self.mails
            .lock()
            .unwrap()
            .get(&id)
            .map(|(_, r)| r.clone())
            .ok_or(TargetError::NotFound(id))
    }
    async fn write_record(&self, record: &MailRecord) -> Result<(), TargetError> {
        self.check()?;
        let mut mails = self.mails.lock().unwrap();
        let entry = mails
            .get_mut(&record.id)
            .ok_or(TargetError::NotFound(record.id))?;
        entry.1 = record.clone();
        Ok(())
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
    /// Mails whose files were edited by a user (store reports a conflict).
    pub edited: Mutex<BTreeSet<MailId>>,
    pub contains_delay_ms: AtomicU64,
    pub stores: AtomicUsize,
    pub offline: AtomicBool,
    /// `contains` answers `None` (cannot tell).
    pub unlisted: AtomicBool,
    pub store_delay_ms: AtomicU64,
    pub shrink: Option<ShrinkPolicy>,
    pub size_per_mail: u64,
}

impl MemSink {
    pub fn shrinking(max_size: u64, size_per_mail: u64) -> Self {
        MemSink {
            shrink: Some(ShrinkPolicy {
                max_size: Some(max_size),
                max_age: None,
            }),
            size_per_mail,
            ..Default::default()
        }
    }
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
    pub fn lose_some_files(&self, id: MailId) {
        self.partial.lock().unwrap().insert(id);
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
        if self.edited.lock().unwrap().contains(&mail.id()) {
            return Err(TargetError::Conflict("edited by a user".into()));
        }
        self.stores.fetch_add(1, Ordering::SeqCst);
        self.present.lock().unwrap().insert(mail.id());
        self.partial.lock().unwrap().remove(&mail.id());
        Ok(())
    }
    async fn contains(&self, record: &MailRecord) -> Result<Option<bool>, TargetError> {
        self.check()?;
        let delay = self.contains_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if self.unlisted.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let present = self.present.lock().unwrap().contains(&record.id);
        let partial = self.partial.lock().unwrap().contains(&record.id);
        Ok(Some(present && !partial))
    }
    fn shrink_policy(&self) -> Option<ShrinkPolicy> {
        self.shrink
    }
    async fn usage(&self) -> Result<BTreeMap<MailId, u64>, TargetError> {
        self.check()?;
        Ok(self
            .present
            .lock()
            .unwrap()
            .iter()
            .map(|id| (*id, self.size_per_mail))
            .collect())
    }
    async fn remove(&self, id: MailId) -> Result<(), TargetError> {
        self.check()?;
        self.present.lock().unwrap().remove(&id);
        Ok(())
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
    pub fn add_sink(&self, name: &str, sink: MemSink) -> Arc<MemSink> {
        let sink = Arc::new(sink);
        self.sinks
            .sinks
            .lock()
            .unwrap()
            .insert(name.into(), sink.clone());
        sink
    }
}
