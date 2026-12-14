# mail2files

An SMTP gateway that stores incoming mail and its attachments into a list of
pluggable **targets**. A typical use is a network scanner that sends scans
by mail: mail2files accepts them and drops the PDFs into one or more
directories, while keeping a complete journal from which it can refill any
target after an outage.

- Small SMTP server (ESMTP with SIZE and PIPELINING), built on the protocol
  parser [`smtp-proto`](https://crates.io/crates/smtp-proto) and the MIME
  parser [`mail-parser`](https://crates.io/crates/mail-parser).
- **Trails first:** every mail is stored durably in one or more trails
  (`.eml` plus a JSON record) *before* it is acknowledged with `250`.
- **Targets second:** attachments are then delivered to all other targets
  (for example directories), decoupled from the SMTP reply.
- **Refill:** a reconcile worker uses the trails to fill targets that were
  unavailable, keeps several trails in sync, and shrinks size-limited
  targets safely.
- **Plugins:** target types are Rust crates. Derived binaries add their own
  types in a separate repository without touching this one.

License: Apache-2.0.

## Quickstart

```sh
cargo build --release
mkdir -p /srv/mail2files/trail /srv/scans
cp examples/mail2files.toml /etc/mail2files/mail2files.toml   # then edit
target/release/mail2files --config /etc/mail2files/mail2files.toml --check-config
target/release/mail2files --config /etc/mail2files/mail2files.toml
```

Command line:

| Option | Meaning |
|---|---|
| `-c, --config <FILE>` | Configuration file (default `/etc/mail2files/mail2files.toml`, env `MAIL2FILES_CONFIG`) |
| `--check-config` | Validate the configuration and exit (exit code 2 on errors) |
| `--reconcile-now` | Run one reconcile pass and exit |
| `--listen <ADDR>` | Override `server.listen` |
| `import-trail <DIR> [--no-mark-delivered]` | Import a trail of an older mail2files version (see below) |

Logging goes to stderr; the level is set with `MAIL2FILES_LOG`
(for example `MAIL2FILES_LOG=debug`).

## How a mail is processed

1. The SMTP session receives the complete message (size limit
   `server.max_message_size`, optional client network allow-list).
2. The mail gets an id `YYYY-MM-DD_HH-MM-SS_NNNN` (local time plus a
   sequence number that survives restarts).
3. The mail is written to **all trails**. As soon as
   `acceptance.min_trails` succeeded, the client gets
   `250 Ok: queued as <id>`; slower trails finish in the background.
   Otherwise the client gets `451` (temporary failure, it may retry); the
   id is remembered as rejected (`state_dir/rejected.json`, kept for at
   least 24 hours and as long as any copy remains) and every copy is
   removed, including copies that a hanging trail writes late. While the
   acceptance of a mail is undecided, the reconcile worker leaves it
   alone. If an id is already used by a
   different mail (for example after the counter state was lost), nothing
   is overwritten and the mail gets a new id.
4. In the background, the attachments are delivered to every other target.
   Each success is recorded as a **receipt** in the trail records. Failures
   trigger the reconcile worker.

## Configuration

The configuration is a TOML file. Environment variables override single
settings: `MAIL2FILES_LISTEN`, `MAIL2FILES_HOSTNAME`, `MAIL2FILES_STATE_DIR`,
`MAIL2FILES_MAX_MESSAGE_SIZE`. Unknown keys are rejected everywhere.
Durations are written like `30s`, `15m`, `1h30m`, `7d`, `2w`; sizes like
`32 MiB` or `10 GiB`.

### `[server]`

| Key | Default | Meaning |
|---|---|---|
| `listen` | `0.0.0.0:2525` | Listen address |
| `hostname` | `mail2files` | Name in the SMTP greeting |
| `max_message_size` | `32 MiB` | Largest accepted message |
| `allowed_networks` | `[]` (all) | Allowed client networks in CIDR notation |
| `state_dir` | `/var/lib/mail2files` | Sequence counter and target bookkeeping |
| `idle_timeout` | `5m` | Idle timeout of a session |
| `max_connections` | `32` | Concurrent sessions |
| `max_connections_per_ip` | `8` | Concurrent sessions per client address |
| `data_timeout` | `10m` | Upper bound for receiving the data of one mail |
| `session_timeout` | `30m` | Upper bound for a whole session |

### `[acceptance]`

| Key | Default | Meaning |
|---|---|---|
| `min_trails` | `1` | Trails that must store a mail before `250` |

### `[reconcile]`

| Key | Default | Meaning |
|---|---|---|
| `interval` | `15m` | Regular reconcile pass |
| `probe_interval` | `1m` | Availability checks; a target that comes back triggers a pass |
| `op_timeout` | `30s` | Timeout of one target operation |
| `run_timeout` | `10m` | Upper bound of a pass; an aborted pass is re-queued |
| `on_startup` | `true` | Run a pass after start |
| `max_pending_per_target` | `4` | Operations per target that may hang at once before the target counts as unavailable |

### `[[target]]` — common keys

Targets form an ordered list. Every entry has:

| Key | Meaning |
|---|---|
| `name` | Unique name (letters, digits, `-`, `_`, `.`). Receipts refer to it — renaming a target makes it a new target. |
| `type` | Target type, e.g. `trail` or `path` |
| `refill` | `undelivered` (default), `missing` or `none` — not for trails |
| `backfill` | `none` (default), a duration such as `30d`, or `all` — not for trails |

All other keys belong to the target type.

Target root directories are **never created** by mail2files. If a network
share is not mounted, the target is reported as unavailable instead of
silently writing into the empty mount point.

### Type `trail`

Stores `<path>/<YYYY>/<id>.eml` and `<path>/<YYYY>/<id>.json` (metadata and
receipts). At least one trail is required.

| Key | Default | Meaning |
|---|---|---|
| `path` | — | Root directory (absolute, must exist) |
| `fsync` | `true` | Sync files and directories after writing |
| `allow_ambiguous_layout` | `false` | Force a layout that does not produce unique names (see below) |

### Type `path`

Stores the attachments of each mail.

| Key | Default | Meaning |
|---|---|---|
| `path` | — | Root directory (absolute, must exist) |
| `layout` | `{year}/[{date}] [{time}] [{seq}] {filename}` | Relative path of each file |
| `filter` | `[]` (all) | Extensions (`"pdf"`) or MIME types (`"application/pdf"`, `"image/*"`) |
| `max_size` | — | Shrink the target above this size |
| `max_age` | — | Remove mails older than this |
| `fsync` | `true` | Sync files and directories after writing |
| `allow_ambiguous_layout` | `false` | Force a layout that does not produce unique names (see below) |

Attachment names are sanitized: characters that are invalid on common
file systems (including SMB shares) are replaced, leading dots and trailing
dots and spaces are removed, names are limited to 150 bytes (the extension
is kept), and names that differ only in case get a suffix such as
`scan (2).pdf`. An existing file with different content is never
overwritten; it counts as modified by the user (see *Reconcile
semantics*). On file systems without hard links (some SMB/CIFS shares)
new files are created by check-and-rename; a warning is logged once.

Layout placeholders: `{year}`, `{month}`, `{day}`, `{date}` (`YYYY-MM-DD`),
`{time}` (`HH-MM-SS`), `{seq}` (`NNNN`), `{id}`, `{filename}`, `{stem}`,
`{ext}`. Directory parts may use placeholders too, so a layout like
`Scans-{year}/[{date}] [{time}] [{seq}] {filename}` starts a new folder
every year. The file name part must contain `{filename}` (or `{stem}`).

The layout must produce unique names: somewhere in the path it needs
`{id}`, or the date (`{date}`, or `{year}`, `{month}` and `{day}`),
`{time}` and `{seq}`. That is how mail2files maps files back to their
mails. `--check-config` rejects other layouts. Setting
`allow_ambiguous_layout = true` forces them anyway: a name clash with a
file of different content is then resolved by appending the Unix time in
milliseconds as hex to the stem (`scan-19b2f1c3a80.pdf`). Such a target
cannot verify presence (refill mode `missing` stores again) and cannot
shrink (`max_size` and `max_age` are rejected).

Files named like the default layout
(`[YYYY-MM-DD] [HH-MM-SS] [NNNN] name`) are always recognised.

## Reconcile semantics

A reconcile pass runs at start, at the configured interval, after a failed
delivery, and when an unavailable target comes back.

1. **Trails fill each other.** Every mail present in any reachable trail is
   copied into the reachable trails that lack it; their receipts are merged.
2. **Targets are refilled from the trails**, per target `refill` mode:
   - `undelivered` — store every mail without a receipt for this target.
     A file you delete from the target later is **not** restored.
   - `missing` — additionally restore mails that are no longer completely
     present in the target (for `path`: every expected file with the
     expected size), even if they were delivered before. Mails imported
     from an older version are not checked.
   - `none` — never refill.

   Mails without a receipt are handled first, oldest first; the audit of
   mode `missing` follows newest first and uses at most half of
   `run_timeout` per pass; on very large archives the oldest mails may not
   be audited in every pass.

   If a target holds a file of the mail with different content (for
   example a PDF that a user edited in place), it is left alone and the
   mail counts as delivered (`modified` receipt); it is neither a failure
   nor restored later.

   A mail the MIME parser cannot handle is kept in the trails
   (`parse_failed` in its record) but not delivered to other targets.

   Presence of some files never counts as delivered: a mail without a
   receipt is stored again. Stores are idempotent and complete partly
   present mails (for example after a crash between two attachments).
   Receipts are written right after each delivery, so an interrupted pass
   loses no work. Targets are refilled concurrently. A mail that fails
   (for example because the target rejects its file name) is logged and
   skipped; the pass continues and tries it again next time. A target that
   times out, or fails five mails in a row, is skipped for the rest of the
   pass.
3. **Backfill** limits how far back a target is filled, measured from the
   moment the target first appeared in the configuration: `none` only takes
   mails received afterwards, `30d` also the 30 days before, `all` the
   complete trail.
4. **Shrinking** (`max_size`, `max_age`) removes the oldest mails of a
   target, but only mails that are in a trail **and** confirmed by at least
   one other target that does not shrink. Removed mails are marked in the
   receipts and never refilled into that target. Shrinking runs after the
   refills and also when some mails failed to refill.

Every target operation runs with a timeout and a bounded number of pending
operations per target, so a hanging mount affects only its own target. A
thread blocked inside the kernel cannot be cancelled; it is abandoned and
the target counts as unavailable until it answers again.

## Operation

**Foreground:** `mail2files --config mail2files.toml` runs in the
foreground and logs to stderr (`MAIL2FILES_LOG=debug` for more detail);
stop it with Ctrl-C or SIGTERM. This is enough for a quick test or for
any process supervisor.

**systemd:** every release has a static Linux binary
(`mail2files-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz`, with a SHA-256
file). As root:

```sh
tar xzf mail2files-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz
cd mail2files-vX.Y.Z-x86_64-unknown-linux-musl
./install.sh                      # binary, unit, service user, example config
cp /etc/mail2files/mail2files.toml.example /etc/mail2files/mail2files.toml
$EDITOR /etc/mail2files/mail2files.toml
mail2files --check-config
systemctl enable --now mail2files
journalctl -u mail2files -f
```

The unit (`packaging/systemd/mail2files.service`) runs the binary as the
unprivileged user `mail2files` (created via `systemd-sysusers`) with
`Type=notify`: it reports readiness and its status (`systemctl status`),
validates the configuration before every start, restarts after a crash,
and has a watchdog (`WatchdogSec=60s`; the service sends a keep-alive
every 30 s). Logs go to the journal without duplicate timestamps. Port 25
can be bound via `CAP_NET_BIND_SERVICE`. The target directories must be
writable for the user `mail2files`, for example with an access ACL plus a
default ACL so that folders mail2files creates stay usable for others:
`setfacl -m u:mail2files:rwx -m d:u:mail2files:rwx /srv/scans`. Files are
created with mode 0644 owned by `mail2files`; to let a shared group edit
or delete them, add `UMask=0002` in a drop-in and use a setgid group
directory. The unit sets `MAIL2FILES_STATE_DIR`, which takes precedence over
`server.state_dir`.

Local changes to the unit belong into a drop-in (`systemctl edit
mail2files`); `install.sh` replaces the unit on every update. In containers
that do not allow the sandboxing options (for example some unprivileged
LXC containers, start fails with status 226/NAMESPACE), disable them in a
drop-in: `ProtectSystem=no`, `ProtectHome=no`, `PrivateTmp=no`. If the
service listens on a port above 1023, `AmbientCapabilities=` can be
cleared.

Mail ids, file names and `{year}` folders use the local time zone of the
host; set it (`timedatectl set-timezone`) before the first start.

Updating means installing a newer archive and
`systemctl restart mail2files`.

**Container:**

```sh
docker build -t mail2files .
docker run -d -p 2525:2525 \
  -v /etc/mail2files/mail2files.toml:/etc/mail2files/mail2files.toml:ro \
  -v mail2files-state:/var/lib/mail2files \
  -v /srv/mail2files:/srv/mail2files \
  mail2files
```

The process runs as an unprivileged user (UID 10001); mounted target
directories must be writable for it. Inside the container the configuration
should listen on port 2525.

### Migrating from an older version

Older versions wrote `[YYYY-MM-DD] [HH-MM-SS] scan.eml` files (the
earliest ones maildir files named `<unix seconds>.M…P…Q….<host>`) into a
trail folder. Import them once, as the service user, so the trail files
belong to it:

```sh
runuser -u mail2files -- mail2files --config /etc/mail2files/mail2files.toml \
    import-trail /old/trail
```

`import-trail` refuses to run as root unless `--allow-root` is given. It
lists every file it does not recognise; those are not imported.

The imported mails are marked as delivered to all configured targets (use
`--no-mark-delivered` to have them delivered again). Repeating the import
is harmless. Attachment files written by older versions are recognised by
the `path` type and are not duplicated.

Older versions wrote attachments flat into each folder as
`[YYYY-MM-DD] [HH-MM-SS] [NNNN] name`. To keep that naming, use the
layout `[{date}] [{time}] [{seq}] {filename}`; to start one folder per
year, use for example `Scans-{year}/[{date}] [{time}] [{seq}] {filename}`.
Older versions counted `NNNN` per attachment, mail2files counts per mail;
names stay unique because they also contain the attachment name.

## Building a derived binary in a separate repository

The workspace is a library first: `mail2files` exposes the complete
application (`mail2files::app::main_with`) and the built-in target types
(`mail2files::builtin_registry()`); `mail2files::core` contains the plugin
API. A derived binary adds its own target types and calls the same entry
point that the `mail2files` binary uses.

`Cargo.toml` of the derived repository:

```toml
[package]
name = "mail2files-example"
version = "0.1.0"
edition = "2024"
license = "Apache-2.0"

[dependencies]
mail2files = { git = "https://github.com/schlingensiepen/mail2files", tag = "v0.1.0" }
serde = { version = "1", features = ["derive"] }
```

`src/main.rs`:

```rust
use std::{process::ExitCode, sync::Arc};

use mail2files::core::{
    Mail, Target, TargetError, TargetFactory, TargetInstance, async_trait, parse_params, toml,
};

struct ExampleTarget {
    endpoint: String,
}

#[async_trait]
impl Target for ExampleTarget {
    async fn probe(&self) -> Result<(), TargetError> {
        Ok(())
    }

    async fn store(&self, mail: &Mail) -> Result<(), TargetError> {
        // Must be idempotent: the same mail may be stored again after a lost receipt.
        for attachment in mail.attachments() {
            println!("{} -> {}: {}", mail.id(), self.endpoint, attachment.filename);
        }
        Ok(())
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    endpoint: String,
}

struct ExampleFactory;

impl TargetFactory for ExampleFactory {
    fn is_journal(&self) -> bool {
        false
    }

    fn create(&self, _name: &str, params: toml::Table) -> Result<TargetInstance, String> {
        let p: Params = parse_params(params)?;
        Ok(TargetInstance::Target(Arc::new(ExampleTarget { endpoint: p.endpoint })))
    }
}

fn main() -> ExitCode {
    let mut registry = mail2files::builtin_registry();
    registry.register("example", Arc::new(ExampleFactory));
    mail2files::app::main_with(registry)
}
```

The new type is then available as `[[target]] type = "example"`, together
with `trail` and `path`. `Registry::register` panics if the type name is
taken (use `Registry::replace` to override a built-in type deliberately).
Implementing `Target::contains` enables refill mode `missing`;
`shrink_policy`, `usage` and `remove` enable shrinking. A store that finds
a different object under its name must return `TargetError::Conflict`
instead of overwriting it.

## Development

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all
cargo deny check        # licenses, advisories, sources
```

Minimum supported Rust version: 1.98 (required by `mail-parser`).

Workspace layout:

| Crate | Content |
|---|---|
| `crates/mail2files-core` | Configuration, plugin API, SMTP server, acceptance, reconcile worker |
| `crates/mail2files-target-trail` | Target type `trail` |
| `crates/mail2files-target-path` | Target type `path` |
| `crates/mail2files` | Application entry point (library) and the `mail2files` binary |

STARTTLS and SMTP authentication are not implemented yet; run mail2files in
a trusted network and restrict clients with `allowed_networks`.
