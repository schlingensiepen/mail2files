//! The SMTP listener, built on the protocol parser of `smtp-proto`.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use smtp_proto::{
    EXT_8BIT_MIME, EXT_ENHANCED_STATUS_CODES, EXT_PIPELINING, EXT_SIZE, EXT_SMTP_UTF8,
    EhloResponse, Error as ProtoError, Request, Response,
    request::receiver::{DataReceiver, DummyDataReceiver, RequestReceiver},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
    task::JoinSet,
};
use tracing::{debug, info, warn};

use crate::{engine::Engine, mail::Envelope, net::Cidr};

/// Maximum number of recipients per mail.
const MAX_RECIPIENTS: usize = 100;
/// Protocol errors tolerated per session before disconnecting.
const MAX_ERRORS: usize = 20;
/// How long running sessions may take to finish on shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// Settings of the SMTP listener.
#[derive(Debug, Clone)]
pub(crate) struct SmtpSettings {
    pub hostname: String,
    pub max_message_size: usize,
    pub allowed_networks: Vec<Cidr>,
    pub idle_timeout: Duration,
    pub data_timeout: Duration,
    pub session_timeout: Duration,
    pub max_connections: usize,
    pub max_connections_per_ip: usize,
}

/// Counts open sessions per client address.
#[derive(Default)]
struct PerIp {
    open: Mutex<HashMap<IpAddr, usize>>,
}

struct PerIpGuard {
    table: Arc<PerIp>,
    ip: IpAddr,
}

impl PerIp {
    fn try_enter(self: &Arc<Self>, ip: IpAddr, limit: usize) -> Option<PerIpGuard> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let count = open.entry(ip).or_insert(0);
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(PerIpGuard {
            table: self.clone(),
            ip,
        })
    }
}

impl Drop for PerIpGuard {
    fn drop(&mut self) {
        let mut open = self.table.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = open.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.ip);
            }
        }
    }
}

impl SmtpSettings {
    fn allows(&self, peer: &SocketAddr) -> bool {
        self.allowed_networks.is_empty()
            || self.allowed_networks.iter().any(|n| n.contains(peer.ip()))
    }
}

/// Accepts connections until shutdown is signalled, then lets running
/// sessions finish for a grace period.
pub(crate) async fn serve(
    listener: TcpListener,
    settings: Arc<SmtpSettings>,
    engine: Arc<Engine>,
    mut shutdown: watch::Receiver<bool>,
) {
    let limit = Arc::new(Semaphore::new(settings.max_connections));
    let per_ip = Arc::new(PerIp::default());
    let mut sessions = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    let permit = limit.clone().try_acquire_owned().ok();
                    let ip_guard = per_ip.try_enter(peer.ip(), settings.max_connections_per_ip);
                    let settings = settings.clone();
                    let engine = engine.clone();
                    sessions.spawn(async move {
                        let (Some(_permit), Some(_ip_guard)) = (permit, ip_guard) else {
                            debug!(%peer, "connection refused: too many sessions");
                            busy(stream).await;
                            return;
                        };
                        if let Err(e) = session(stream, peer, settings, engine).await {
                            debug!(%peer, error = %e, "session ended with error");
                        }
                    });
                }
                Err(e) => {
                    warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = sessions.join_next(), if !sessions.is_empty() => {}
            _ = shutdown.changed() => break,
        }
    }
    drop(listener);
    let _ = tokio::time::timeout(SHUTDOWN_GRACE, async {
        while sessions.join_next().await.is_some() {}
    })
    .await;
    sessions.abort_all();
}

async fn busy(mut stream: TcpStream) {
    let mut out = Vec::new();
    let _ = Response::new(421, 4, 3, 2, "Too many connections, try again later").write(&mut out);
    let _ = stream.write_all(&out).await;
}

enum Mode {
    Command,
    Data { rx: DataReceiver, buf: Vec<u8> },
    Discard { rx: DummyDataReceiver },
}

#[derive(Default)]
struct Transaction {
    mail_from: Option<String>,
    rcpt_to: Vec<String>,
}

fn reply(out: &mut Vec<u8>, code: u16, esc: [u8; 3], message: &str) {
    if esc[0] == 0 {
        // Replies without an enhanced status code (greeting, 354, HELO).
        out.extend_from_slice(format!("{code} {message}\r\n").as_bytes());
    } else {
        let _ = Response::new(code, esc[0], esc[1], esc[2], message).write(out);
    }
}

fn primed_data_receiver() -> DataReceiver {
    // The terminating "." is only recognised at the start of a line; prime
    // the receiver as if a line had just ended, so an empty message works.
    let mut rx = DataReceiver::new();
    let mut scratch = Vec::new();
    rx.ingest(&mut b"\r\n".iter(), &mut scratch);
    rx
}

async fn session(
    stream: TcpStream,
    peer: SocketAddr,
    settings: Arc<SmtpSettings>,
    engine: Arc<Engine>,
) -> std::io::Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let mut out = Vec::new();
    if !settings.allows(&peer) {
        info!(%peer, "connection refused: network not allowed");
        reply(&mut out, 554, [5, 7, 1], "Access denied");
        writer.write_all(&out).await?;
        return Ok(());
    }
    reply(
        &mut out,
        220,
        [0, 0, 0],
        &format!("{} ESMTP mail2files ready", settings.hostname),
    );
    writer.write_all(&out).await?;

    let mut receiver = RequestReceiver::default();
    let mut mode = Mode::Command;
    let mut helo: Option<String> = None;
    let mut txn = Transaction::default();
    let mut errors = 0usize;
    let mut chunk = vec![0u8; 16 * 1024];
    let mut data_deadline: Option<tokio::time::Instant> = None;
    let session_deadline = tokio::time::Instant::now() + settings.session_timeout;

    loop {
        let in_data = matches!(mode, Mode::Data { .. } | Mode::Discard { .. });
        if !in_data {
            data_deadline = None;
        } else if data_deadline.is_none() {
            data_deadline = Some(tokio::time::Instant::now() + settings.data_timeout);
        }
        let now = tokio::time::Instant::now();
        let session_left = session_deadline.saturating_duration_since(now);
        let wait = match data_deadline {
            Some(deadline) => settings
                .idle_timeout
                .min(deadline.saturating_duration_since(now)),
            None => settings.idle_timeout,
        }
        .min(session_left);
        let session_over = session_left.is_zero();
        let read = if session_over {
            None
        } else {
            tokio::time::timeout(wait, reader.read(&mut chunk))
                .await
                .ok()
        };
        let n = match read {
            None => {
                out.clear();
                let text = if tokio::time::Instant::now() >= session_deadline {
                    "Session took too long, closing connection"
                } else if data_deadline.is_some() {
                    "Message data took too long, closing connection"
                } else {
                    "Idle timeout, closing connection"
                };
                reply(&mut out, 421, [4, 4, 2], text);
                let _ = writer.write_all(&out).await;
                return Ok(());
            }
            Some(Ok(0)) => return Ok(()),
            Some(Ok(n)) => n,
            Some(Err(e)) => return Err(e),
        };
        let mut bytes = chunk[..n].iter();
        out.clear();
        let mut quit = false;

        loop {
            match &mut mode {
                Mode::Data { rx, buf } => {
                    let done = rx.ingest(&mut bytes, buf);
                    if buf.len() > settings.max_message_size {
                        let discard = DummyDataReceiver::new_data(rx);
                        mode = Mode::Discard { rx: discard };
                        if done {
                            reply(&mut out, 552, [5, 3, 4], "Message size exceeds limit");
                            txn = Transaction::default();
                            mode = Mode::Command;
                        }
                        continue;
                    }
                    if !done {
                        break;
                    }
                    let Mode::Data { buf, .. } = std::mem::replace(&mut mode, Mode::Command) else {
                        unreachable!()
                    };
                    let envelope = Envelope {
                        peer: Some(peer.to_string()),
                        helo: helo.clone(),
                        mail_from: txn.mail_from.take().unwrap_or_default(),
                        rcpt_to: std::mem::take(&mut txn.rcpt_to),
                    };
                    // Send pending replies first: accepting may take a while.
                    if !out.is_empty() {
                        writer.write_all(&out).await?;
                        out.clear();
                    }
                    match engine.accept(envelope, buf).await {
                        Ok(id) => {
                            errors = 0;
                            reply(&mut out, 250, [2, 0, 0], &format!("Ok: queued as {id}"));
                        }
                        Err(e) => {
                            warn!(%peer, error = %e, "mail rejected temporarily");
                            reply(
                                &mut out,
                                451,
                                [4, 3, 0],
                                "Temporary failure, please try again later",
                            );
                        }
                    }
                    txn = Transaction::default();
                }
                Mode::Discard { rx } => {
                    if !rx.ingest(&mut bytes) {
                        break;
                    }
                    reply(&mut out, 552, [5, 3, 4], "Message size exceeds limit");
                    txn = Transaction::default();
                    mode = Mode::Command;
                }
                Mode::Command => {
                    let request = match receiver.ingest(&mut bytes) {
                        Ok(request) => request.into_owned(),
                        Err(ProtoError::NeedsMoreData { .. }) => break,
                        Err(e) => {
                            errors += 1;
                            protocol_error(&mut out, &e);
                            if errors >= MAX_ERRORS {
                                reply(
                                    &mut out,
                                    421,
                                    [4, 7, 0],
                                    "Too many errors, closing connection",
                                );
                                quit = true;
                                break;
                            }
                            continue;
                        }
                    };
                    match request {
                        Request::Ehlo { host } => {
                            helo = Some(host);
                            txn = Transaction::default();
                            let mut ehlo = EhloResponse::new(settings.hostname.as_str());
                            ehlo.capabilities = EXT_SIZE
                                | EXT_8BIT_MIME
                                | EXT_PIPELINING
                                | EXT_ENHANCED_STATUS_CODES
                                | EXT_SMTP_UTF8;
                            ehlo.size = settings.max_message_size;
                            let _ = ehlo.write(&mut out);
                        }
                        Request::Helo { host } => {
                            helo = Some(host);
                            txn = Transaction::default();
                            reply(&mut out, 250, [0, 0, 0], &settings.hostname);
                        }
                        Request::Mail { from } => {
                            if txn.mail_from.is_some() {
                                reply(&mut out, 503, [5, 5, 1], "Sender already specified");
                            } else if from.size > settings.max_message_size {
                                reply(&mut out, 552, [5, 3, 4], "Message size exceeds limit");
                            } else {
                                txn.mail_from = Some(from.address);
                                txn.rcpt_to.clear();
                                reply(&mut out, 250, [2, 1, 0], "Sender OK");
                            }
                        }
                        Request::Rcpt { to } => {
                            if txn.mail_from.is_none() {
                                reply(&mut out, 503, [5, 5, 1], "Need MAIL command first");
                            } else if txn.rcpt_to.len() >= MAX_RECIPIENTS {
                                reply(&mut out, 452, [4, 5, 3], "Too many recipients");
                            } else {
                                txn.rcpt_to.push(to.address);
                                reply(&mut out, 250, [2, 1, 5], "Recipient OK");
                            }
                        }
                        Request::Data => {
                            if txn.mail_from.is_none() || txn.rcpt_to.is_empty() {
                                reply(
                                    &mut out,
                                    503,
                                    [5, 5, 1],
                                    "Need MAIL and RCPT commands first",
                                );
                            } else {
                                reply(
                                    &mut out,
                                    354,
                                    [0, 0, 0],
                                    "Start mail input; end with <CRLF>.<CRLF>",
                                );
                                mode = Mode::Data {
                                    rx: primed_data_receiver(),
                                    buf: Vec::new(),
                                };
                            }
                        }
                        Request::Rset => {
                            txn = Transaction::default();
                            reply(&mut out, 250, [2, 0, 0], "OK");
                        }
                        Request::Noop { .. } => reply(&mut out, 250, [2, 0, 0], "OK"),
                        Request::Quit => {
                            reply(&mut out, 221, [2, 0, 0], "Bye");
                            quit = true;
                            break;
                        }
                        Request::Vrfy { .. } => {
                            reply(&mut out, 252, [2, 5, 0], "Cannot verify user")
                        }
                        Request::StartTls => {
                            reply(&mut out, 502, [5, 5, 1], "STARTTLS not supported")
                        }
                        other => {
                            debug!(%peer, command = other.name(), "command not implemented");
                            reply(&mut out, 502, [5, 5, 1], "Command not implemented");
                        }
                    }
                }
            }
        }
        if !out.is_empty() {
            writer.write_all(&out).await?;
        }
        if quit {
            return Ok(());
        }
    }
}

fn protocol_error(out: &mut Vec<u8>, error: &ProtoError) {
    match error {
        ProtoError::UnknownCommand => reply(out, 500, [5, 5, 1], "Unknown command"),
        ProtoError::InvalidSenderAddress => reply(out, 501, [5, 1, 7], "Invalid sender address"),
        ProtoError::InvalidRecipientAddress => {
            reply(out, 501, [5, 1, 3], "Invalid recipient address")
        }
        ProtoError::SyntaxError { syntax } => reply(
            out,
            501,
            [5, 5, 2],
            &format!("Syntax error, expected: {syntax}"),
        ),
        ProtoError::InvalidParameter { param } => {
            reply(out, 501, [5, 5, 4], &format!("Invalid parameter {param}"))
        }
        ProtoError::UnsupportedParameter { param } => reply(
            out,
            504,
            [5, 5, 4],
            &format!("Unsupported parameter {param}"),
        ),
        ProtoError::ResponseTooLong => reply(out, 500, [5, 5, 6], "Line too long"),
        _ => reply(out, 500, [5, 5, 1], "Invalid command"),
    }
}
