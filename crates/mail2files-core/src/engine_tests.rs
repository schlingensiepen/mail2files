//! Behaviour tests for acceptance, delivery and reconcile, using in-memory
//! targets.

use std::time::Duration;

use crate::{
    mail::Envelope,
    reconcile::ReconcileOptions,
    service::{Service, build_from_toml},
    testutil::Fixture,
};

fn config(state: &std::path::Path, extra: &str, targets: &str) -> String {
    format!("[server]\nstate_dir = {state:?}\n{extra}\n[reconcile]\nop_timeout = \"2s\"\n{targets}")
}

fn raw(subject: &str) -> Vec<u8> {
    mail_builder::MessageBuilder::new()
        .from("scanner@example.org")
        .to("scans@example.org")
        .subject(subject)
        .text_body("scan")
        .attachment("application/pdf", "scan.pdf", &b"%PDF-1.4"[..])
        .write_to_vec()
        .unwrap()
}

fn env() -> Envelope {
    Envelope {
        peer: Some("127.0.0.1:1".into()),
        helo: Some("scanner".into()),
        mail_from: "scanner@example.org".into(),
        rcpt_to: vec!["scans@example.org".into()],
    }
}

async fn settle(service: &Service) {
    service.engine().wait_idle(Duration::from_secs(5)).await;
}

const TWO_TRAILS_ONE_SINK: &str = r#"
[[target]]
name = "trail-a"
type = "mem-trail"
[[target]]
name = "trail-b"
type = "mem-trail"
[[target]]
name = "scans"
type = "mem"
"#;

#[tokio::test]
async fn accept_writes_trails_then_delivers() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let a = service.engine().accept(env(), raw("one")).await.unwrap();
    let b = service.engine().accept(env(), raw("two")).await.unwrap();
    assert!(b > a);
    settle(&service).await;
    for trail in ["trail-a", "trail-b"] {
        let j = fx.journal(trail);
        assert_eq!(j.ids(), vec![a, b]);
        assert!(!j.raw(a).is_empty());
    }
    assert_eq!(fx.sink("scans").ids(), vec![a, b]);
}

#[tokio::test]
async fn too_few_trails_rejects_and_rolls_back() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(
        state.path(),
        "[acceptance]\nmin_trails = 2",
        TWO_TRAILS_ONE_SINK,
    );
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    fx.journal("trail-b").set_online(false);
    assert!(service.engine().accept(env(), raw("x")).await.is_err());
    settle(&service).await;
    // The rollback runs in the background.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fx.journal("trail-a").ids().is_empty(), "rolled back");
    assert!(fx.sink("scans").ids().is_empty(), "not delivered");
}

#[tokio::test]
async fn refills_target_that_was_offline() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let sink = fx.sink("scans");
    sink.set_online(false);
    let id = service.engine().accept(env(), raw("x")).await.unwrap();
    settle(&service).await;
    assert!(sink.ids().is_empty());

    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 0);
    assert_eq!(report.failed_targets, vec!["scans".to_string()]);

    sink.set_online(true);
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 1);
    assert_eq!(sink.ids(), vec![id]);
    let again = service.reconcile_now().await;
    assert_eq!(again.delivered, 0, "nothing left to do");
}

#[tokio::test]
async fn trails_fill_each_other() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let b = fx.journal("trail-b");
    b.set_online(false);
    let id = service.engine().accept(env(), raw("x")).await.unwrap();
    settle(&service).await;
    assert!(b.ids().is_empty());
    b.set_online(true);
    let report = service.reconcile_now().await;
    assert_eq!(report.copied_between_trails, 1);
    assert_eq!(b.ids(), vec![id]);
    assert_eq!(
        fx.sink("scans")
            .stores
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn ids_need_no_state_and_a_future_trail_mail_does_not_drag_them() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path(), "", TWO_TRAILS_ONE_SINK);
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    let a = service.engine().accept(env(), raw("a")).await.unwrap();
    settle(&service).await;
    drop(service);
    assert!(
        !state.path().join("counter").exists(),
        "no state file for ids"
    );

    // A mail in the trail from the future (clock set back since).
    let future = put(&fx.journal("trail-b"), "2099-01-01_00-00-00.000Z", "future");
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    let b = service.engine().accept(env(), raw("b")).await.unwrap();
    assert!(a < b && b < future, "new ids follow the clock");
}

#[tokio::test]
async fn build_rejects_invalid_target_setups() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cases = [
        "[[target]]\nname = \"s\"\ntype = \"mem\"\n",
        "[[target]]\nname = \"t\"\ntype = \"unknown\"\n",
        "[[target]]\nname = \"t\"\ntype = \"mem-trail\"\nrefill = \"missing\"\n",
        "[[target]]\nname = \"t\"\ntype = \"mem-trail\"\nbogus = 1\n",
    ];
    for targets in cases {
        let cfg = config(state.path(), "", targets);
        assert!(
            build_from_toml(&cfg, &fx.registry).await.is_err(),
            "{targets}"
        );
    }
    let cfg = config(
        state.path(),
        "[acceptance]\nmin_trails = 3",
        TWO_TRAILS_ONE_SINK,
    );
    let config = crate::Config::from_toml(&cfg).unwrap();
    assert!(Service::check(&config, &fx.registry).is_err());
}

#[tokio::test]
async fn slow_trail_does_not_delay_acknowledgement() {
    // M1: once min_trails succeeded the mail is acknowledged; a slow trail
    // finishes in the background.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let slow = fx.journal("trail-b");
    slow.append_delay_ms
        .store(1500, std::sync::atomic::Ordering::SeqCst);
    let started = std::time::Instant::now();
    let id = service.engine().accept(env(), raw("x")).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(1000),
        "{:?}",
        started.elapsed()
    );
    tokio::time::sleep(Duration::from_millis(1700)).await;
    assert_eq!(
        slow.ids(),
        vec![id],
        "slow trail completed in the background"
    );
}

#[tokio::test]
async fn failing_mail_does_not_block_other_refills() {
    // M2: a permanently failing mail is skipped; the rest is delivered.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let archive = fx.sink("archive");
    let targets = r#"
[[target]]
name = "trail"
type = "mem-trail"
[[target]]
name = "share"
type = "mem"
[[target]]
name = "archive"
type = "mem"
"#;
    let service = build_from_toml(&config(state.path(), "", targets), &fx.registry)
        .await
        .unwrap();
    archive.set_online(false);
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            service
                .engine()
                .accept(env(), raw(&format!("m{i}")))
                .await
                .unwrap(),
        );
    }
    settle(&service).await;
    archive.set_online(true);
    archive.failing.lock().unwrap().insert(ids[0]);
    let report = service.reconcile_now().await;
    assert_eq!(report.failed_mails, 1);
    assert_eq!(report.delivered, 2);
    assert_eq!(archive.ids(), ids[1..].to_vec());
    assert_eq!(
        fx.sink("share").ids(),
        ids,
        "the other target got everything"
    );
}

#[tokio::test]
async fn same_instant_after_restart_with_other_trail_gives_another_name() {
    // Only trail A was reachable when the last mail came in; after a
    // restart with the clock set back only trail B is, and the new mail
    // gets exactly the same instant. The content hash keeps the names
    // apart; once A is back, both trails hold both mails.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = cfg_with(state.path(), "min_trails = 1", "", TWO_TRAILS_ONE_SINK);
    let instant: crate::MailId = "2030-01-02_10-20-30.042Z".parse().unwrap();
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    fx.journal("trail-b").set_online(false);
    service.engine().set_next_id(instant);
    let first = service.engine().accept(env(), raw("first")).await.unwrap();
    settle(&service).await;
    drop(service);

    fx.journal("trail-b").set_online(true);
    fx.journal("trail-a").set_online(false);
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    service.engine().set_next_id(instant);
    let second = service.engine().accept(env(), raw("second")).await.unwrap();
    settle(&service).await;
    assert_eq!(first.timestamp(), second.timestamp());
    assert_ne!(first, second, "different content, different hash");

    fx.journal("trail-a").set_online(true);
    let report = service.reconcile_now().await;
    assert_eq!(report.copied_between_trails, 2, "{report:?}");
    let mut both = vec![first, second];
    both.sort();
    for trail in ["trail-a", "trail-b"] {
        assert_eq!(fx.journal(trail).ids(), both);
    }
}

#[tokio::test]
async fn rejected_mail_is_removed_everywhere_and_never_delivered() {
    // M5: a 451 removes copies also from trails whose write was abandoned
    // and completed late; the reconcile worker never delivers it.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = format!(
        "[server]\nstate_dir = {:?}\n[acceptance]\nmin_trails = 2\n[reconcile]\nop_timeout = \"200ms\"\n{}",
        state.path(),
        TWO_TRAILS_ONE_SINK
    )
    .replace("\"200ms\"", "\"1s\"");
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    let late = fx.journal("trail-b");
    late.append_delay_ms
        .store(1300, std::sync::atomic::Ordering::SeqCst);
    assert!(service.engine().accept(env(), raw("x")).await.is_err());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 0);
    assert!(fx.sink("scans").ids().is_empty());
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(fx.journal("trail-a").ids().is_empty());
    assert!(late.ids().is_empty(), "late copy discarded");
}

#[tokio::test]
async fn id_conflict_is_retried_with_a_new_id() {
    // M8: an existing different mail with the same id is never overwritten.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let first = service.engine().accept(env(), raw("first")).await.unwrap();
    settle(&service).await;
    // The next id would repeat `first`.
    service.engine().set_next_id(first);
    let second = service.engine().accept(env(), raw("second")).await.unwrap();
    assert_ne!(second, first);
    let trail = fx.journal("trail-a");
    let stored = trail.mails.lock().unwrap()[&first].clone();
    assert!(
        String::from_utf8_lossy(&stored).contains("first"),
        "not overwritten"
    );
}

fn cfg_with(state: &std::path::Path, acceptance: &str, reconcile: &str, targets: &str) -> String {
    format!(
        "[server]\nstate_dir = {state:?}\n[acceptance]\n{acceptance}\n[reconcile]\n{reconcile}\n{targets}"
    )
}

#[tokio::test]
async fn hung_trail_late_write_does_not_resurrect_rejected_mail() {
    // N1 (reviewer reproduction): the tombstone outlives the late write.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = cfg_with(
        state.path(),
        "min_trails = 2",
        "op_timeout = \"1s\"",
        TWO_TRAILS_ONE_SINK,
    );
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    let late = fx.journal("trail-b");
    late.append_delay_ms
        .store(4000, std::sync::atomic::Ordering::SeqCst);
    assert!(service.engine().accept(env(), raw("x")).await.is_err());
    service.reconcile_now().await;
    tokio::time::sleep(Duration::from_millis(4500)).await;
    let report = service.reconcile_now().await;
    assert!(
        fx.sink("scans").ids().is_empty(),
        "rejected mail was delivered"
    );
    assert!(late.ids().is_empty(), "late copy discarded");
    assert_eq!(report.delivered, 0);
    assert_eq!(service.engine().rejected_ids().len(), 1, "tombstone kept");
}

#[tokio::test]
async fn tombstone_is_kept_while_discard_fails_and_pruned_only_when_old() {
    // N1: a failing discard keeps the tombstone even when it is old.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = cfg_with(
        state.path(),
        "min_trails = 2",
        "op_timeout = \"1s\"",
        TWO_TRAILS_ONE_SINK,
    );
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    let late = fx.journal("trail-b");
    late.append_delay_ms
        .store(1500, std::sync::atomic::Ordering::SeqCst);
    late.discard_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(service.engine().accept(env(), raw("x")).await.is_err());
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(late.ids().len(), 1, "late copy could not be discarded");

    service
        .engine()
        .age_tombstones(Duration::from_secs(3 * 86_400));
    for _ in 0..2 {
        let report = service.reconcile_now().await;
        assert_eq!(report.delivered, 0);
    }
    assert!(fx.sink("scans").ids().is_empty());
    assert_eq!(
        service.engine().rejected_ids().len(),
        1,
        "kept: copy still present"
    );

    late.discard_fails
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let report = service.reconcile_now().await;
    assert_eq!(report.discarded, 1);
    assert!(late.ids().is_empty());
    service.reconcile_now().await;
    assert!(
        service.engine().rejected_ids().is_empty(),
        "old and gone: pruned"
    );

    // A young tombstone without copies is kept.
    late.append_delay_ms
        .store(0, std::sync::atomic::Ordering::SeqCst);
    fx.journal("trail-a").set_online(false);
    assert!(service.engine().accept(env(), raw("y")).await.is_err());
    fx.journal("trail-a").set_online(true);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    service.reconcile_now().await;
    assert_eq!(
        service.engine().rejected_ids().len(),
        1,
        "young tombstone kept"
    );
}

#[tokio::test]
async fn reconcile_leaves_undecided_mails_alone() {
    // N2: while trail B is still writing, a reconcile pass must neither
    // deliver nor copy the mail.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = cfg_with(
        state.path(),
        "min_trails = 2",
        "op_timeout = \"5s\"",
        TWO_TRAILS_ONE_SINK,
    );
    let service = std::sync::Arc::new(build_from_toml(&cfg, &fx.registry).await.unwrap());
    let slow = fx.journal("trail-b");
    slow.append_delay_ms
        .store(1500, std::sync::atomic::Ordering::SeqCst);
    let svc = service.clone();
    let pending = tokio::spawn(async move { svc.engine().accept(env(), raw("x")).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fx.journal("trail-a").ids().len(), 1);
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 0);
    assert_eq!(report.copied_between_trails, 0);
    assert!(fx.sink("scans").ids().is_empty());
    pending.await.unwrap().unwrap();
    service.engine().wait_idle(Duration::from_secs(5)).await;
    assert_eq!(fx.sink("scans").stores(), 1, "delivered exactly once");
}

#[tokio::test]
async fn stray_copy_after_id_conflict_is_removed() {
    // N3: a slow trail finishing the write of the conflicting id later must
    // not keep a copy of our mail under the other mail's id.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = cfg_with(
        state.path(),
        "min_trails = 1",
        "op_timeout = \"1s\"",
        TWO_TRAILS_ONE_SINK,
    );
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    let b = fx.journal("trail-b");
    b.set_online(false);
    let other = service.engine().accept(env(), raw("other")).await.unwrap();
    settle(&service).await;
    drop(service);
    // The next id repeats `other`.
    b.set_online(true);
    b.append_delay_ms
        .store(1500, std::sync::atomic::Ordering::SeqCst);
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    service.engine().set_next_id(other);
    let ours = service.engine().accept(env(), raw("ours")).await.unwrap();
    assert_ne!(ours, other);
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let stray = b.mails.lock().unwrap().get(&other).cloned();
    assert!(
        stray.is_none_or(|raw| !String::from_utf8_lossy(&raw).contains("ours")),
        "stray copy of our mail under the other id"
    );
    let a_raw = fx.journal("trail-a").mails.lock().unwrap()[&other].clone();
    assert!(
        String::from_utf8_lossy(&a_raw).contains("other"),
        "other mail untouched"
    );
}

#[tokio::test]
async fn unparsable_mail_is_kept_but_not_delivered() {
    // N7: a parser failure is recorded; no target gets an empty delivery.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let mut bad = crate::mail::TEST_PANIC_MARKER.to_vec();
    bad.extend_from_slice(b"\r\nSubject: x\r\n\r\nbody\r\n");
    let id = service.engine().accept(env(), bad).await.unwrap();
    settle(&service).await;
    assert_eq!(fx.journal("trail-a").ids(), vec![id], "kept in the trail");
    assert!(fx.sink("scans").ids().is_empty());
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 0);
    assert_eq!(report.unparsable, 1);
    assert!(fx.sink("scans").ids().is_empty());
}

#[tokio::test]
async fn tombstone_writes_are_serialized_and_complete() {
    // N9: concurrent tombstone updates all reach the file.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    for ms in 0..50u16 {
        let id: crate::MailId = format!("2030-01-02_10-00-00.{ms:03}Z").parse().unwrap();
        service.engine().mark_rejected(id);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let bytes = std::fs::read(state.path().join("rejected.json")).unwrap();
    let stored: std::collections::BTreeMap<crate::MailId, jiff::Timestamp> =
        serde_json::from_slice(&bytes).unwrap();
    assert_eq!(stored.len(), 50);
}

#[tokio::test]
async fn files_removed_from_a_target_are_restored_within_the_window() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let id = service.engine().accept(env(), raw("x")).await.unwrap();
    settle(&service).await;
    let sink = fx.sink("scans");
    let report = service.reconcile_now().await;
    assert_eq!(
        (report.checked, report.complete, report.delivered),
        (1, 1, 0)
    );
    sink.delete(id);
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 1);
    assert_eq!(sink.ids(), vec![id]);
}

/// Puts a mail into a trail as the service would: the id gets the hash.
fn put(journal: &crate::testutil::MemJournal, id: &str, subject: &str) -> crate::mail::MailId {
    let raw = raw(subject);
    let id = id
        .parse::<crate::mail::MailId>()
        .unwrap()
        .with_hash(crate::mail::short_hash(&raw));
    journal.mails.lock().unwrap().insert(id, raw);
    id
}

#[tokio::test]
async fn only_the_window_is_checked_unless_all_is_asked_for() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    // Old mails, outside the window.
    let old = put(&fx.journal("trail-a"), "2020-01-01_10-00-00.001Z", "old");
    let legacy = put(&fx.journal("trail-a"), "2020-01-01_10-00-01.000Z", "legacy");
    let report = service.reconcile_now().await;
    assert_eq!(report.mails, 2);
    assert_eq!(
        report.copied_between_trails, 2,
        "trails are always complete"
    );
    assert_eq!(report.checked, 0);
    assert!(fx.sink("scans").ids().is_empty());
    let report = service
        .reconcile(ReconcileOptions {
            window: None,
            dry_run: false,
        })
        .await;
    assert_eq!((report.checked, report.delivered), (2, 2));
    assert_eq!(fx.sink("scans").ids(), vec![old, legacy]);
    assert_eq!(fx.journal("trail-b").ids(), vec![old, legacy]);
}

#[tokio::test]
async fn dry_run_lists_writes_and_changes_nothing() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let sink = fx.sink("scans");
    let delivered = service.engine().accept(env(), raw("a")).await.unwrap();
    settle(&service).await;
    let old = put(&fx.journal("trail-a"), "2020-01-01_10-00-00.001Z", "old");
    let all_dry = ReconcileOptions {
        window: None,
        dry_run: true,
    };
    let report = service.reconcile(all_dry).await;
    assert_eq!(report.copied_between_trails, 1);
    assert_eq!(report.delivered, 1);
    assert_eq!(report.complete, 1);
    let writes: Vec<(String, String)> = report
        .writes
        .iter()
        .map(|w| (w.target.clone(), w.mail.to_string()))
        .collect();
    assert_eq!(
        writes,
        vec![
            ("trail-b".to_string(), old.to_string()),
            ("scans".to_string(), old.to_string()),
        ]
    );
    assert_eq!(
        fx.journal("trail-b").ids(),
        vec![delivered],
        "no trail copy"
    );
    assert_eq!(sink.ids(), vec![delivered], "no store");
    assert_eq!(sink.stores(), 1);
    // The same pass for real does exactly what the dry run listed.
    let report = service
        .reconcile(ReconcileOptions {
            window: None,
            dry_run: false,
        })
        .await;
    let real: Vec<(String, String)> = report
        .writes
        .iter()
        .map(|w| (w.target.clone(), w.mail.to_string()))
        .collect();
    assert_eq!(real, writes);
    let report = service.reconcile(all_dry).await;
    assert!(report.writes.is_empty(), "{:?}", report.writes);
}

#[tokio::test]
async fn state_directory_is_locked_by_one_process() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let held = service.lock().unwrap();
    let err = service.lock().unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    drop(held);
    assert!(service.lock().is_ok());
}

#[tokio::test]
async fn the_longest_trail_copy_is_the_source() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    // The first trail holds an empty copy (an earlier failed write).
    let id = put(&fx.journal("trail-b"), "2020-01-01_10-00-00.001Z", "full");
    fx.journal("trail-a")
        .mails
        .lock()
        .unwrap()
        .insert(id, Vec::new());
    let report = service
        .reconcile(ReconcileOptions {
            window: None,
            dry_run: false,
        })
        .await;
    assert_eq!(
        (report.checked, report.delivered, report.unparsable),
        (1, 1, 0)
    );
    assert_eq!(
        fx.sink("scans").stored_raw.lock().unwrap()[&id],
        fx.journal("trail-b").raw(id),
        "delivered from the complete copy"
    );
}

#[tokio::test]
async fn only_a_copy_matching_the_hash_is_delivered() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let good = raw("good");
    let id: crate::MailId = format!(
        "2020-01-01_10-00-00.001Z_{:08x}",
        crate::mail::short_hash(&good)
    )
    .parse()
    .unwrap();
    // Trail A holds a cut-off copy, trail B the good one.
    fx.journal("trail-a")
        .mails
        .lock()
        .unwrap()
        .insert(id, good[..40].to_vec());
    fx.journal("trail-b")
        .mails
        .lock()
        .unwrap()
        .insert(id, good.clone());
    let all = ReconcileOptions {
        window: None,
        dry_run: false,
    };
    let report = service.reconcile(all).await;
    assert_eq!(
        (report.delivered, report.damaged_trail_copies.len()),
        (1, 1)
    );
    assert_eq!(fx.sink("scans").stored_raw.lock().unwrap()[&id], good);
    assert_eq!(
        fx.journal("trail-a").raw(id),
        good,
        "incomplete copy replaced"
    );

    // A copy that is not a beginning of the mail is never used nor touched.
    let other = raw("other");
    let id2: crate::MailId = format!(
        "2020-01-01_10-00-00.002Z_{:08x}",
        crate::mail::short_hash(&other)
    )
    .parse()
    .unwrap();
    fx.journal("trail-a")
        .mails
        .lock()
        .unwrap()
        .insert(id2, raw("forged"));
    let report = service.reconcile(all).await;
    assert_eq!(report.damaged_trail_copies.len(), 1);
    assert!(!fx.sink("scans").ids().contains(&id2), "not delivered");
    assert!(!fx.journal("trail-b").ids().contains(&id2), "not copied");
}
