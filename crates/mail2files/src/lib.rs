//! mail2files: an SMTP gateway that writes every accepted mail into one or
//! more trails and delivers it to further targets, refilling them from the
//! trails after outages.
//!
//! This crate is both the `mail2files` binary and the entry point for
//! **derived binaries** that add their own target types. A derived binary
//! lives in its own repository, depends on this crate and needs only a few
//! lines:
//!
//! ```no_run
//! use std::{process::ExitCode, sync::Arc};
//!
//! use mail2files::core::{
//!     Mail, Registry, Target, TargetError, TargetFactory, TargetInstance, async_trait,
//!     parse_params, toml,
//! };
//!
//! /// A target that only logs what it would store.
//! struct LogTarget;
//!
//! #[async_trait]
//! impl Target for LogTarget {
//!     async fn probe(&self) -> Result<(), TargetError> {
//!         Ok(())
//!     }
//!     async fn store(&self, mail: &Mail) -> Result<(), TargetError> {
//!         println!("{}: {} attachment(s)", mail.id(), mail.attachments().len());
//!         Ok(())
//!     }
//! }
//!
//! #[derive(serde::Deserialize)]
//! #[serde(deny_unknown_fields)]
//! struct LogParams {}
//!
//! struct LogFactory;
//!
//! impl TargetFactory for LogFactory {
//!     fn is_journal(&self) -> bool {
//!         false
//!     }
//!     fn create(&self, _name: &str, params: toml::Table) -> Result<TargetInstance, String> {
//!         let _: LogParams = parse_params(params)?;
//!         Ok(TargetInstance::Target(Arc::new(LogTarget)))
//!     }
//! }
//!
//! fn main() -> ExitCode {
//!     let mut registry: Registry = mail2files::builtin_registry();
//!     registry.register("log", Arc::new(LogFactory));
//!     mail2files::app::main_with(registry)
//! }
//! ```

pub mod app;

/// The core library: configuration, plugin API, mail types.
pub use mail2files_core as core;
/// The built-in `path` target type.
pub use mail2files_target_path as target_path;
/// The built-in `trail` target type.
pub use mail2files_target_trail as target_trail;

use mail2files_core::Registry;

/// A registry with the built-in target types `trail` and `path`.
pub fn builtin_registry() -> Registry {
    let mut registry = Registry::new();
    mail2files_target_trail::register(&mut registry);
    mail2files_target_path::register(&mut registry);
    registry
}
