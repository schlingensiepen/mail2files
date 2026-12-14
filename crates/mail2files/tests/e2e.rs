//! End-to-end tests: real SMTP client, real trail and path targets.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Attachment, MultiPart, SinglePart, header::ContentType},
};
use mail2files::{
    builtin_registry,
    core::{Config, Service},
};

struct Dirs {
    _root: tempfile::TempDir,
    state: PathBuf,
    trail_a: PathBuf,
    trail_b: PathBuf,
    scans: PathBuf,
}

fn dirs() -> Dirs {
    let root = tempfile::tempdir().unwrap();
    let mk = |name: &str| {
        let p = root.path().join(name);
        fs::create_dir_all(&p).unwrap();
        p
    };
    Dirs {
        state: root.path().join("state"),
        trail_a: mk("trail-a"),
        trail_b: mk("trail-b"),
        scans: mk("scans"),
        _root: root,
    }
}

fn config_text(d: &Dirs, max_size: &str) -> String {
    format!(
        r#"
[server]
listen = "127.0.0.1:0"
hostname = "gateway.test"
max_message_size = "{max_size}"
state_dir = {state:?}

[reconcile]
op_timeout = "5s"
probe_interval = "1h"
interval = "1h"
on_startup = false

[[target]]
name = "trail-a"
type = "trail"
path = {a:?}

[[target]]
name = "trail-b"
type = "trail"
path = {b:?}

[[target]]
name = "scans"
type = "path"
path = {scans:?}
"#,
        state = d.state,
        a = d.trail_a,
        b = d.trail_b,
        scans = d.scans,
    )
}

async fn start(
    text: &str,
) -> (
    std::net::SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let config = Config::from_toml(text).unwrap();
    let service = Service::build(config, &builtin_registry()).await.unwrap();
    let bound = service.bind().await.unwrap();
    let addr = bound.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(bound.run(async {
        let _ = rx.await;
    }));
    (addr, tx, handle)
}

fn scan_mail(pdf: &[u8]) -> Message {
    Message::builder()
        .from("scanner@example.org".parse().unwrap())
        .to("scans@example.org".parse().unwrap())
        .subject("Scan")
        .multipart(
            MultiPart::mixed()
                .singlepart(SinglePart::plain("Scanned document".to_string()))
                .singlepart(
                    Attachment::new("scan_0001.pdf".to_string())
                        .body(pdf.to_vec(), ContentType::parse("application/pdf").unwrap()),
                ),
        )
        .unwrap()
}

fn transport(addr: std::net::SocketAddr) -> AsyncSmtpTransport<Tokio1Executor> {
    AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(addr.ip().to_string())
        .port(addr.port())
        .timeout(Some(Duration::from_secs(10)))
        .build()
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

async fn wait_for(mut cond: impl FnMut() -> bool) {
    for _ in 0..100 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("condition not reached");
}

#[tokio::test(flavor = "multi_thread")]
async fn delivers_mail_to_trails_and_directory() {
    let d = dirs();
    let (addr, stop, handle) = start(&config_text(&d, "1 MiB")).await;
    let response = transport(addr)
        .send(scan_mail(b"%PDF-1.7 test"))
        .await
        .unwrap();
    assert!(response.is_positive());
    let queued = response.message().collect::<Vec<_>>().join(" ");
    let id = queued.rsplit(' ').next().unwrap().to_string();

    wait_for(|| !files(&d.scans).is_empty()).await;
    let year = &id[..4];
    let pdf = d.scans.join(year).join(format!(
        "[{}] [{}] [{}] scan_0001.pdf",
        &id[..10],
        &id[11..19],
        &id[20..]
    ));
    wait_for(|| pdf.exists()).await;
    assert_eq!(fs::read(&pdf).unwrap(), b"%PDF-1.7 test");

    for trail in [&d.trail_a, &d.trail_b] {
        let eml = trail.join(format!(
            "[{}] [{}] [{}] scan.eml",
            &id[..10],
            &id[11..19],
            &id[20..]
        ));
        // 250 is sent once min_trails have the mail; the other trail may
        // still be writing.
        wait_for(|| eml.exists()).await;
        assert!(fs::read(&eml).unwrap().windows(4).any(|w| w == b"Scan"));
        wait_for(|| files(trail).len() == 1).await;
        assert_eq!(files(trail).len(), 1, "nothing but the mail");
    }
    let _ = stop.send(());
    handle.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_oversized_mail() {
    let d = dirs();
    let (addr, stop, handle) = start(&config_text(&d, "2 KiB")).await;
    let big = vec![b'x'; 8 * 1024];
    let err = transport(addr).send(scan_mail(&big)).await.unwrap_err();
    assert!(
        err.to_string().contains("552") || err.is_permanent(),
        "{err}"
    );
    assert!(files(&d.trail_a).is_empty());
    let _ = stop.send(());
    handle.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn refills_directory_after_outage_and_keeps_counter() {
    let d = dirs();
    let text = config_text(&d, "1 MiB");
    let (addr, stop, handle) = start(&text).await;
    // The scans directory "is not mounted".
    let hidden = d.scans.with_extension("away");
    fs::rename(&d.scans, &hidden).unwrap();
    let first = transport(addr).send(scan_mail(b"%PDF one")).await.unwrap();
    assert!(first.is_positive());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = stop.send(());
    handle.await.unwrap();
    assert!(!d.scans.exists(), "missing root is never created");

    fs::rename(&hidden, &d.scans).unwrap();
    let service = Service::build(Config::from_toml(&text).unwrap(), &builtin_registry())
        .await
        .unwrap();
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 1, "{report:?}");
    assert_eq!(files(&d.scans).len(), 1);

    let (addr, stop, handle) = start(&text).await;
    let second = transport(addr).send(scan_mail(b"%PDF two")).await.unwrap();
    let id_of = |r: &lettre::transport::smtp::response::Response| {
        r.message()
            .collect::<Vec<_>>()
            .join(" ")
            .rsplit('_')
            .next()
            .unwrap()
            .to_string()
    };
    let (a, b): (u16, u16) = (
        id_of(&first).parse().unwrap(),
        id_of(&second).parse().unwrap(),
    );
    assert_eq!(b, a + 1, "sequence continues after restart");
    let _ = stop.send(());
    handle.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn partially_present_mail_is_completed_by_refill() {
    // H1: one of two attachments is lost (crash, full disk, user): the
    // refill must store the missing file, not treat the mail as present.
    let d = dirs();
    let text = config_text(&d, "1 MiB");
    let (addr, stop, handle) = start(&text).await;
    let message = Message::builder()
        .from("scanner@example.org".parse().unwrap())
        .to("scans@example.org".parse().unwrap())
        .subject("Two")
        .multipart(
            MultiPart::mixed()
                .singlepart(SinglePart::plain("two files".to_string()))
                .singlepart(Attachment::new("one.pdf".to_string()).body(
                    b"%PDF one".to_vec(),
                    ContentType::parse("application/pdf").unwrap(),
                ))
                .singlepart(Attachment::new("two.pdf".to_string()).body(
                    b"%PDF two".to_vec(),
                    ContentType::parse("application/pdf").unwrap(),
                )),
        )
        .unwrap();
    transport(addr).send(message).await.unwrap();
    wait_for(|| files(&d.scans).len() == 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = stop.send(());
    handle.await.unwrap();

    let lost = files(&d.scans)
        .into_iter()
        .find(|p| p.to_string_lossy().ends_with("two.pdf"))
        .unwrap();
    fs::remove_file(&lost).unwrap();
    let service = Service::build(Config::from_toml(&text).unwrap(), &builtin_registry())
        .await
        .unwrap();
    let report = service.reconcile_now().await;
    assert_eq!(report.delivered, 1, "{report:?}");
    assert_eq!(fs::read(&lost).unwrap(), b"%PDF two");
    assert_eq!(files(&d.scans).len(), 2);
}

fn cli(args: &[&str]) -> ExitCode {
    let args: Vec<OsString> = std::iter::once("mail2files")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect();
    mail2files::app::main_from(builtin_registry(), args)
}

#[test]
fn cli_check_config_and_reconcile() {
    let d = dirs();
    let config = d.state.with_file_name("mail2files.toml");
    fs::write(&config, config_text(&d, "1 MiB")).unwrap();
    let c = config.to_str().unwrap();
    assert_eq!(cli(&["--config", c, "--check-config"]), ExitCode::SUCCESS);

    let broken = d.state.with_file_name("broken.toml");
    fs::write(&broken, "[[target]]\nname = \"x\"\ntype = \"nope\"\n").unwrap();
    assert_eq!(
        cli(&["--config", broken.to_str().unwrap(), "--check-config"]),
        ExitCode::from(2)
    );
    assert_eq!(
        cli(&["--config", "/nonexistent/m2f.toml"]),
        ExitCode::from(2)
    );

    // An old trail file without sequence number, whose attachment the old
    // version stored with its own number in the scans folder.
    let raw = scan_mail(b"%PDF old").formatted();
    fs::write(d.trail_a.join("[2025-05-06] [08-09-10] scan.eml"), &raw).unwrap();
    fs::create_dir_all(d.scans.join("2025")).unwrap();
    let old_file = d
        .scans
        .join("2025/[2025-05-06] [08-09-10] [0017] scan_0001.pdf");
    fs::write(&old_file, b"%PDF old").unwrap();
    fs::write(
        d.trail_a.join("1760615412.M694844P356Q9.cronicle"),
        b"ignored",
    )
    .unwrap();
    // Dry run over everything: only the trail copy, nothing for the scans.
    assert_eq!(
        cli(&["--config", c, "reconcile", "--dry-run", "--all"]),
        ExitCode::SUCCESS
    );
    assert_eq!(files(&d.trail_b).len(), 0, "dry run writes nothing");
    assert_eq!(
        cli(&["--config", c, "reconcile", "--all"]),
        ExitCode::SUCCESS
    );
    assert!(d.trail_b.join("[2025-05-06] [08-09-10] scan.eml").exists());
    assert_eq!(
        files(&d.scans),
        vec![old_file],
        "recognised, not duplicated"
    );
    // The default window (7 days) does not reach back to 2025.
    fs::remove_file(
        d.scans
            .join("2025/[2025-05-06] [08-09-10] [0017] scan_0001.pdf"),
    )
    .unwrap();
    assert_eq!(cli(&["--config", c, "reconcile"]), ExitCode::SUCCESS);
    assert!(files(&d.scans).is_empty(), "outside the window");
    assert_eq!(
        cli(&["--config", c, "reconcile", "--window", "all"]),
        ExitCode::SUCCESS
    );
    assert_eq!(
        files(&d.scans),
        vec![
            d.scans
                .join("2025/[2025-05-06] [08-09-10] [0000] scan_0001.pdf")
        ]
    );
}
