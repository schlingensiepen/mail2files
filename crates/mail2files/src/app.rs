//! The command line application, reusable by derived binaries.

use std::{
    ffi::OsString,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Parser, Subcommand};
use mail2files_core::{Config, ReconcileOptions, ReconcileReport, Registry, Service};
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

    /// Override `server.listen`.
    #[arg(long)]
    listen: Option<SocketAddr>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run one reconcile pass and exit: trails fill each other, every
    /// target gets what it lacks of the mails in the window.
    Reconcile {
        /// Only list what would be written; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Check every mail in the trails instead of the configured window.
        #[arg(long, conflicts_with = "window")]
        all: bool,
        /// Check the mails of this age or younger (for example `30d`).
        #[arg(long)]
        window: Option<String>,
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

fn print_report(report: &ReconcileReport, dry_run: bool) {
    let verb = if dry_run { "would write" } else { "wrote" };
    for w in &report.writes {
        println!("{verb}\t{}\t{}\t{}", w.target, w.mail, w.item);
    }
    for w in &report.unmappable {
        println!("cannot map\t{}\t{}\t{}", w.target, w.mail, w.item);
    }
    println!(
        "{}mails in trails {}, checked {}, complete {}, {} {} (into targets {}, trail copies {}), \
         not mappable {}, damaged trail copies {}, unparsable {}, failed {}{}",
        if dry_run { "dry run: " } else { "" },
        report.mails,
        report.checked,
        report.complete,
        verb,
        report.writes.len(),
        report.delivered,
        report.copied_between_trails,
        report.unmappable.len(),
        report.damaged_trail_copies.len(),
        report.unparsable,
        report.failed_mails,
        if report.failed_targets.is_empty() {
            String::new()
        } else {
            format!(", failed targets: {}", report.failed_targets.join(", "))
        }
    );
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

    if let Some(Command::Reconcile {
        dry_run,
        all,
        window,
    }) = cli.command
    {
        let window = if all {
            None
        } else if let Some(text) = window {
            match mail2files_core::config::parse_window(&text) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("--window: {e}");
                    return ExitCode::from(EXIT_CONFIG);
                }
            }
        } else {
            service.config().reconcile.window
        };
        let _lock = if dry_run {
            None
        } else {
            match service.lock() {
                Ok(lock) => Some(lock),
                Err(e) => {
                    eprintln!("{e}; stop the service first, or use --dry-run");
                    return ExitCode::from(EXIT_FAILURE);
                }
            }
        };
        let report = service
            .reconcile(ReconcileOptions { window, dry_run })
            .await;
        print_report(&report, dry_run);
        return if report.failed_targets.is_empty() && report.failed_mails == 0 {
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
