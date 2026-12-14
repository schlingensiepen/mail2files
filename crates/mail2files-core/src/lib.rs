//! Core of mail2files.
//!
//! mail2files accepts mail over SMTP, writes every accepted mail first into
//! one or more *trails* (journals), and then delivers it to any number of
//! further *targets* (for example a directory). A background reconcile
//! worker uses the trails to refill targets after outages.
//!
//! Target types are plugins: a crate implements [`Target`] (or [`Journal`]
//! for a trail-like type), wraps it in a [`TargetFactory`] and registers it in
//! a [`Registry`] under its `type` name. Binaries decide which target types
//! they offer by registering factories before building the [`Service`].

pub mod config;
mod counter;
pub mod durations;
mod engine;
pub mod fsutil;
mod import;
pub mod layout;
pub mod mail;
pub mod net;
mod reconcile;
pub mod record;
mod service;
mod smtp;
mod state;
pub mod target;

#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod smtp_tests;
#[cfg(test)]
mod testutil;

pub use async_trait::async_trait;
pub use config::{Backfill, Config, ConfigError, RefillMode};
pub use import::ImportReport;
pub use layout::Layout;
pub use mail::{Attachment, Envelope, Mail, MailId};
pub use reconcile::ReconcileReport;
pub use record::{MailRecord, Receipt, ReceiptSource};
pub use service::{BoundService, Service};
pub use target::{
    Journal, Registry, ShrinkPolicy, Target, TargetError, TargetFactory, TargetInstance,
    parse_params,
};
pub use toml;
