//! Protocol tests against the real listener with in-memory targets.

use std::time::Duration;

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

use crate::{service::build_from_toml, testutil::Fixture};

struct Client {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
}

impl Client {
    async fn connect(addr: std::net::SocketAddr) -> (Self, String) {
        let stream = TcpStream::connect(addr).await.unwrap();
        let (r, w) = stream.into_split();
        let mut client = Client {
            reader: BufReader::new(r),
            writer: w,
        };
        let greeting = client.read_reply().await;
        (client, greeting)
    }

    async fn read_reply(&mut self) -> String {
        let mut all = String::new();
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                return all;
            }
            all.push_str(&line);
            if line.len() < 4 || line.as_bytes()[3] == b' ' {
                return all;
            }
        }
    }

    async fn cmd(&mut self, line: &str) -> String {
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.read_reply().await
    }
}

async fn start(
    extra: &str,
) -> (
    Fixture,
    std::net::SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tempfile::TempDir,
) {
    let fx = Fixture::new();
    let state = tempfile::tempdir().unwrap();
    let cfg = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nhostname = \"test.example\"\nstate_dir = {:?}\n{extra}\n[[target]]\nname = \"trail\"\ntype = \"mem-trail\"\n[[target]]\nname = \"out\"\ntype = \"mem\"\n",
        state.path()
    );
    let service = build_from_toml(&cfg, &fx.registry).await.unwrap();
    let bound = service.bind().await.unwrap();
    let addr = bound.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(bound.run(async {
        let _ = rx.await;
    }));
    (fx, addr, tx, state)
}

#[tokio::test]
async fn full_transaction_with_dot_stuffing_and_pipelining() {
    let (fx, addr, _stop, _state) = start("max_message_size = \"1 MiB\"").await;
    let (mut c, greeting) = Client::connect(addr).await;
    assert!(greeting.starts_with("220 test.example"), "{greeting}");
    let ehlo = c.cmd("EHLO scanner\r\n").await;
    assert!(ehlo.contains("SIZE 1048576"), "{ehlo}");
    assert!(ehlo.contains("PIPELINING"), "{ehlo}");
    // Pipelined envelope.
    c.writer
        .write_all(b"MAIL FROM:<scanner@example.org>\r\nRCPT TO:<scans@example.org>\r\nDATA\r\n")
        .await
        .unwrap();
    assert!(c.read_reply().await.starts_with("250"));
    assert!(c.read_reply().await.starts_with("250"));
    assert!(c.read_reply().await.starts_with("354"));
    let reply = c
        .cmd("Subject: hi\r\n\r\n..leading dot\r\nbody\r\n.\r\n")
        .await;
    assert!(reply.starts_with("250 2.0.0 Ok: queued as "), "{reply}");
    assert!(c.cmd("QUIT\r\n").await.starts_with("221"));

    tokio::time::sleep(Duration::from_millis(100)).await;
    let journal = fx.journal("trail");
    let ids = journal.ids();
    assert_eq!(ids.len(), 1);
    let raw = journal.mails.lock().unwrap()[&ids[0]].0.clone();
    assert_eq!(raw, b"Subject: hi\r\n\r\n.leading dot\r\nbody\r\n");
    let record = journal.record(ids[0]);
    assert_eq!(
        record.envelope.rcpt_to,
        vec!["scans@example.org".to_string()]
    );
    assert_eq!(record.envelope.helo.as_deref(), Some("scanner"));
}

#[tokio::test]
async fn rejects_oversized_messages_and_bad_sequences() {
    let (fx, addr, _stop, _state) = start("max_message_size = \"100 B\"").await;
    let (mut c, _) = Client::connect(addr).await;
    c.cmd("EHLO x\r\n").await;
    assert!(
        c.cmd("RCPT TO:<a@example.org>\r\n")
            .await
            .starts_with("503")
    );
    assert!(c.cmd("DATA\r\n").await.starts_with("503"));
    assert!(
        c.cmd("MAIL FROM:<a@example.org> SIZE=5000\r\n")
            .await
            .starts_with("552")
    );
    assert!(
        c.cmd("MAIL FROM:<a@example.org>\r\n")
            .await
            .starts_with("250")
    );
    assert!(
        c.cmd("RCPT TO:<b@example.org>\r\n")
            .await
            .starts_with("250")
    );
    assert!(c.cmd("DATA\r\n").await.starts_with("354"));
    let big = format!("Subject: big\r\n\r\n{}\r\n.\r\n", "x".repeat(500));
    assert!(c.cmd(&big).await.starts_with("552"));
    // The session continues normally after the rejection.
    assert!(c.cmd("NOOP\r\n").await.starts_with("250"));
    assert!(c.cmd("FOO\r\n").await.starts_with("500"));
    assert!(c.cmd("STARTTLS\r\n").await.starts_with("502"));
    assert!(fx.journal("trail").ids().is_empty());
}

#[tokio::test]
async fn refuses_clients_outside_allowed_networks() {
    let (_fx, addr, _stop, _state) = start("allowed_networks = [\"192.0.2.0/24\"]").await;
    let (_c, greeting) = Client::connect(addr).await;
    assert!(greeting.starts_with("554"), "{greeting}");
}

#[tokio::test]
async fn answers_451_when_no_trail_can_store() {
    let (fx, addr, _stop, _state) = start("").await;
    fx.journal("trail").set_online(false);
    let (mut c, _) = Client::connect(addr).await;
    c.cmd("HELO x\r\n").await;
    c.cmd("MAIL FROM:<>\r\n").await;
    c.cmd("RCPT TO:<b@example.org>\r\n").await;
    c.cmd("DATA\r\n").await;
    let reply = c.cmd("Subject: x\r\n\r\nbody\r\n.\r\n").await;
    assert!(reply.starts_with("451 4.3.0"), "{reply}");
}

#[tokio::test]
async fn limits_sessions_per_client_address() {
    // M6: one client cannot occupy every session.
    let (_fx, addr, _stop, _state) = start("max_connections_per_ip = 2").await;
    let (_a, g1) = Client::connect(addr).await;
    let (_b, g2) = Client::connect(addr).await;
    let (_c, g3) = Client::connect(addr).await;
    assert!(g1.starts_with("220") && g2.starts_with("220"));
    assert!(g3.starts_with("421"), "{g3}");
    drop(_a);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_d, g4) = Client::connect(addr).await;
    assert!(g4.starts_with("220"), "slot freed: {g4}");
}

#[tokio::test]
async fn slow_data_is_cut_off_by_the_data_deadline() {
    // M6: a client trickling data below the idle timeout still hits the
    // overall DATA deadline.
    let (fx, addr, _stop, _state) = start("data_timeout = \"1s\"\nidle_timeout = \"10s\"").await;
    let (mut c, _) = Client::connect(addr).await;
    c.cmd("HELO x\r\n").await;
    c.cmd("MAIL FROM:<a@example.org>\r\n").await;
    c.cmd("RCPT TO:<b@example.org>\r\n").await;
    assert!(c.cmd("DATA\r\n").await.starts_with("354"));
    let started = std::time::Instant::now();
    let mut reply = String::new();
    for _ in 0..20 {
        if c.writer.write_all(b"x\r\n").await.is_err() {
            break;
        }
        let mut line = String::new();
        let read =
            tokio::time::timeout(Duration::from_millis(200), c.reader.read_line(&mut line)).await;
        if let Ok(Ok(n)) = read
            && n > 0
        {
            reply = line;
            break;
        }
    }
    assert!(reply.starts_with("421"), "{reply:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(fx.journal("trail").ids().is_empty());
}

#[tokio::test]
async fn error_budget_resets_after_an_accepted_mail() {
    // L9: protocol errors are counted per transaction, not per session.
    let (_fx, addr, _stop, _state) = start("").await;
    let (mut c, _) = Client::connect(addr).await;
    c.cmd("HELO x\r\n").await;
    for round in 0..2 {
        for _ in 0..15 {
            assert!(c.cmd("BOGUS\r\n").await.starts_with("500"));
        }
        c.cmd("MAIL FROM:<a@example.org>\r\n").await;
        c.cmd("RCPT TO:<b@example.org>\r\n").await;
        c.cmd("DATA\r\n").await;
        let reply = c.cmd("Subject: x\r\n\r\nbody\r\n.\r\n").await;
        assert!(reply.starts_with("250"), "round {round}: {reply}");
    }
}

#[tokio::test]
async fn slow_command_sessions_hit_the_session_deadline() {
    // N8: a client sending commands slowly cannot hold a session forever.
    let (_fx, addr, _stop, _state) =
        start("session_timeout = \"1s\"\nidle_timeout = \"10s\"").await;
    let (mut c, _) = Client::connect(addr).await;
    let started = std::time::Instant::now();
    let mut closed_with = String::new();
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let reply = c.cmd("NOOP\r\n").await;
        if !reply.starts_with("250") {
            closed_with = reply;
            break;
        }
    }
    assert!(closed_with.starts_with("421"), "{closed_with:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
}
