//! The reconcile worker: trails fill each other by file name, and every
//! other target gets what it lacks of the mails in the trails.
//!
//! There is no stored delivery state. Whether a target holds a mail is
//! decided by looking at the target itself ([`crate::Target::missing`]).
//! Regular passes check the mails of the configured window; a pass over
//! all mails, and a dry run that only reports, are available on demand.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::{
    config::ReconcileConfig,
    engine::Engine,
    mail::{Mail, MailId, short_hash},
    target::TargetError,
};

/// After this many consecutive failing mails a target is skipped for the
/// rest of the pass.
const MAX_CONSECUTIVE_FAILURES: usize = 5;

/// What a pass covers and whether it writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileOptions {
    /// Only mails of this age or younger are checked against the targets;
    /// `None` checks every mail. Trails always fill each other completely.
    pub window: Option<Duration>,
    /// Only report what would be written; change nothing.
    pub dry_run: bool,
}

/// One write a pass did, or would do in a dry run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedWrite {
    /// Target (or trail) name.
    pub target: String,
    /// The mail.
    pub mail: MailId,
    /// What is written, for example a relative path.
    pub item: String,
}

/// Outcome of one reconcile pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReconcileReport {
    /// Trails that could be listed.
    pub trails_available: usize,
    /// Distinct mails found across all trails.
    pub mails: usize,
    /// Mails inside the window, checked against the targets.
    pub checked: usize,
    /// Mails copied from one trail to another (or that would be).
    pub copied_between_trails: usize,
    /// Stores into targets (mail and target) that wrote something, or would.
    pub delivered: usize,
    /// Checks that found a mail complete in a target.
    pub complete: usize,
    /// Mails that could not be parsed; kept in the trails only.
    pub unparsable: usize,
    /// Failed deliveries (logged, retried in the next pass).
    pub failed_mails: usize,
    /// Copies of not accepted mails removed from trails.
    pub discarded: usize,
    /// Trail copies that do not match the content hash in their name
    /// (replaced if incomplete, otherwise left as they are and not used).
    pub damaged_trail_copies: BTreeSet<(MailId, String)>,
    /// Targets that failed during the pass.
    pub failed_targets: Vec<String>,
    /// The writes of this pass (in a dry run: the writes it would do).
    pub writes: Vec<PlannedWrite>,
    /// What targets lack but cannot name, so nothing is written (files of
    /// mails of the oldest version that no target holds under a known name).
    pub unmappable: Vec<PlannedWrite>,
}

struct SinkState {
    usable: bool,
    consecutive_failures: usize,
}

impl Engine {
    /// Reads a mail from the trails that hold it. A copy must match the
    /// content hash of its name; a damaged copy (empty, cut off, changed)
    /// is never used. An incomplete one (a strict beginning of the good
    /// copy) is replaced, others are reported and left as they are. Ids of
    /// the oldest version carry no hash: the longest copy is used.
    async fn load_mail(
        &self,
        id: MailId,
        holders: &[usize],
        dry: bool,
        report: &mut ReconcileReport,
    ) -> Option<Arc<Mail>> {
        let mut copies: Vec<(usize, Vec<u8>)> = Vec::new();
        for &index in holders {
            let journal = &self.journals[index];
            match journal
                .call(move |j| async move { j.read_raw(id).await })
                .await
            {
                Ok(raw) => copies.push((index, raw)),
                Err(e) => {
                    warn!(mail = %id, trail = %journal.name, error = %e, "cannot read mail from trail")
                }
            }
        }
        let checked = tokio::task::spawn_blocking(move || {
            let mut good: Option<Vec<u8>> = None;
            let mut bad: Vec<(usize, Vec<u8>)> = Vec::new();
            for (index, raw) in copies {
                match id.hash() {
                    Some(hash) if short_hash(&raw) == hash => {
                        good.get_or_insert(raw);
                    }
                    Some(_) => bad.push((index, raw)),
                    None => {
                        if good.as_ref().is_none_or(|g| raw.len() > g.len()) {
                            good = Some(raw);
                        }
                    }
                }
            }
            let mail = good.map(|raw| Mail::from_trail(id, raw));
            let bad: Vec<(usize, bool)> = bad
                .into_iter()
                .map(|(index, raw)| {
                    let incomplete = mail
                        .as_ref()
                        .is_some_and(|m| raw.len() < m.raw().len() && m.raw().starts_with(&raw));
                    (index, incomplete)
                })
                .collect();
            (mail, bad)
        })
        .await;
        let (mail, bad) = match checked {
            Ok(result) => result,
            Err(e) => {
                error!(mail = %id, error = %e, "cannot prepare mail from trail");
                return None;
            }
        };
        let mail = mail.map(Arc::new);
        for (index, incomplete) in bad {
            let journal = &self.journals[index];
            report
                .damaged_trail_copies
                .insert((id, journal.name.clone()));
            match (&mail, incomplete && !dry) {
                (Some(good), true) => {
                    let copy = good.clone();
                    match journal
                        .call(move |j| async move { j.append(&copy).await })
                        .await
                    {
                        Ok(()) => {
                            info!(mail = %id, trail = %journal.name, "replaced an incomplete trail copy")
                        }
                        Err(e) => {
                            warn!(mail = %id, trail = %journal.name, error = %e, "cannot replace an incomplete trail copy")
                        }
                    }
                }
                _ => error!(
                    mail = %id,
                    trail = %journal.name,
                    incomplete,
                    "trail copy does not match the hash in its name; not used"
                ),
            }
        }
        if mail.is_none() {
            error!(mail = %id, "no trail holds a good copy of this mail");
        }
        mail
    }

    /// Runs one complete reconcile pass with the given options.
    pub async fn reconcile_once(self: &Arc<Self>, options: ReconcileOptions) -> ReconcileReport {
        let dry = options.dry_run;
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
                if dry {
                    still_present.insert(id);
                    continue;
                }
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
        if !dry && live.len() == self.journals.len() {
            self.prune_rejected(&still_present);
        }
        // Mails whose acceptance is still being decided are left alone.
        holders.retain(|id, _| !self.is_accepting(id) && !self.is_rejected(id));
        if !dry {
            for &index in &live {
                let journal = &self.journals[index];
                if let Err(e) = journal.call(|j| async move { j.maintenance().await }).await {
                    debug!(trail = %journal.name, error = %e, "maintenance failed");
                }
            }
        }
        report.trails_available = live.len();
        report.mails = holders.len();

        // 2. Trails fill each other (by file name, completely).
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
            if dry {
                for index in missing {
                    report.copied_between_trails += 1;
                    report.writes.push(PlannedWrite {
                        target: self.journals[index].name.clone(),
                        mail: *id,
                        item: format!("trail copy of {id}"),
                    });
                }
                continue;
            }
            let Some(mail) = self.load_mail(*id, &holders[id], dry, &mut report).await else {
                continue;
            };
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
                        report.writes.push(PlannedWrite {
                            target: journal.name.clone(),
                            mail: *id,
                            item: format!("trail copy of {id}"),
                        });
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

        // 3. Every refilled target gets what it lacks, newest mails first
        //    (a pass cut short by `run_timeout` has then handled the most
        //    recent outage).
        let mut sinks: Vec<(usize, SinkState)> = Vec::new();
        for (index, sink) in self.sinks.iter().enumerate() {
            if !sink.refill {
                continue;
            }
            let probe = sink.slot.call(|t| async move { t.probe().await }).await;
            sink.slot.set_available(probe.is_ok());
            if let Err(e) = probe {
                warn!(target = %sink.slot.name, error = %e, "target unavailable, skipped");
                report.failed_targets.push(sink.slot.name.clone());
                continue;
            }
            if !dry
                && let Err(e) = sink
                    .slot
                    .call(|t| async move { t.maintenance().await })
                    .await
            {
                debug!(target = %sink.slot.name, error = %e, "maintenance failed");
            }
            sinks.push((
                index,
                SinkState {
                    usable: true,
                    consecutive_failures: 0,
                },
            ));
        }
        if sinks.is_empty() {
            return report;
        }

        let oldest = options.window.and_then(window_start);
        let in_window: Vec<MailId> = ids
            .iter()
            .rev()
            .copied()
            .filter(|id| holders.contains_key(id))
            .filter(|id| oldest.is_none_or(|start| id.timestamp() >= start))
            .collect();
        report.checked = in_window.len();

        for id in in_window {
            if sinks.iter().all(|(_, s)| !s.usable) {
                break;
            }
            let Some(mail) = self.load_mail(id, &holders[&id], dry, &mut report).await else {
                report.failed_mails += 1;
                continue;
            };
            if mail.parse_failed() {
                debug!(mail = %id, "mail could not be parsed; not delivered");
                report.unparsable += 1;
                continue;
            }
            for (index, state) in sinks.iter_mut() {
                if !state.usable {
                    continue;
                }
                let sink = &self.sinks[*index];
                let probe_mail = mail.clone();
                let missing = sink
                    .slot
                    .call(move |t| async move { t.missing(&probe_mail).await })
                    .await;
                let items = match missing {
                    Ok(Some(missing)) => {
                        let mapped_all = missing.unmappable.is_empty();
                        for item in missing.unmappable {
                            warn!(mail = %id, target = %sink.slot.name, item, "cannot map to a file name; not written");
                            report.unmappable.push(PlannedWrite {
                                target: sink.slot.name.clone(),
                                mail: id,
                                item,
                            });
                        }
                        if missing.writes.is_empty() {
                            if mapped_all {
                                report.complete += 1;
                            }
                            state.consecutive_failures = 0;
                            continue;
                        }
                        missing.writes
                    }
                    Ok(None) => vec!["(target cannot tell; store again)".to_string()],
                    Err(e) => {
                        warn!(mail = %id, target = %sink.slot.name, error = %e, "cannot check target");
                        fail(state, &sink.slot.name, &mut report);
                        continue;
                    }
                };
                if !dry {
                    let store_mail = mail.clone();
                    if let Err(e) = sink
                        .slot
                        .call(move |t| async move { t.store(&store_mail).await })
                        .await
                    {
                        warn!(mail = %id, target = %sink.slot.name, error = %e, "refill failed");
                        fail(state, &sink.slot.name, &mut report);
                        continue;
                    }
                    info!(mail = %id, target = %sink.slot.name, files = items.len(), "refilled");
                }
                state.consecutive_failures = 0;
                report.delivered += 1;
                for item in items {
                    report.writes.push(PlannedWrite {
                        target: sink.slot.name.clone(),
                        mail: id,
                        item,
                    });
                }
            }
        }
        report
    }
}

fn fail(state: &mut SinkState, name: &str, report: &mut ReconcileReport) {
    report.failed_mails += 1;
    state.consecutive_failures += 1;
    if state.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
        warn!(target = %name, "too many failures, target skipped for this pass");
        state.usable = false;
        report.failed_targets.push(name.to_string());
    }
}

/// The instant `window` ago.
fn window_start(window: Duration) -> Option<jiff::Timestamp> {
    let span = jiff::SignedDuration::try_from(window).ok()?;
    jiff::Timestamp::now().checked_sub(span).ok()
}

/// Background loop: runs a pass on request, at the interval and at start.
pub(crate) async fn run_worker(
    engine: Arc<Engine>,
    config: ReconcileConfig,
    mut shutdown: watch::Receiver<bool>,
) {
    let options = ReconcileOptions {
        window: config.window,
        dry_run: false,
    };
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
        match tokio::time::timeout(config.run_timeout, engine.reconcile_once(options)).await {
            Ok(report) => {
                if report.delivered + report.copied_between_trails > 0
                    || !report.failed_targets.is_empty()
                {
                    info!(
                        mails = report.mails,
                        checked = report.checked,
                        delivered = report.delivered,
                        copied_between_trails = report.copied_between_trails,
                        failed_mails = report.failed_mails,
                        failed_targets = ?report.failed_targets,
                        "reconcile pass finished"
                    );
                } else {
                    debug!(
                        mails = report.mails,
                        checked = report.checked,
                        complete = report.complete,
                        "reconcile pass finished"
                    );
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
