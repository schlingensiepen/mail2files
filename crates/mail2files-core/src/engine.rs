//! Acceptance and delivery: trail first, then all other targets.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use jiff::Timestamp;
use tokio::{
    sync::{Notify, Semaphore},
    task::JoinSet,
    time::{Instant, timeout_at},
};
use tracing::{debug, error, info, warn};

use crate::{
    config::{Backfill, RefillMode},
    counter::SeqCounter,
    fsutil::write_atomic,
    mail::{Envelope, Mail, MailId},
    record::{MailRecord, Receipt, ReceiptSource},
    target::{Journal, ShrinkPolicy, Target, TargetError},
};

/// How often acceptance retries with a new id after an id conflict.
const MAX_ID_ATTEMPTS: usize = 5;

/// Minimum age of a tombstone (id of a mail answered with 451) before it
/// may be forgotten. A write to a hanging trail can complete much later
/// than its timeout; until the tombstone is gone, any such late copy is
/// discarded instead of delivered.
const TOMBSTONE_MIN_AGE: Duration = Duration::from_secs(24 * 3600);

/// A target together with its runtime guards: an operation timeout and a
/// bounded number of pending operations, so that a hanging target never
/// blocks the others.
pub(crate) struct Slot<T: ?Sized> {
    pub name: String,
    pub inner: Arc<T>,
    permits: Arc<Semaphore>,
    op_timeout: Duration,
    available: AtomicBool,
}

impl<T: ?Sized + Send + Sync + 'static> Slot<T> {
    pub fn new(name: String, inner: Arc<T>, op_timeout: Duration, max_pending: usize) -> Self {
        Slot {
            name,
            inner,
            permits: Arc::new(Semaphore::new(max_pending)),
            op_timeout,
            available: AtomicBool::new(true),
        }
    }

    /// Runs one operation with the timeout. The operation runs in its own
    /// task: on timeout it is abandoned but keeps its pending slot until it
    /// really finishes.
    pub async fn call<R, F, Fut>(&self, op: F) -> Result<R, TargetError>
    where
        F: FnOnce(Arc<T>) -> Fut,
        Fut: Future<Output = Result<R, TargetError>> + Send + 'static,
        R: Send + 'static,
    {
        let deadline = Instant::now() + self.op_timeout;
        let permit = match timeout_at(deadline, self.permits.clone().acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return Err(TargetError::Other("target closed".into())),
            Err(_) => {
                self.available.store(false, Ordering::Relaxed);
                return Err(TargetError::Timeout);
            }
        };
        let fut = op(self.inner.clone());
        let handle = tokio::spawn(async move {
            let result = fut.await;
            drop(permit);
            result
        });
        match timeout_at(deadline, handle).await {
            Ok(Ok(result)) => result,
            Ok(Err(join)) => Err(TargetError::Other(format!("operation failed: {join}"))),
            Err(_) => {
                self.available.store(false, Ordering::Relaxed);
                Err(TargetError::Timeout)
            }
        }
    }

    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::Relaxed)
    }

    /// Records the outcome of a probe; returns true if the target came back.
    pub fn set_available(&self, ok: bool) -> bool {
        let was = self.available.swap(ok, Ordering::Relaxed);
        ok && !was
    }
}

/// A non-trail target with its refill settings.
pub(crate) struct SinkSlot {
    pub slot: Slot<dyn Target>,
    pub refill: RefillMode,
    pub backfill: Backfill,
    pub first_seen: Timestamp,
    pub shrink: Option<ShrinkPolicy>,
}

impl SinkSlot {
    /// Mails received before this time are not refilled.
    pub fn cutoff(&self) -> Option<Timestamp> {
        match self.backfill {
            Backfill::All => None,
            Backfill::None => Some(self.first_seen),
            Backfill::Window(window) => Some(
                jiff::SignedDuration::try_from(window)
                    .ok()
                    .and_then(|d| self.first_seen.checked_sub(d).ok())
                    .unwrap_or(Timestamp::MIN),
            ),
        }
    }
}

/// Why a mail was not accepted. Always answered with a temporary SMTP
/// error, so the client may try again.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct AcceptError(pub String);

enum TrailWrite {
    Stored,
    Conflict,
    TooFew(usize),
}

/// Shared runtime state of the service.
pub struct Engine {
    pub(crate) journals: Vec<Arc<Slot<dyn Journal>>>,
    pub(crate) sinks: Vec<Arc<SinkSlot>>,
    counter: Arc<SeqCounter>,
    min_trails: usize,
    op_timeout: Duration,
    last_id: Mutex<Option<MailId>>,
    rejected: Arc<Mutex<BTreeMap<MailId, Timestamp>>>,
    rejected_path: PathBuf,
    rejected_writer: Arc<Mutex<()>>,
    /// Ids whose acceptance is not decided yet (or whose conflict cleanup
    /// is still running); the reconcile worker leaves them alone.
    accepting: Mutex<BTreeSet<MailId>>,
    pub(crate) run_timeout: Duration,
    record_lock: tokio::sync::Mutex<()>,
    pub(crate) wake: Notify,
    inflight: AtomicUsize,
    idle: Notify,
}

impl Engine {
    pub(crate) fn new(
        journals: Vec<Arc<Slot<dyn Journal>>>,
        sinks: Vec<Arc<SinkSlot>>,
        counter: SeqCounter,
        min_trails: usize,
        op_timeout: Duration,
        run_timeout: Duration,
        state_dir: PathBuf,
    ) -> Self {
        let rejected_path = state_dir.join("rejected.json");
        let rejected = std::fs::read(&rejected_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<BTreeMap<MailId, Timestamp>>(&b).ok())
            .unwrap_or_default();
        Engine {
            journals,
            sinks,
            counter: Arc::new(counter),
            min_trails,
            op_timeout,
            last_id: Mutex::new(None),
            rejected: Arc::new(Mutex::new(rejected)),
            rejected_path,
            rejected_writer: Arc::new(Mutex::new(())),
            accepting: Mutex::new(BTreeSet::new()),
            run_timeout,
            record_lock: tokio::sync::Mutex::new(()),
            wake: Notify::new(),
            inflight: AtomicUsize::new(0),
            idle: Notify::new(),
        }
    }

    /// Requests a reconcile pass; requests during a pass are coalesced into
    /// one follow-up pass.
    pub fn request_reconcile(&self) {
        self.wake.notify_one();
    }

    /// Allocates a new id. The counter file is written on a blocking thread
    /// under the operation timeout. Ids never go back in time, even if the
    /// clock does.
    pub(crate) async fn allocate_id(&self) -> Result<MailId, AcceptError> {
        let counter = self.counter.clone();
        let seq = tokio::time::timeout(
            self.op_timeout,
            tokio::task::spawn_blocking(move || counter.next()),
        )
        .await
        .map_err(|_| AcceptError("sequence counter timed out".into()))?
        .map_err(|e| AcceptError(format!("sequence counter failed: {e}")))?
        .map_err(|e| AcceptError(format!("cannot persist sequence counter: {e}")))?;
        let now = jiff::ZonedDateTime::now().datetime();
        let mut last = self.last_id.lock().unwrap_or_else(|e| e.into_inner());
        let time = match *last {
            Some(prev) if now < prev.time() => {
                warn!(previous = %prev, "clock moved backwards; keeping ids monotonic");
                prev.time()
            }
            _ => now,
        };
        let id = MailId::new(time, seq).map_err(AcceptError)?;
        *last = Some(id);
        Ok(id)
    }

    pub(crate) fn is_rejected(&self, id: &MailId) -> bool {
        self.rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(id)
    }

    pub(crate) fn is_accepting(&self, id: &MailId) -> bool {
        self.accepting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id)
    }

    fn set_accepting(&self, id: MailId, active: bool) {
        let mut set = self.accepting.lock().unwrap_or_else(|e| e.into_inner());
        if active {
            set.insert(id);
        } else {
            set.remove(&id);
        }
    }

    /// Tombstones that may be forgotten: old enough and without copies in
    /// any trail (`present` lists the ids still found).
    pub(crate) fn prune_rejected(&self, present: &BTreeSet<MailId>) {
        let min_age = TOMBSTONE_MIN_AGE.max(self.op_timeout * 4);
        let cutoff = jiff::SignedDuration::try_from(min_age)
            .ok()
            .and_then(|d| Timestamp::now().checked_sub(d).ok());
        let Some(cutoff) = cutoff else { return };
        let changed = {
            let mut map = self.rejected.lock().unwrap_or_else(|e| e.into_inner());
            let before = map.len();
            map.retain(|id, created| present.contains(id) || *created > cutoff);
            map.len() != before
        };
        if changed {
            self.save_rejected();
        }
    }

    pub(crate) fn mark_rejected(&self, id: MailId) {
        self.rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id)
            .or_insert_with(Timestamp::now);
        self.save_rejected();
    }

    /// Writes the tombstones. Writes are serialized and always take the
    /// current state, so a slow earlier write can never overwrite a newer
    /// one.
    fn save_rejected(&self) {
        let path = self.rejected_path.clone();
        let map = self.rejected.clone();
        let writer = self.rejected_writer.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = writer.lock().unwrap_or_else(|e| e.into_inner());
            let snapshot = map.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let json = serde_json::to_vec(&snapshot).unwrap_or_default();
            if let Err(e) = write_atomic(&path, &json, true) {
                warn!(error = %e, "cannot persist rejected mail ids");
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn rejected_ids(&self) -> BTreeMap<MailId, Timestamp> {
        self.rejected.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) fn age_tombstones(&self, by: Duration) {
        let by = jiff::SignedDuration::try_from(by).unwrap();
        for created in self.rejected.lock().unwrap().values_mut() {
            *created = created.checked_sub(by).unwrap();
        }
    }

    /// Accepts a mail: writes it into the trails and, as soon as
    /// `min_trails` succeeded, schedules delivery to all other targets.
    pub async fn accept(
        self: &Arc<Self>,
        envelope: Envelope,
        raw: Vec<u8>,
    ) -> Result<MailId, AcceptError> {
        let id = self.allocate_id().await?;
        let received = Timestamp::now();
        let mut mail = tokio::task::spawn_blocking(move || Mail::new(id, received, envelope, raw))
            .await
            .map(Arc::new)
            .map_err(|e| AcceptError(format!("cannot prepare mail: {e}")))?;

        let mut attempt = 1;
        loop {
            match self.write_trails(mail.clone()).await {
                TrailWrite::Stored => break,
                TrailWrite::Conflict if attempt < MAX_ID_ATTEMPTS => {
                    let new_id = self.allocate_id().await?;
                    warn!(old = %mail.id(), new = %new_id, "id already used by another mail, retrying");
                    mail = Arc::new(mail.with_id(new_id));
                    attempt += 1;
                }
                TrailWrite::Conflict => {
                    return Err(AcceptError("no free mail id found".into()));
                }
                TrailWrite::TooFew(count) => {
                    self.request_reconcile();
                    return Err(AcceptError(format!(
                        "only {count} of the required {} trails could store the mail",
                        self.min_trails
                    )));
                }
            }
        }
        info!(
            mail = %mail.id(),
            attachments = mail.attachments().len(),
            "mail accepted"
        );

        let accepted = mail.id();
        self.inflight.fetch_add(1, Ordering::SeqCst);
        let engine = self.clone();
        tokio::spawn(async move {
            engine.deliver(mail).await;
            if engine.inflight.fetch_sub(1, Ordering::SeqCst) == 1 {
                engine.idle.notify_waiters();
            }
        });
        Ok(accepted)
    }

    async fn write_trails(self: &Arc<Self>, mail: Arc<Mail>) -> TrailWrite {
        let id = mail.id();
        self.set_accepting(id, true);
        let outcome = self.write_trails_inner(mail).await;
        if !matches!(outcome, TrailWrite::Conflict) {
            // On a conflict the cleanup task releases the id.
            self.set_accepting(id, false);
        }
        outcome
    }

    async fn write_trails_inner(self: &Arc<Self>, mail: Arc<Mail>) -> TrailWrite {
        let id = mail.id();
        // Trails known to be unavailable are skipped (the reconcile worker
        // copies the mail there later) unless that leaves too few.
        let available: Vec<_> = self
            .journals
            .iter()
            .filter(|j| j.is_available())
            .cloned()
            .collect();
        let chosen = if available.len() >= self.min_trails {
            available
        } else {
            self.journals.clone()
        };
        let mut set = JoinSet::new();
        for journal in chosen {
            let mail = mail.clone();
            set.spawn(async move {
                let result = journal
                    .call(move |j| async move { j.append(&mail).await })
                    .await;
                (journal, result)
            });
        }
        let mut stored: Vec<Arc<Slot<dyn Journal>>> = Vec::new();
        let mut conflict = false;
        let mut conflicting: Vec<String> = Vec::new();
        while let Some(joined) = set.join_next().await {
            let Ok((journal, result)) = joined else {
                continue;
            };
            match result {
                Ok(()) => stored.push(journal),
                Err(TargetError::Conflict(e)) => {
                    warn!(mail = %id, trail = %journal.name, error = %e, "id conflict in trail");
                    conflicting.push(journal.name.clone());
                    conflict = true;
                    break;
                }
                Err(e) => {
                    warn!(mail = %id, trail = %journal.name, error = %e, "trail write failed")
                }
            }
            if stored.len() >= self.min_trails {
                break;
            }
        }

        if !conflict && stored.len() >= self.min_trails {
            // Acknowledge now; slower trails finish in the background.
            if !set.is_empty() {
                tokio::spawn(async move {
                    while let Some(joined) = set.join_next().await {
                        if let Ok((journal, Err(e))) = joined {
                            warn!(mail = %id, trail = %journal.name, error = %e, "trail write failed");
                        }
                    }
                });
            }
            return TrailWrite::Stored;
        }

        if conflict {
            // The id belongs to another mail. Our copies of it - including
            // writes still running or completing late after a timeout - are
            // removed wherever they hold *our* content; the other mail is
            // never touched. Until then the id stays blocked for reconcile.
            let engine = self.clone();
            let sha = mail.record().sha256.clone();
            let op_timeout = self.op_timeout;
            tokio::spawn(async move {
                while let Some(joined) = set.join_next().await {
                    if let Ok((journal, Err(TargetError::Conflict(_)))) = joined {
                        conflicting.push(journal.name.clone());
                    }
                }
                engine.discard_if_ours(id, &sha, &conflicting).await;
                tokio::time::sleep(op_timeout).await;
                engine.discard_if_ours(id, &sha, &conflicting).await;
                engine.set_accepting(id, false);
            });
            drop(stored);
            return TrailWrite::Conflict;
        }

        // Not accepted: remember the id, so the reconcile worker never
        // delivers it, and remove every copy - also from trails whose write
        // is still running or was abandoned after a timeout.
        let count = stored.len();
        warn!(mail = %id, trails = count, "mail not accepted: too few trails available");
        self.mark_rejected(id);
        let engine = self.clone();
        let op_timeout = self.op_timeout;
        tokio::spawn(async move {
            while set.join_next().await.is_some() {}
            engine.discard_everywhere(id).await;
            tokio::time::sleep(op_timeout).await;
            engine.discard_everywhere(id).await;
        });
        TrailWrite::TooFew(count)
    }

    /// Removes copies of `id` whose content has the SHA-256 `sha` from all
    /// trails except `skip`.
    async fn discard_if_ours(&self, id: MailId, sha: &str, skip: &[String]) {
        for journal in &self.journals {
            if skip.contains(&journal.name) {
                continue;
            }
            let raw = journal
                .call(move |j| async move { j.read_raw(id).await })
                .await;
            if let Ok(raw) = raw
                && crate::record::sha256_hex(&raw) == sha
                && let Err(e) = journal
                    .call(move |j| async move { j.discard(id).await })
                    .await
            {
                warn!(mail = %id, trail = %journal.name, error = %e, "cannot remove stray copy");
            }
        }
    }

    pub(crate) async fn discard_everywhere(&self, id: MailId) {
        for journal in &self.journals {
            if let Err(e) = journal
                .call(move |j| async move { j.discard(id).await })
                .await
            {
                debug!(mail = %id, trail = %journal.name, error = %e, "discard failed");
            }
        }
    }

    async fn deliver(&self, mail: Arc<Mail>) {
        let id = mail.id();
        if mail.parse_failed() {
            error!(mail = %id, "mail could not be parsed; kept in the trails, not delivered");
            return;
        }
        let mut set = JoinSet::new();
        for sink in &self.sinks {
            let sink = sink.clone();
            let mail = mail.clone();
            set.spawn(async move {
                let result = sink
                    .slot
                    .call(move |t| async move { t.store(&mail).await })
                    .await;
                (sink, result)
            });
        }
        let mut receipts = BTreeMap::new();
        let mut failed = false;
        while let Some(joined) = set.join_next().await {
            let Ok((sink, result)) = joined else {
                failed = true;
                continue;
            };
            match result {
                Ok(()) => {
                    debug!(mail = %id, target = %sink.slot.name, "delivered");
                    receipts.insert(sink.slot.name.clone(), Receipt::now(ReceiptSource::Intake));
                }
                Err(TargetError::Conflict(e)) => {
                    warn!(mail = %id, target = %sink.slot.name, error = %e, "target holds different content under this name; left as is");
                    receipts.insert(
                        sink.slot.name.clone(),
                        Receipt::now(ReceiptSource::Modified),
                    );
                }
                Err(e) => {
                    warn!(mail = %id, target = %sink.slot.name, error = %e, "delivery failed, will refill");
                    failed = true;
                }
            }
        }
        if !receipts.is_empty() {
            self.persist(id, &receipts).await;
        }
        if failed {
            self.request_reconcile();
        }
    }

    /// Waits until all scheduled deliveries finished or the timeout passed.
    pub async fn wait_idle(&self, limit: Duration) {
        let _ = tokio::time::timeout(limit, async {
            while self.inflight.load(Ordering::SeqCst) > 0 {
                let notified = self.idle.notified();
                if self.inflight.load(Ordering::SeqCst) == 0 {
                    break;
                }
                notified.await;
            }
        })
        .await;
    }

    /// Merges `extra` receipts into the record of `id` in every available
    /// trail that holds the mail, and aligns diverging records. Returns the
    /// number of records written.
    pub(crate) async fn persist(&self, id: MailId, extra: &BTreeMap<String, Receipt>) -> usize {
        let _guard = self.record_lock.lock().await;
        let mut records: Vec<(usize, MailRecord)> = Vec::new();
        for (index, journal) in self.journals.iter().enumerate() {
            if !journal.is_available() {
                continue;
            }
            match journal
                .call(move |j| async move { j.read_record(id).await })
                .await
            {
                Ok(record) => records.push((index, record)),
                Err(TargetError::NotFound(_)) => {}
                Err(e) => {
                    warn!(mail = %id, trail = %journal.name, error = %e, "cannot read record")
                }
            }
        }
        if records.is_empty() {
            return 0;
        }
        // A record rebuilt from the raw mail lacks envelope data; prefer an
        // original one as the base.
        let base = records
            .iter()
            .position(|(_, r)| !r.reconstructed)
            .unwrap_or(0);
        let mut merged = records[base].1.clone();
        for (_, record) in &records {
            merged.merge_receipts(&record.receipts);
        }
        merged.merge_receipts(extra);
        let mut written = 0;
        for (index, record) in records {
            if record == merged {
                continue;
            }
            let journal = &self.journals[index];
            let update = merged.clone();
            match journal
                .call(move |j| async move { j.write_record(&update).await })
                .await
            {
                Ok(()) => written += 1,
                Err(e) => {
                    error!(mail = %id, trail = %journal.name, error = %e, "cannot write record")
                }
            }
        }
        written
    }

    /// Probes every target; returns true if at least one came back.
    pub(crate) async fn probe_all(&self) -> bool {
        let mut back = false;
        for journal in &self.journals {
            let ok = journal.call(|j| async move { j.probe().await }).await;
            if let Err(e) = &ok {
                debug!(trail = %journal.name, error = %e, "trail unavailable");
            }
            if journal.set_available(ok.is_ok()) {
                info!(trail = %journal.name, "trail available again");
                back = true;
            }
        }
        for sink in &self.sinks {
            let ok = sink.slot.call(|t| async move { t.probe().await }).await;
            if let Err(e) = &ok {
                debug!(target = %sink.slot.name, error = %e, "target unavailable");
            }
            if sink.slot.set_available(ok.is_ok()) {
                info!(target = %sink.slot.name, "target available again");
                back = true;
            }
        }
        back
    }

    /// The sequence number the next mail gets.
    #[cfg(test)]
    pub fn next_seq(&self) -> u16 {
        self.counter.peek()
    }

    #[cfg(test)]
    pub(crate) fn set_last_id(&self, id: MailId) {
        *self.last_id.lock().unwrap() = Some(id);
    }
}
