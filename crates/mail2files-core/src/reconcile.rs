//! The reconcile worker: trails fill each other and refill all other
//! targets; shrinking targets are trimmed.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use jiff::Timestamp;
use tokio::{sync::watch, task::JoinSet};
use tracing::{debug, error, info, warn};

use crate::{
    config::{ReconcileConfig, RefillMode},
    engine::Engine,
    mail::{Mail, MailId},
    record::{MailRecord, Receipt, ReceiptSource},
    target::TargetError,
};

/// After this many consecutive failing mails a target is skipped for the
/// rest of the pass.
const MAX_CONSECUTIVE_FAILURES: usize = 5;

/// Outcome of one reconcile pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReconcileReport {
    /// Trails that could be listed.
    pub trails_available: usize,
    /// Distinct mails found across all trails.
    pub mails: usize,
    /// Mails copied from one trail to another.
    pub copied_between_trails: usize,
    /// Mails delivered to targets.
    pub delivered: usize,
    /// Mails found completely present in a target without a receipt.
    pub found: usize,
    /// Mails that failed to deliver (logged, retried in the next pass).
    pub failed_mails: usize,
    /// Mails whose files in a target were modified by someone else; left
    /// alone and counted as delivered.
    pub modified: usize,
    /// Mails removed by shrinking.
    pub removed: usize,
    /// Records written to align receipts.
    pub records_updated: usize,
    /// Copies of not accepted mails removed from trails.
    pub discarded: usize,
    /// Targets that failed during the pass.
    pub failed_targets: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Skip,
    RecordFound,
    Deliver,
}

/// Decides what to do with one mail for one target. `complete` is the
/// answer of `Target::contains` (only asked in mode `missing`).
///
/// Presence of *some* files never counts as delivered: without a receipt
/// the mail is stored again (stores are idempotent and complete partial
/// mails).
fn decide(mode: RefillMode, receipt: Option<&Receipt>, complete: Option<bool>) -> Action {
    if receipt.is_some_and(|r| r.removed_at.is_some()) {
        return Action::Skip;
    }
    match mode {
        RefillMode::None => Action::Skip,
        RefillMode::Undelivered => match receipt {
            Some(_) => Action::Skip,
            None => Action::Deliver,
        },
        RefillMode::Missing => {
            // Imported mails were stored under the naming of older versions,
            // which cannot be verified; their receipts are trusted.
            if receipt.is_some_and(|r| {
                matches!(r.source, ReceiptSource::Import | ReceiptSource::Modified)
            }) {
                return Action::Skip;
            }
            match (receipt, complete) {
                (_, Some(false)) => Action::Deliver,
                (None, Some(true)) => Action::RecordFound,
                (Some(_), _) => Action::Skip,
                (None, None) => Action::Deliver,
            }
        }
    }
}

struct Snapshot {
    holders: BTreeMap<MailId, Vec<usize>>,
    merged: BTreeMap<MailId, MailRecord>,
}

#[derive(Default)]
struct SinkOutcome {
    usable: bool,
    delivered: usize,
    found: usize,
    failed_mails: usize,
    modified: usize,
    failed: bool,
    fresh: BTreeMap<MailId, Receipt>,
}

impl Engine {
    async fn load_mail(&self, id: MailId, holders: &[usize]) -> Option<Mail> {
        for &index in holders {
            let journal = &self.journals[index];
            let raw = journal
                .call(move |j| async move { j.read_raw(id).await })
                .await;
            let record = journal
                .call(move |j| async move { j.read_record(id).await })
                .await;
            match (raw, record) {
                (Ok(raw), Ok(record)) => {
                    match tokio::task::spawn_blocking(move || Mail::from_record(record, raw)).await
                    {
                        Ok(mail) => return Some(mail),
                        Err(e) => {
                            error!(mail = %id, error = %e, "cannot prepare mail from trail");
                            return None;
                        }
                    }
                }
                (Err(e), _) | (_, Err(e)) => {
                    warn!(mail = %id, trail = %journal.name, error = %e, "cannot read mail from trail");
                }
            }
        }
        error!(mail = %id, "mail could not be read from any trail");
        None
    }

    /// Runs one complete reconcile pass.
    ///
    /// Receipts are written right after each delivery, so an aborted pass
    /// (watchdog, shutdown) loses no work. Targets are refilled
    /// concurrently; shrinking follows once all refills are done.
    pub async fn reconcile_once(self: &Arc<Self>) -> ReconcileReport {
        let started = tokio::time::Instant::now();
        let mut report = ReconcileReport::default();

        // 1. Which trails are there, and what do they hold?
        let mut live = Vec::new();
        let mut holders: BTreeMap<MailId, Vec<usize>> = BTreeMap::new();
        for (index, journal) in self.journals.iter().enumerate() {
            let probe = journal.call(|j| async move { j.probe().await }).await;
            journal.set_available(probe.is_ok());
            if let Err(e) = probe {
                warn!(trail = %journal.name, error = %e, "trail unavailable, skipped");
                report.failed_targets.push(journal.name.clone());
                continue;
            }
            match journal.call(|j| async move { j.list().await }).await {
                Ok(ids) => {
                    live.push(index);
                    for id in ids {
                        holders.entry(id).or_default().push(index);
                    }
                }
                Err(e) => {
                    warn!(trail = %journal.name, error = %e, "cannot list trail, skipped");
                    report.failed_targets.push(journal.name.clone());
                }
            }
        }
        if live.is_empty() {
            warn!("no trail available, reconcile skipped");
            return report;
        }

        // Copies of mails that were answered with 451 are removed, never
        // delivered. A tombstone is only forgotten when it is old enough
        // and no copy was left behind (see `Engine::prune_rejected`).
        let rejected: Vec<MailId> = holders
            .keys()
            .copied()
            .filter(|id| self.is_rejected(id))
            .collect();
        let mut still_present: BTreeSet<MailId> = BTreeSet::new();
        for id in rejected {
            for &index in &holders[&id] {
                let journal = &self.journals[index];
                match journal
                    .call(move |j| async move { j.discard(id).await })
                    .await
                {
                    Ok(()) => report.discarded += 1,
                    Err(e) => {
                        still_present.insert(id);
                        warn!(mail = %id, trail = %journal.name, error = %e, "cannot discard rejected mail")
                    }
                }
            }
            holders.remove(&id);
        }
        if live.len() == self.journals.len() {
            self.prune_rejected(&still_present);
        }
        // Mails whose acceptance is still being decided are left alone.
        holders.retain(|id, _| !self.is_accepting(id) && !self.is_rejected(id));
        for &index in &live {
            let journal = &self.journals[index];
            if let Err(e) = journal.call(|j| async move { j.maintenance().await }).await {
                debug!(trail = %journal.name, error = %e, "maintenance failed");
            }
        }
        report.trails_available = live.len();
        report.mails = holders.len();

        // 2. Trails fill each other.
        let mut broken: BTreeSet<usize> = BTreeSet::new();
        let ids: Vec<MailId> = holders.keys().copied().collect();
        for id in &ids {
            let missing: Vec<usize> = live
                .iter()
                .copied()
                .filter(|i| !holders[id].contains(i) && !broken.contains(i))
                .collect();
            if missing.is_empty() {
                continue;
            }
            let Some(mail) = self.load_mail(*id, &holders[id]).await else {
                continue;
            };
            let mail = Arc::new(mail);
            for index in missing {
                let journal = &self.journals[index];
                let copy = mail.clone();
                match journal
                    .call(move |j| async move { j.append(&copy).await })
                    .await
                {
                    Ok(()) => {
                        holders.get_mut(id).expect("known id").push(index);
                        report.copied_between_trails += 1;
                    }
                    Err(e @ TargetError::Conflict(_)) => {
                        error!(mail = %id, trail = %journal.name, error = %e, "trails disagree about this id; left as is");
                    }
                    Err(e) => {
                        warn!(trail = %journal.name, error = %e, "cannot copy into trail, skipped for this pass");
                        broken.insert(index);
                        report.failed_targets.push(journal.name.clone());
                    }
                }
            }
        }

        // 3. Merge the records of all trails.
        let mut merged: BTreeMap<MailId, MailRecord> = BTreeMap::new();
        let mut divergent: BTreeSet<MailId> = BTreeSet::new();
        for (id, hs) in &holders {
            let id = *id;
            let mut combined: Option<MailRecord> = None;
            for &index in hs {
                if broken.contains(&index) {
                    continue;
                }
                let journal = &self.journals[index];
                match journal
                    .call(move |j| async move { j.read_record(id).await })
                    .await
                {
                    Ok(record) => match &mut combined {
                        None => combined = Some(record),
                        Some(c) => {
                            if c.receipts != record.receipts {
                                divergent.insert(id);
                            }
                            c.merge_receipts(&record.receipts);
                        }
                    },
                    Err(e) => {
                        warn!(mail = %id, trail = %journal.name, error = %e, "cannot read record")
                    }
                }
            }
            if let Some(record) = combined {
                merged.insert(id, record);
            }
        }
        // Align diverging records first, so receipts are shared early.
        let empty = BTreeMap::new();
        for id in &divergent {
            report.records_updated += self.persist(*id, &empty).await;
        }

        // 4. Refill all targets concurrently.
        let snapshot = Arc::new(Snapshot { holders, merged });
        let mut set = JoinSet::new();
        for index in 0..self.sinks.len() {
            let engine = self.clone();
            let snapshot = snapshot.clone();
            set.spawn(async move { (index, engine.refill_sink(index, &snapshot, started).await) });
        }
        let mut outcomes: BTreeMap<usize, SinkOutcome> = BTreeMap::new();
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((index, outcome)) => {
                    outcomes.insert(index, outcome);
                }
                Err(e) => error!(error = %e, "refill task failed"),
            }
        }
        let mut fresh: BTreeMap<MailId, BTreeMap<String, Receipt>> = BTreeMap::new();
        for (index, outcome) in &outcomes {
            let name = &self.sinks[*index].slot.name;
            report.delivered += outcome.delivered;
            report.found += outcome.found;
            report.failed_mails += outcome.failed_mails;
            report.modified += outcome.modified;
            if outcome.failed {
                report.failed_targets.push(name.clone());
            }
            for (id, receipt) in &outcome.fresh {
                fresh
                    .entry(*id)
                    .or_default()
                    .insert(name.clone(), receipt.clone());
            }
        }

        // 5. Shrinking, independent of refill errors (only reachability
        // counts), after all refills so fresh deliveries count as safe.
        for (index, outcome) in &outcomes {
            if !outcome.usable {
                continue;
            }
            report.removed += self
                .shrink_sink(*index, &snapshot.merged, &fresh, &mut report.failed_targets)
                .await;
        }

        report.failed_targets.sort();
        report.failed_targets.dedup();
        report
    }

    async fn refill_sink(
        self: &Arc<Self>,
        index: usize,
        snapshot: &Snapshot,
        started: tokio::time::Instant,
    ) -> SinkOutcome {
        let sink = &self.sinks[index];
        let name = sink.slot.name.clone();
        let mut outcome = SinkOutcome::default();
        if sink.refill == RefillMode::None && sink.shrink.is_none() {
            return outcome;
        }
        let probe = sink.slot.call(|t| async move { t.probe().await }).await;
        sink.slot.set_available(probe.is_ok());
        if let Err(e) = probe {
            warn!(target = %name, error = %e, "target unavailable, skipped");
            outcome.failed = true;
            return outcome;
        }
        outcome.usable = true;
        if let Err(e) = sink
            .slot
            .call(|t| async move { t.maintenance().await })
            .await
        {
            debug!(target = %name, error = %e, "maintenance failed");
        }
        if sink.refill == RefillMode::None {
            return outcome;
        }
        let cutoff = sink.cutoff();
        let candidates: Vec<(&MailId, &MailRecord)> = snapshot
            .merged
            .iter()
            .filter(|(_, r)| !cutoff.is_some_and(|c| r.received < c))
            .filter(|(id, r)| {
                if r.parse_failed {
                    debug!(mail = %id, "unparsable mail, not delivered");
                }
                !r.parse_failed
            })
            .collect();

        // Phase 1: mails this target never confirmed, oldest first. They
        // must never wait behind an audit of delivered mails.
        let mut consecutive = 0usize;
        for (id, record) in candidates
            .iter()
            .filter(|(_, r)| !r.receipts.contains_key(&name))
        {
            let action = decide(sink.refill, None, None);
            if self
                .apply(
                    sink,
                    &name,
                    **id,
                    action,
                    snapshot,
                    &mut outcome,
                    &mut consecutive,
                )
                .await
                .is_break()
            {
                return outcome;
            }
            let _ = record;
        }

        // Phase 2 (mode `missing`): audit confirmed mails, newest first,
        // within half of the pass budget; the rest follows in later passes.
        if sink.refill != RefillMode::Missing {
            return outcome;
        }
        let budget = self.run_timeout / 2;
        for (id, record) in candidates.iter().rev() {
            let Some(receipt) = record.receipts.get(&name) else {
                continue;
            };
            if receipt.removed_at.is_some()
                || matches!(
                    receipt.source,
                    ReceiptSource::Import | ReceiptSource::Modified
                )
            {
                continue;
            }
            if started.elapsed() > budget {
                debug!(target = %name, "audit budget used up, continuing next pass");
                break;
            }
            let id = **id;
            let rec = (*record).clone();
            let complete = match sink
                .slot
                .call(move |t| async move { t.contains(&rec).await })
                .await
            {
                Ok(answer) => answer,
                Err(TargetError::Timeout) => {
                    warn!(target = %name, "target hangs, skipped for this pass");
                    outcome.failed = true;
                    return outcome;
                }
                Err(e) => {
                    warn!(mail = %id, target = %name, error = %e, "cannot check mail, skipped");
                    outcome.failed_mails += 1;
                    continue;
                }
            };
            let action = decide(sink.refill, Some(receipt), complete);
            if self
                .apply(
                    sink,
                    &name,
                    id,
                    action,
                    snapshot,
                    &mut outcome,
                    &mut consecutive,
                )
                .await
                .is_break()
            {
                break;
            }
        }
        outcome
    }

    /// Carries out one decision. `Break` stops the target for this pass.
    #[allow(clippy::too_many_arguments)]
    async fn apply(
        &self,
        sink: &crate::engine::SinkSlot,
        name: &str,
        id: MailId,
        action: Action,
        snapshot: &Snapshot,
        outcome: &mut SinkOutcome,
        consecutive: &mut usize,
    ) -> std::ops::ControlFlow<()> {
        use std::ops::ControlFlow;
        match action {
            Action::Skip => ControlFlow::Continue(()),
            Action::RecordFound => {
                let receipt = Receipt::now(ReceiptSource::Found);
                self.persist(id, &single(name, &receipt)).await;
                outcome.fresh.insert(id, receipt);
                outcome.found += 1;
                ControlFlow::Continue(())
            }
            Action::Deliver => {
                let Some(mail) = self.load_mail(id, &snapshot.holders[&id]).await else {
                    outcome.failed_mails += 1;
                    return ControlFlow::Continue(());
                };
                if mail.parse_failed() {
                    debug!(mail = %id, "unparsable mail, not delivered");
                    return ControlFlow::Continue(());
                }
                let mail = Arc::new(mail);
                match sink
                    .slot
                    .call(move |t| async move { t.store(&mail).await })
                    .await
                {
                    Ok(()) => {
                        debug!(mail = %id, target = %name, "refilled");
                        let receipt = Receipt::now(ReceiptSource::Refill);
                        self.persist(id, &single(name, &receipt)).await;
                        outcome.fresh.insert(id, receipt);
                        outcome.delivered += 1;
                        *consecutive = 0;
                        ControlFlow::Continue(())
                    }
                    Err(TargetError::Conflict(e)) => {
                        // Edited by a user (or someone else's file): left
                        // alone, counts as delivered, never as failure.
                        info!(mail = %id, target = %name, detail = %e, "target holds modified content; left as is");
                        let receipt = Receipt::now(ReceiptSource::Modified);
                        self.persist(id, &single(name, &receipt)).await;
                        outcome.fresh.insert(id, receipt);
                        outcome.modified += 1;
                        ControlFlow::Continue(())
                    }
                    Err(TargetError::Timeout) => {
                        warn!(mail = %id, target = %name, "target hangs, skipped for this pass");
                        outcome.failed = true;
                        ControlFlow::Break(())
                    }
                    Err(e) => {
                        warn!(mail = %id, target = %name, error = %e, "refill failed for this mail, continuing");
                        outcome.failed_mails += 1;
                        *consecutive += 1;
                        if *consecutive >= MAX_CONSECUTIVE_FAILURES {
                            warn!(target = %name, "too many failures in a row, skipped for this pass");
                            outcome.failed = true;
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    }
                }
            }
        }
    }

    async fn shrink_sink(
        &self,
        index: usize,
        merged: &BTreeMap<MailId, MailRecord>,
        fresh: &BTreeMap<MailId, BTreeMap<String, Receipt>>,
        failed_targets: &mut Vec<String>,
    ) -> usize {
        let sink = &self.sinks[index];
        let Some(policy) = sink.shrink else { return 0 };
        let name = sink.slot.name.clone();
        let non_shrinking: BTreeSet<&str> = self
            .sinks
            .iter()
            .filter(|s| s.shrink.is_none())
            .map(|s| s.slot.name.as_str())
            .collect();
        let usage = match sink.slot.call(|t| async move { t.usage().await }).await {
            Ok(usage) => usage,
            Err(e) => {
                warn!(target = %name, error = %e, "cannot measure target, not shrinking");
                failed_targets.push(name);
                return 0;
            }
        };
        let now = Timestamp::now();
        let mut total: u64 = usage.values().sum();
        let age_cutoff = policy.max_age.and_then(|age| {
            jiff::SignedDuration::try_from(age)
                .ok()
                .and_then(|d| now.checked_sub(d).ok())
        });
        let mut removed = 0;
        for (id, size) in &usage {
            let received = merged.get(id).map(|r| r.received).unwrap_or_else(|| {
                id.time()
                    .to_zoned_datetime(jiff::tz::TimeZone::system())
                    .map(|z| z.timestamp())
                    .unwrap_or(now)
            });
            let too_big = policy.max_size.is_some_and(|max| total > max);
            let too_old = age_cutoff.is_some_and(|c| received < c);
            if !too_big && !too_old {
                break;
            }
            let confirmed = |other: &String, r: &Receipt| {
                other != &name && r.removed_at.is_none() && non_shrinking.contains(other.as_str())
            };
            let safe = merged.get(id).is_some_and(|record| {
                record.receipts.iter().any(|(o, r)| confirmed(o, r))
                    || fresh
                        .get(id)
                        .is_some_and(|f| f.iter().any(|(o, r)| confirmed(o, r)))
            });
            if !safe {
                debug!(mail = %id, target = %name, "not removed: not yet safe elsewhere");
                continue;
            }
            let id_copy = *id;
            match sink
                .slot
                .call(move |t| async move { t.remove(id_copy).await })
                .await
            {
                Ok(()) => {
                    total = total.saturating_sub(*size);
                    removed += 1;
                    let previous = merged.get(id).and_then(|r| r.receipts.get(&name));
                    let receipt = Receipt {
                        at: previous.map(|r| r.at).unwrap_or(now),
                        source: previous.map(|r| r.source).unwrap_or(ReceiptSource::Found),
                        removed_at: Some(now),
                    };
                    self.persist(*id, &single(&name, &receipt)).await;
                }
                Err(e) => {
                    warn!(mail = %id, target = %name, error = %e, "cannot remove, stop shrinking");
                    failed_targets.push(name.clone());
                    break;
                }
            }
        }
        removed
    }
}

fn single(name: &str, receipt: &Receipt) -> BTreeMap<String, Receipt> {
    let mut map = BTreeMap::new();
    map.insert(name.to_string(), receipt.clone());
    map
}

/// Background loop: runs a pass on request, at the interval and at start.
pub(crate) async fn run_worker(
    engine: Arc<Engine>,
    config: ReconcileConfig,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(config.interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    if config.on_startup {
        engine.request_reconcile();
    }
    loop {
        tokio::select! {
            _ = engine.wake.notified() => {}
            _ = ticker.tick() => {}
            _ = shutdown.changed() => break,
        }
        match tokio::time::timeout(config.run_timeout, engine.reconcile_once()).await {
            Ok(report) => {
                if report.delivered + report.copied_between_trails + report.removed + report.found
                    > 0
                    || !report.failed_targets.is_empty()
                {
                    info!(?report, "reconcile pass finished");
                } else {
                    debug!(?report, "reconcile pass finished");
                }
            }
            Err(_) => {
                warn!("reconcile pass exceeded run_timeout, aborted and re-queued");
                tokio::select! {
                    _ = tokio::time::sleep(config.probe_interval) => engine.request_reconcile(),
                    _ = shutdown.changed() => break,
                }
            }
        }
    }
}

/// Background loop: probes all targets and triggers a pass when one comes
/// back.
pub(crate) async fn run_prober(
    engine: Arc<Engine>,
    config: ReconcileConfig,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(config.probe_interval) => {}
            _ = shutdown.changed() => break,
        }
        if engine.probe_all().await {
            engine.request_reconcile();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(source: ReceiptSource, removed: bool) -> Receipt {
        Receipt {
            at: Timestamp::now(),
            source,
            removed_at: removed.then(Timestamp::now),
        }
    }

    #[test]
    #[allow(non_upper_case_globals)]
    fn decision_table() {
        use Action::*;
        const Undelivered: RefillMode = RefillMode::Undelivered;
        const Missing: RefillMode = RefillMode::Missing;
        let r = receipt(ReceiptSource::Intake, false);
        let gone = receipt(ReceiptSource::Intake, true);
        let imported = receipt(ReceiptSource::Import, false);
        assert_eq!(decide(Undelivered, None, None), Deliver);
        assert_eq!(
            decide(Undelivered, None, Some(true)),
            Deliver,
            "no 'found' from presence"
        );
        assert_eq!(decide(Undelivered, Some(&r), None), Skip);
        assert_eq!(decide(Missing, Some(&r), Some(false)), Deliver);
        assert_eq!(decide(Missing, Some(&r), Some(true)), Skip);
        assert_eq!(decide(Missing, None, Some(true)), RecordFound);
        assert_eq!(decide(Missing, Some(&r), None), Skip);
        assert_eq!(decide(Missing, None, None), Deliver);
        assert_eq!(decide(Missing, Some(&gone), Some(false)), Skip);
        assert_eq!(decide(Missing, Some(&imported), Some(false)), Skip);
        let modified = receipt(ReceiptSource::Modified, false);
        assert_eq!(decide(Missing, Some(&modified), Some(false)), Skip);
        assert_eq!(decide(RefillMode::None, None, None), Skip);
    }
}
