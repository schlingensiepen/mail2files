# Changelog

All notable changes to this project are documented in this file. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## Versioning

The crates follow [Semantic Versioning](https://semver.org/). While the
version is `0.x`, a minor release (`0.1` → `0.2`) may change the public
API, including the plugin API in `mail2files::core`; patch releases
(`0.1.0` → `0.1.1`) stay compatible. Derived binaries should pin a release
tag. The configuration file format and the on-disk formats of the trails
follow the same rule; incompatible changes are listed here.

## [Unreleased]

### Fixed

- `install.sh` creates `/var/lib/mail2files`, so `import-trail` works
  before the first start of the service.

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
