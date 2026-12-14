//! Behaviour tests for acceptance, delivery and reconcile, using in-memory
//! targets.

use std::time::Duration;

use crate::{
    mail::Envelope,
    record::ReceiptSource,
    service::{Service, build_from_toml},
    testutil::{Fixture, MemSink},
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
async fn accept_writes_trails_then_delivers_with_receipts() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let a = service.engine().accept(env(), raw("one")).await.unwrap();
    let b = service.engine().accept(env(), raw("two")).await.unwrap();
    assert_eq!(b.seq(), (a.seq() + 1) % 10_000);
    settle(&service).await;
    for trail in ["trail-a", "trail-b"] {
        let j = fx.journal(trail);
        assert_eq!(j.ids(), vec![a, b]);
        let record = j.record(a);
        assert_eq!(record.receipts["scans"].source, ReceiptSource::Intake);
        assert_eq!(record.attachments[0].filename, "scan.pdf");
        assert_eq!(record.envelope.mail_from, "scanner@example.org");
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
    assert!(
        !fx.journal("trail-a")
            .record(id)
            .receipts
            .contains_key("scans")
    );

    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 0);
    assert_eq!(report.failed_targets, vec!["scans".to_string()]);

    sink.set_online(true);
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 1);
    assert_eq!(sink.ids(), vec![id]);
    for trail in ["trail-a", "trail-b"] {
        let r = fx.journal(trail).record(id);
        assert_eq!(r.receipts["scans"].source, ReceiptSource::Refill);
    }
    let again = service.reconcile_now().await;
    assert_eq!(again.delivered, 0, "nothing left to do");
}

#[tokio::test]
async fn trails_fill_each_other_and_merge_receipts() {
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
    assert!(b.record(id).receipts.contains_key("scans"));
    assert_eq!(
        fx.sink("scans")
            .stores
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn undelivered_does_not_restore_deleted_but_missing_does() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let targets = r#"
[[target]]
name = "trail"
type = "mem-trail"
[[target]]
name = "inbox"
type = "mem"
refill = "undelivered"
[[target]]
name = "mirror"
type = "mem"
refill = "missing"
"#;
    let service = build_from_toml(&config(state.path(), "", targets), &fx.registry)
        .await
        .unwrap();
    let id = service.engine().accept(env(), raw("x")).await.unwrap();
    settle(&service).await;
    fx.sink("inbox").delete(id);
    fx.sink("mirror").delete(id);
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 1);
    assert!(fx.sink("inbox").ids().is_empty(), "user deletion respected");
    assert_eq!(fx.sink("mirror").ids(), vec![id], "mirror restored");
}

#[tokio::test]
async fn lost_receipt_leads_to_idempotent_store_not_to_found() {
    // H1: presence of a mail in the target must not count as delivered;
    // without a receipt it is stored again (stores complete partial mails).
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let id = service.engine().accept(env(), raw("x")).await.unwrap();
    settle(&service).await;
    let sink = fx.sink("scans");
    sink.lose_some_files(id);
    for trail in ["trail-a", "trail-b"] {
        let j = fx.journal(trail);
        let mut mails = j.mails.lock().unwrap();
        mails.get_mut(&id).unwrap().1.receipts.clear();
    }
    let report = service.reconcile_now().await;
    assert_eq!(report.found, 0);
    assert_eq!(report.delivered, 1);
    assert_eq!(sink.stores(), 2);
    assert!(
        sink.partial.lock().unwrap().is_empty(),
        "partial mail completed"
    );
    assert_eq!(
        fx.journal("trail-a").record(id).receipts["scans"].source,
        ReceiptSource::Refill
    );
}

#[tokio::test]
async fn missing_mode_restores_partially_deleted_mails() {
    // H1: in mode `missing` a mail with only some files left is restored.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let targets = r#"
[[target]]
name = "trail"
type = "mem-trail"
[[target]]
name = "mirror"
type = "mem"
refill = "missing"
"#;
    let service = build_from_toml(&config(state.path(), "", targets), &fx.registry)
        .await
        .unwrap();
    let id = service.engine().accept(env(), raw("x")).await.unwrap();
    settle(&service).await;
    let mirror = fx.sink("mirror");
    mirror.lose_some_files(id);
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 1);
    assert_eq!(mirror.stores(), 2);
    let again = service.reconcile_now().await;
    assert_eq!(again.delivered, 0);
}

#[tokio::test]
async fn shrinking_waits_until_mail_is_safe_elsewhere() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let share = fx.add_sink("share", MemSink::shrinking(250, 100));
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
    for i in 0..4 {
        ids.push(
            service
                .engine()
                .accept(env(), raw(&format!("m{i}")))
                .await
                .unwrap(),
        );
    }
    settle(&service).await;
    assert_eq!(share.ids().len(), 4);

    let report = service.reconcile_now().await;
    assert_eq!(
        report.removed, 0,
        "archive has nothing yet, so nothing is removed"
    );
    assert_eq!(share.ids().len(), 4);

    archive.set_online(true);
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 4);
    assert_eq!(report.removed, 2, "400 bytes shrunk below 250");
    assert_eq!(share.ids(), ids[2..].to_vec(), "oldest removed first");
    let record = fx.journal("trail").record(ids[0]);
    assert!(record.receipts["share"].removed_at.is_some());

    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 0, "removed mails are not refilled");
    assert_eq!(report.removed, 0);
}

#[tokio::test]
async fn backfill_controls_how_far_new_targets_are_filled() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let first = r#"
[[target]]
name = "trail"
type = "mem-trail"
"#;
    let service = build_from_toml(&config(state.path(), "", first), &fx.registry)
        .await
        .unwrap();
    let id = service.engine().accept(env(), raw("old")).await.unwrap();
    settle(&service).await;
    drop(service);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let second = r#"
[[target]]
name = "trail"
type = "mem-trail"
[[target]]
name = "fresh"
type = "mem"
[[target]]
name = "window"
type = "mem"
backfill = "1d"
[[target]]
name = "full"
type = "mem"
backfill = "all"
"#;
    let service = build_from_toml(&config(state.path(), "", second), &fx.registry)
        .await
        .unwrap();
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 2);
    assert!(fx.sink("fresh").ids().is_empty());
    assert_eq!(fx.sink("window").ids(), vec![id]);
    assert_eq!(fx.sink("full").ids(), vec![id]);
}

#[tokio::test]
async fn counter_persists_and_reseeds_from_trails() {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path(), "", TWO_TRAILS_ONE_SINK);
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    let a = service.engine().accept(env(), raw("a")).await.unwrap();
    settle(&service).await;
    drop(service);

    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    let b = service.engine().accept(env(), raw("b")).await.unwrap();
    assert_eq!(b.seq(), a.seq() + 1);
    settle(&service).await;
    drop(service);

    std::fs::remove_file(state.path().join("counter")).unwrap();
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    assert_eq!(
        service.engine().next_seq(),
        b.seq() + 1,
        "seeded from newest trail id"
    );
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
async fn failing_mail_does_not_block_other_refills_or_shrinking() {
    // M2: a permanently failing mail is skipped; the rest is delivered and
    // shrinking still runs.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let share = fx.add_sink("share", MemSink::shrinking(150, 100));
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
    // The share holds 300 bytes (limit 150): ids[0] is not safe elsewhere
    // and stays, ids[1] and ids[2] are removed.
    assert_eq!(report.removed, 2);
    assert_eq!(share.ids(), vec![ids[0]]);
}

#[tokio::test]
async fn receipts_survive_an_aborted_pass_and_targets_run_concurrently() {
    // M3: receipts are written per delivery; a slow target does not starve
    // the others.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let targets = r#"
[[target]]
name = "trail"
type = "mem-trail"
[[target]]
name = "slow"
type = "mem"
[[target]]
name = "fast"
type = "mem"
"#;
    let service = build_from_toml(&config(state.path(), "", targets), &fx.registry)
        .await
        .unwrap();
    let slow = fx.sink("slow");
    let fast = fx.sink("fast");
    slow.set_online(false);
    fast.set_online(false);
    let mut ids = Vec::new();
    for i in 0..4 {
        ids.push(
            service
                .engine()
                .accept(env(), raw(&format!("m{i}")))
                .await
                .unwrap(),
        );
    }
    settle(&service).await;
    slow.set_online(true);
    fast.set_online(true);
    slow.store_delay_ms
        .store(300, std::sync::atomic::Ordering::SeqCst);
    let aborted = tokio::time::timeout(Duration::from_millis(750), service.reconcile_now()).await;
    assert!(aborted.is_err(), "pass was cut off");
    assert_eq!(fast.ids().len(), 4, "fast target was not starved");
    let trail = fx.journal("trail");
    let fast_receipts = ids
        .iter()
        .filter(|id| trail.record(**id).delivered_to("fast"))
        .count();
    assert_eq!(fast_receipts, 4);
    let slow_receipts = ids
        .iter()
        .filter(|id| trail.record(**id).delivered_to("slow"))
        .count();
    assert!(
        slow_receipts >= 1,
        "receipts of the aborted target were kept"
    );
    assert_eq!(slow_receipts, slow.ids().len());
}

#[tokio::test]
async fn counter_failure_is_a_temporary_error() {
    // M4: the counter runs on a blocking thread; its failure yields 451.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let counter = state.path().join("counter");
    std::fs::remove_file(&counter).unwrap();
    std::fs::create_dir(&counter).unwrap();
    assert!(service.engine().accept(env(), raw("x")).await.is_err());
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
    // Simulate a lost counter: the next id would repeat `first`.
    service.engine().set_last_id(first);
    std::fs::write(state.path().join("counter"), format!("{}\n", first.seq())).unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    service.engine().set_last_id(first);
    let second = service.engine().accept(env(), raw("second")).await.unwrap();
    assert_ne!(second, first);
    let trail = fx.journal("trail-a");
    let stored = trail.mails.lock().unwrap()[&first].0.clone();
    assert!(
        String::from_utf8_lossy(&stored).contains("first"),
        "not overwritten"
    );
}

#[tokio::test]
async fn ids_never_go_back_in_time() {
    // L4: a clock that steps back does not produce older ids.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let future: crate::MailId = "2099-01-01_00-00-00_0000".parse().unwrap();
    service.engine().set_last_id(future);
    let id = service.engine().accept(env(), raw("x")).await.unwrap();
    assert_eq!(id.time(), future.time());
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
    // Simulate a lost counter so that the next id repeats `other`.
    std::fs::write(state.path().join("counter"), format!("{}\n", other.seq())).unwrap();
    b.set_online(true);
    b.append_delay_ms
        .store(1500, std::sync::atomic::Ordering::SeqCst);
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    service.engine().set_last_id(other);
    let ours = service.engine().accept(env(), raw("ours")).await.unwrap();
    assert_ne!(ours, other);
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let stray = b
        .mails
        .lock()
        .unwrap()
        .get(&other)
        .map(|(raw, _)| raw.clone());
    assert!(
        stray.is_none_or(|raw| !String::from_utf8_lossy(&raw).contains("ours")),
        "stray copy of our mail under the other id"
    );
    let a_raw = fx.journal("trail-a").mails.lock().unwrap()[&other]
        .0
        .clone();
    assert!(
        String::from_utf8_lossy(&a_raw).contains("other"),
        "other mail untouched"
    );
}

#[tokio::test]
async fn user_edited_files_count_as_delivered_not_as_failures() {
    // N5: conflicts in a target (files edited in place) never block it.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let targets = "[[target]]\nname = \"trail\"\ntype = \"mem-trail\"\n[[target]]\nname = \"scans\"\ntype = \"mem\"\nrefill = \"missing\"\n";
    let service = build_from_toml(&config(state.path(), "", targets), &fx.registry)
        .await
        .unwrap();
    let sink = fx.sink("scans");
    sink.set_online(false);
    let mut ids = Vec::new();
    for i in 0..8 {
        ids.push(
            service
                .engine()
                .accept(env(), raw(&format!("m{i}")))
                .await
                .unwrap(),
        );
    }
    settle(&service).await;
    sink.set_online(true);
    for id in &ids[..7] {
        sink.edited.lock().unwrap().insert(*id);
    }
    let report = service.reconcile_now().await;
    assert_eq!(report.failed_mails, 0);
    assert_eq!(report.modified, 7);
    assert_eq!(
        report.delivered, 1,
        "the mail after seven conflicts is delivered"
    );
    assert!(report.failed_targets.is_empty());
    let record = fx.journal("trail").record(ids[0]);
    assert_eq!(record.receipts["scans"].source, ReceiptSource::Modified);
    let again = service.reconcile_now().await;
    assert_eq!(
        (again.modified, again.delivered),
        (0, 0),
        "not retried every pass"
    );
}

#[tokio::test]
async fn undelivered_mails_come_before_the_audit() {
    // N6: a slow audit in mode `missing` must not starve new mails.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let targets = "[[target]]\nname = \"trail\"\ntype = \"mem-trail\"\n[[target]]\nname = \"scans\"\ntype = \"mem\"\nrefill = \"missing\"\n";
    let service = build_from_toml(&config(state.path(), "", targets), &fx.registry)
        .await
        .unwrap();
    for i in 0..5 {
        service
            .engine()
            .accept(env(), raw(&format!("old{i}")))
            .await
            .unwrap();
    }
    settle(&service).await;
    let sink = fx.sink("scans");
    sink.set_online(false);
    let new = service.engine().accept(env(), raw("new")).await.unwrap();
    settle(&service).await;
    sink.set_online(true);
    sink.contains_delay_ms
        .store(400, std::sync::atomic::Ordering::SeqCst);
    let _ = tokio::time::timeout(Duration::from_millis(500), service.reconcile_now()).await;
    assert!(
        sink.ids().contains(&new),
        "new mail delivered before the audit"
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
    let record = fx.journal("trail-a").record(id);
    assert!(record.parse_failed);
    assert!(
        record.receipts.is_empty(),
        "no receipt for a delivery that did not happen"
    );
    assert!(fx.sink("scans").ids().is_empty());
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 0);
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
    for seq in 0..50u16 {
        let id: crate::MailId = format!("2030-01-02_10-00-00_{seq:04}").parse().unwrap();
        service.engine().mark_rejected(id);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let bytes = std::fs::read(state.path().join("rejected.json")).unwrap();
    let stored: std::collections::BTreeMap<crate::MailId, jiff::Timestamp> =
        serde_json::from_slice(&bytes).unwrap();
    assert_eq!(stored.len(), 50);
}

#[tokio::test]
async fn persist_prefers_original_record_over_reconstructed() {
    // N9: a rebuilt record must not replace the envelope of an original.
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let service = build_from_toml(&config(state.path(), "", TWO_TRAILS_ONE_SINK), &fx.registry)
        .await
        .unwrap();
    let id = service.engine().accept(env(), raw("x")).await.unwrap();
    settle(&service).await;
    {
        let a = fx.journal("trail-a");
        let mut mails = a.mails.lock().unwrap();
        let entry = mails.get_mut(&id).unwrap();
        entry.1 = crate::MailRecord::reconstruct(id, &entry.0);
    }
    service.reconcile_now().await;
    let repaired = fx.journal("trail-a").record(id);
    assert_eq!(repaired.envelope.mail_from, "scanner@example.org");
    assert!(!repaired.reconstructed);
    assert!(repaired.delivered_to("scans"));
}
