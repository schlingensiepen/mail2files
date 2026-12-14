//! The command line application, reusable by derived binaries.

use std::{
    ffi::OsString,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Parser, Subcommand};
use mail2files_core::{Config, Registry, Service};
use tracing::{error, info};

/// Exit code for configuration errors.
pub const EXIT_CONFIG: u8 = 2;
/// Exit code for runtime failures.
pub const EXIT_FAILURE: u8 = 1;

/// Default location of the configuration file.
pub const DEFAULT_CONFIG: &str = "/etc/mail2files/mail2files.toml";

#[derive(Debug, Parser)]
#[command(
    name = "mail2files",
    version,
    about = "SMTP gateway that stores incoming mail into pluggable targets"
)]
struct Cli {
    /// Configuration file (TOML).
    #[arg(short, long, env = "MAIL2FILES_CONFIG", default_value = DEFAULT_CONFIG)]
    config: PathBuf,

    /// Check the configuration and exit.
    #[arg(long)]
    check_config: bool,

    /// Run one reconcile pass and exit.
    #[arg(long, conflicts_with = "check_config")]
    reconcile_now: bool,

    /// Override `server.listen`.
    #[arg(long)]
    listen: Option<SocketAddr>,

    /// Allow `import-trail` as root (its files then belong to root).
    #[arg(long)]
    allow_root: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Import a trail written by an older mail2files version
    /// (`[YYYY-MM-DD] [HH-MM-SS] scan.eml` files) into the configured trails.
    ImportTrail {
        /// Directory with the old `.eml` files.
        dir: PathBuf,
        /// Do not mark the imported mails as delivered to the other targets.
        /// Without this flag they are marked, so they are not delivered again.
        #[arg(long)]
        no_mark_delivered: bool,
    },
}

/// Runs the application with the process arguments. Returns the exit code.
pub fn main_with(registry: Registry) -> ExitCode {
    main_from(registry, std::env::args_os())
}

/// Runs the application with explicit arguments (first item: program name).
pub fn main_from(registry: Registry, args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() {
                ExitCode::from(EXIT_CONFIG)
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    init_logging();

    let mut config = match load(&cli.config) {
        Ok(config) => config,
        Err(code) => return code,
    };
    if let Some(listen) = cli.listen {
        config.server.listen = listen;
    }

    if cli.check_config {
        return match Service::check(&config, &registry) {
            Ok(()) => {
                println!(
                    "configuration OK: {} target(s), listening on {}",
                    config.targets.len(),
                    config.server.listen
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::from(EXIT_CONFIG)
            }
        };
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cannot start runtime: {e}");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    runtime.block_on(run(cli, config, registry))
}

/// Whether the effective user is root (Linux: from `/proc/self/status`).
fn running_as_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1).map(|e| e == "0"))
        })
        .unwrap_or(false)
}

fn load(path: &Path) -> Result<Config, ExitCode> {
    Config::load(path).map_err(|e| {
        eprintln!("{e}");
        ExitCode::from(EXIT_CONFIG)
    })
}

fn init_logging() {
    use std::io::IsTerminal;
    let filter = tracing_subscriber::EnvFilter::try_from_env("MAIL2FILES_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal());
    // Under systemd the journal adds its own timestamps.
    if std::env::var_os("JOURNAL_STREAM").is_some() {
        let _ = builder.without_time().try_init();
    } else {
        let _ = builder.try_init();
    }
}

/// Sends `WATCHDOG=1` at half the interval systemd asks for
/// (`WatchdogSec=`). The ticks come from the async runtime, so a stalled
/// runtime makes systemd restart the service.
fn spawn_watchdog() {
    let Some(interval) = sd_notify::watchdog_enabled() else {
        return;
    };
    let period = (interval / 2).max(std::time::Duration::from_millis(500));
    info!(?interval, "systemd watchdog enabled");
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(period);
        loop {
            ticker.tick().await;
            let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
        }
    });
}

async fn run(cli: Cli, config: Config, registry: Registry) -> ExitCode {
    let service = match Service::build(config, &registry).await {
        Ok(service) => service,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(EXIT_CONFIG);
        }
    };

    if let Some(Command::ImportTrail {
        dir,
        no_mark_delivered,
    }) = cli.command
    {
        if running_as_root() && !cli.allow_root {
            eprintln!(
                "import-trail creates trail files owned by the user running it; run it as the \
                 service user, for example `runuser -u mail2files -- mail2files import-trail …` \
                 (or pass --allow-root)"
            );
            return ExitCode::from(EXIT_CONFIG);
        }
        return match service.import_legacy_trail(&dir, !no_mark_delivered).await {
            Ok(report) => {
                println!(
                    "imported {}, already present {}, failed {}, unrecognised {}",
                    report.imported,
                    report.skipped,
                    report.failed.len(),
                    report.unrecognised.len()
                );
                for path in &report.unrecognised {
                    eprintln!("unrecognised, not imported: {}", path.display());
                }
                for (path, reason) in &report.failed {
                    eprintln!("failed: {}: {reason}", path.display());
                }
                if report.failed.is_empty() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(EXIT_FAILURE)
                }
            }
            Err(e) => {
                eprintln!("import failed: {e}");
                ExitCode::from(EXIT_FAILURE)
            }
        };
    }

    if cli.reconcile_now {
        let report = service.reconcile_now().await;
        println!("{report:#?}");
        return if report.failed_targets.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(EXIT_FAILURE)
        };
    }

    let bound = match service.bind().await {
        Ok(bound) => bound,
        Err(e) => {
            error!(error = %e, "cannot bind listener");
            return ExitCode::from(EXIT_FAILURE);
        }
    };
    let status = match bound.local_addr() {
        Ok(addr) => {
            info!(%addr, version = env!("CARGO_PKG_VERSION"), "listening");
            format!("listening on {addr}")
        }
        Err(_) => "listening".to_string(),
    };
    let _ = sd_notify::notify(&[
        sd_notify::NotifyState::Ready,
        sd_notify::NotifyState::Status(&status),
    ]);
    spawn_watchdog();
    bound.run(shutdown_signal()).await;
    let _ = sd_notify::notify(&[
        sd_notify::NotifyState::Stopping,
        sd_notify::NotifyState::Status("stopping"),
    ]);
    ExitCode::SUCCESS
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
