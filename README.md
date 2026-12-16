# mail2files

An SMTP gateway that stores incoming mail and its attachments into a list of
pluggable **targets**. A typical use is a network scanner that sends scans
by mail: mail2files accepts them and drops the PDFs into one or more
directories, while keeping every mail in a plain trail folder from which it
refills any target after an outage.

- Small SMTP server (ESMTP with SIZE and PIPELINING), built on the protocol
  parser [`smtp-proto`](https://crates.io/crates/smtp-proto) and the MIME
  parser [`mail-parser`](https://crates.io/crates/mail-parser).
- **Trails first:** every mail is stored durably in one or more trails
  (one plain `.eml` file per mail) *before* it is acknowledged with `250`.
- **Targets second:** attachments are then delivered to all other targets
  (for example directories), decoupled from the SMTP reply.
- **Refill:** a reconcile worker compares the trails with the targets and
  writes what is missing, for example after an outage. It keeps no state
  of its own: the files are the state. A dry run shows what it would
  write.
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
| `--listen <ADDR>` | Override `server.listen` |
| `reconcile [--dry-run] [--all \| --window <DURATION>]` | Run one reconcile pass and exit; `--dry-run` only lists what would be written (see *Reconcile semantics*). Without `--dry-run` it needs the service to be stopped (the state directory is locked while it runs). |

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
   Failures trigger the reconcile worker.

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
| `state_dir` | `/var/lib/mail2files` | Sequence counter and ids of rejected mails |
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
| `window` | `7d` | Mails of this age or younger are checked against the targets in each pass; `"all"` checks every mail |

### `[[target]]` — common keys

Targets form an ordered list. Every entry has:

| Key | Meaning |
|---|---|
| `name` | Unique name (letters, digits, `-`, `_`, `.`) |
| `type` | Target type, e.g. `trail` or `path` |
| `refill` | `true` (default) or `false`: whether the reconcile worker fills this target — not for trails |

All other keys belong to the target type.

Target root directories are **never created** by mail2files. If a network
share is not mounted, the target is reported as unavailable instead of
silently writing into the empty mount point.

### Type `trail`

A flat folder with one file per mail,
`[YYYY-MM-DD] [HH-MM-SS] [NNNN] scan.eml`, holding the raw message as
received. Nothing else is stored there. Files of older versions without
sequence number (`[YYYY-MM-DD] [HH-MM-SS] scan.eml`) are read as well;
other files in the folder are ignored. At least one trail is required.

| Key | Default | Meaning |
|---|---|---|
| `path` | — | Root directory (absolute, must exist) |
| `fsync` | `true` | Sync files and directories after writing |

### Type `path`

Stores the attachments of each mail.

| Key | Default | Meaning |
|---|---|---|
| `path` | — | Root directory (absolute, must exist) |
| `layout` | `{year}/[{date}] [{time}] [{seq}] {filename}` | Relative path of each file |
| `filter` | `[]` (all) | Extensions (`"pdf"`) or MIME types (`"application/pdf"`, `"image/*"`) |
| `fsync` | `true` | Sync files and directories after writing |
| `allow_ambiguous_layout` | `false` | Force a layout that does not produce unique names (see below) |

Attachment names are sanitized: characters that are invalid on common
file systems (including SMB shares) are replaced, leading dots and trailing
dots and spaces are removed, names are limited to 150 bytes (the extension
is kept), and names that differ only in case get a suffix such as
`scan (2).pdf`. Every file is written to a hidden temporary file in the
same folder and appears under its name only when it is complete, so a
failed write never leaves an empty or cut-off file behind. On file systems
without hard links (some SMB/CIFS shares) new files are created by
check-and-rename; a warning is logged once.

Existing files are never deleted, and overwritten in one case only: a
file under an attachment's name (its own sequence number; for a mail of an
older version without one, any) that holds a
strict beginning of the attachment, that is an empty or cut-off file left
by an earlier failed write, is replaced in place by the complete file from
the trail. A file of any other content is left as it is. Writing a mail
into a trail likewise replaces an incomplete copy of that mail.

Layout placeholders: `{year}`, `{month}`, `{day}`, `{date}` (`YYYY-MM-DD`),
`{time}` (`HH-MM-SS`), `{seq}` (`NNNN`), `{id}`, `{filename}`, `{stem}`,
`{ext}`. Directory parts may use placeholders too, so a layout like
`Scans-{year}/[{date}] [{time}] [{seq}] {filename}` starts a new folder
every year. The file name part must contain `{filename}` (or `{stem}`).

**Presence.** An attachment counts as present when a file with its
rendered name exists, or a file whose name differs only in the four digits
of the sequence number **and** whose content is identical. Older versions
numbered every attachment separately, and their trails have no number at
all; this rule recognises their files, so nothing is stored twice, while a
different mail of the same second with an attachment of the same name is
still stored. A mail from a trail without sequence number that is missing
in a target is written with `0000`. If `{seq}` appears in a directory part
of the layout, only the exact name counts. Names are compared after
sanitizing (see above); attachments whose names the old version wrote
unsanitized are not recognised — the dry run shows them.

The layout must produce unique names: somewhere in the path it needs
`{id}`, or the date (`{date}`, or `{year}`, `{month}` and `{day}`),
`{time}` and `{seq}`. `--check-config` rejects other layouts. Setting
`allow_ambiguous_layout = true` forces them anyway: a name clash with a
file of different content is then resolved by appending the Unix time in
milliseconds as hex to the stem (`scan-19b2f1c3a80.pdf`). Such a target
cannot tell which mails it holds; every pass stores the mails of the
window again (identical files are recognised and kept).

## Reconcile semantics

mail2files keeps no delivery state. The trails hold the mails, the
targets hold the files, and a reconcile pass compares the two. A pass runs
at start, at the configured interval, after a failed delivery, and when an
unavailable target comes back.

1. **Trails fill each other.** Every mail present in any reachable trail is
   copied, under the same file name, into the reachable trails that lack
   it. This always covers all mails.
2. **Targets get what they lack.** For every mail in the window
   (`reconcile.window`, default the last 7 days; newest first) and every
   target with `refill = true`, mail2files works out which files the
   target should hold and writes those that are missing (see *Presence*
   above), and replaces incomplete files. Nothing is ever deleted, so a
   file removed, moved or renamed in a target within the window is
   written again. If the trails disagree, the longest copy of a mail is
   the source, so an incomplete trail file is never delivered.
3. **Dry run.** `mail2files reconcile --dry-run` runs the same pass but
   only prints every write it would do (`would write <target> <mail>
   <path>`; a replaced incomplete file is marked `repair`) and a summary. `--all` checks every mail in the trails instead
   of the window, `--window 30d` another window. Use it before the first
   start on existing folders to see that existing files are recognised.

A mail the MIME parser cannot handle is kept in the trails but not
delivered to other targets. A mail that fails (for example because the
target rejects its file name) is logged and skipped; the pass continues
and tries it again next time. A target that times out, or fails five mails
in a row, is skipped for the rest of the pass. A pass that exceeds
`run_timeout` is aborted and re-queued; since the newest mails come first,
the most recent outage is handled first (after the trails have filled each
other, which comes first in every pass).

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
host; set it (`timedatectl set-timezone`) before the first start. In a
container set `TZ` (for example `-e TZ=Europe/Berlin`), otherwise names are
in UTC and do not line up with those of an older version.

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

No import is needed. Point a `trail` target at the old trail folder: its
`[YYYY-MM-DD] [HH-MM-SS] scan.eml` files are read as they are, new mails
are added next to them, and other files there are ignored.

Older versions wrote attachments flat into each folder as
`[YYYY-MM-DD] [HH-MM-SS] [NNNN] name`. To keep that naming, use the
layout `[{date}] [{time}] [{seq}] {filename}`; to start one folder per
year, use for example `Scans-{year}/[{date}] [{time}] [{seq}] {filename}`.
Before the first start, check with
`mail2files reconcile --dry-run --all` that the existing files are
recognised: it should list only real gaps.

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
        // Must be idempotent: the reconcile worker may store a mail again.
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
Implementing `Target::missing` lets the reconcile worker (and its dry
run) see which parts of a mail a target lacks; without it, every mail of
the window is stored again, so `store` must recognise what it already
holds. A target never deletes existing objects and overwrites only an
incomplete copy of the very same content.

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
