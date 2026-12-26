# Changelog

All notable changes to this project are documented in this file. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## Versioning

The crates follow [Semantic Versioning](https://semver.org/). From 1.0
on, only a major release (`1.x` → `2.0`) may change the public API,
including the plugin API in `mail2files::core`; minor and patch releases
stay compatible. Derived binaries should pin a release
tag. The configuration file format and the on-disk formats of the trails
follow the same rule; incompatible changes are listed here.

## [1.0.0] — 2026-12-26

First stable release. Same code as 0.9.3; it has run in production as a
replacement for an earlier gateway, with every attachment verified
byte-identical in all targets.

## [0.9.3] — 2026-12-16

Names are derived from the mail alone and are unique by construction.
Incompatible with the trail and target names of all earlier versions:
their files are ignored and never touched.

### Changed

- Mail ids are the instant of acceptance in UTC with milliseconds plus the
  first 8 hex digits of the SHA-256 of the message:
  `YYYY-MM-DD_HH-MM-SS.mmmZ_hhhhhhhh`. The sequence counter and its state
  file are gone. No two ids have the same local time to the millisecond
  (also in the hour repeated at the end of daylight saving time); within
  a run, ids increase. The hash keeps names unique even if an instant
  repeats, for example after a restart with the clock set back while the
  trail holding the last mail is unreachable.
- Trail file names: `[YYYY-MM-DD] [HH-MM-SS.mmmZ] [hhhhhhhh] scan.eml`. The
  message is stored unchanged. A copy that does not match the hash in its
  name is never used; an incomplete one is replaced from a good copy, any
  other is reported (`damaged trail copies`). Every other file in a trail
  folder, including trails of earlier versions, is ignored.
- Layouts: new placeholders `{ms}` and `{hash}`; a layout must contain the
  date, `{time}`, `{ms}` and `{hash}` (or `{id}`). Default
  `{year}/[{date}] [{time}.{ms}] [{hash}] {filename}`. `{seq}` is gone.
  An attachment is present exactly when its file exists; files of other
  names are never touched.
- New `server.time_zone` (default: system): the zone of the local date and
  time in file names, so the service and a `reconcile` started elsewhere
  render the same names.
- A layout with `{stem}` must also contain `{ext}`.
- The reconcile report lists `damaged_trail_copies`.
- A `rejected.json` that cannot be read is reported instead of silently
  ignored.

## [0.9.2] — 2026-12-16

### Changed

- Incomplete files are repaired. A file in a `path` target under an
  attachment's name that holds a strict
  beginning of the attachment (empty or cut off by an earlier failed
  write) is replaced in place by the complete file, via a temporary file
  and rename. A mail with a sequence number repairs only its own file
  name, never a file of another mail of the same second; a mail of an
  older version without one repairs a file with any sequence number. The
  dry run marks these writes `repair`. Files of any other
  content are still never touched, and nothing is ever deleted.
- Writing a mail into a trail replaces an incomplete copy of that mail
  (the reconcile worker does not search the trails for such copies; see
  the next point).
- The reconcile worker reads a mail from every trail that holds it and
  uses the longest copy, so an incomplete trail file is never delivered.

## [0.9.1] — 2026-12-14

The trail becomes a plain folder of mails, and the reconcile worker keeps
no state of its own: it compares the trails with the targets and writes
what is missing.

### Changed

- Trail format: one flat file per mail,
  `[YYYY-MM-DD] [HH-MM-SS] [NNNN] scan.eml`; no year folders, no JSON
  records. Trails of older versions (`[YYYY-MM-DD] [HH-MM-SS] scan.eml`)
  are read in place.
- Reconcile: no receipts. For every mail in `reconcile.window` (default
  7 days) each target is asked which files it lacks; those are written.
  A file counts as present under the mail's own name, or under another
  sequence number with identical content, so attachments stored by older
  versions are recognised and a different mail of the same second is not
  mistaken for one already stored.
- Target option `refill` is now `true` or `false`.
- Plugin API: `Target::missing` replaces `Target::contains`; `Journal`
  has no record methods any more; `MailId` can be a legacy id without
  sequence number.

### Added

- `mail2files reconcile [--dry-run] [--all | --window <DURATION>]`:
  one pass, or a dry run that lists every write it would do.
- `reconcile.window`.
- The state directory is locked while the service runs; a one-shot
  `mail2files reconcile` that writes refuses to run beside it.

### Removed

- `import-trail` (old trails are read in place), `--reconcile-now` (use
  `mail2files reconcile`), `backfill`, shrinking (`max_size`, `max_age`).

### Fixed

- `install.sh` creates `/var/lib/mail2files` before the first start.
- README: `allow_ambiguous_layout` belongs to the `path` type.

## [0.9.0] — 2026-12-14

Feature complete for 1.0; released for a trial run.

### Changed

- Target type `path`: a layout counts as unique if the id parts appear
  anywhere in its relative path, not only in the file name (for example
  `{year}/{month}/{day}/[{time}] [{seq}] {filename}`). Files are matched
  by their whole relative path.

### Added

- Target type `path`: `allow_ambiguous_layout` forces a layout without
  unique names; clashes get a hex Unix millisecond suffix.
- `Layout::parse_allow_ambiguous`, `Layout::is_unique` and
  `Layout::match_path`.
- Release archives with a static Linux binary (musl), the systemd unit,
  a sysusers file, `install.sh` and the example configuration.
- systemd watchdog (`WatchdogSec=60s`) and status messages.
- Logs without ANSI colours when stderr is not a terminal, and without
  timestamps under the journal.
- `import-trail` imports maildir files of the earliest versions, lists
  unrecognised files and refuses to run as root without `--allow-root`.
- `install.sh` never writes the live configuration; `TimeoutStopSec=90`.

## [0.1.0] — 2026-12-14

### Added

- SMTP server with SIZE, PIPELINING, 8BITMIME, SMTPUTF8 and enhanced
  status codes, message size limit and client network allow-list.
- Acceptance flow: trails are written before `250`; `451` and rollback if
  fewer than `acceptance.min_trails` trails succeed.
- Mail ids `YYYY-MM-DD_HH-MM-SS_NNNN` with a sequence counter that survives
  restarts (re-seeded from the trails if the state is lost).
- Target type `trail`: raw mail plus JSON record with receipts.
- Target type `path`: attachments with configurable layout, filter by
  extension or MIME type, shrinking by size or age; recognises files of
  older versions.
- Reconcile worker: trails fill each other, refill modes `undelivered`,
  `missing` and `none`, backfill for newly added targets, safe shrinking,
  per-operation timeouts, bounded pending operations per target, run
  watchdog, coalesced triggers (start, interval, failure, target back).
- Plugin API (`Target`, `Journal`, `TargetFactory`, `Registry`) and the
  reusable application entry point `mail2files::app::main_with`.
- CLI: `--check-config`, `--reconcile-now`, `--listen`, `import-trail` for
  trails of older versions.
- systemd unit, Dockerfile, example configuration, CI with fmt, clippy,
  tests, MSRV check and cargo-deny.
- Robustness: acknowledgement as soon as `min_trails` succeeded; rejected
  mails are tombstoned and removed from all trails; id conflicts are
  detected and retried instead of overwriting; refill never trusts partial
  presence (`Target::contains` replaces id-level inventories); per-mail
  refill errors no longer block a target; receipts are persisted per
  delivery and targets are refilled concurrently; unique temporary files;
  per-client session limit and DATA deadline; sanitized names limited to
  150 bytes; validation of shared or nested target paths.
- Tombstones of rejected mails are kept for at least 24 hours and while
  copies remain; mails under acceptance are skipped by reconcile; stray
  copies after an id conflict are removed; trail and path writes never
  replace existing files; files edited in a target produce a `modified`
  receipt instead of failures; undelivered mails are refilled before the
  `missing` audit, which runs newest first within a time budget;
  unparsable mails are kept but not delivered; session deadline; stale
  temporary files are removed by target maintenance.
