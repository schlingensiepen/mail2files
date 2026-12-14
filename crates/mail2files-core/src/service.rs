//! Building and running the service.

use std::{future::Future, net::SocketAddr, sync::Arc, time::Duration};

use jiff::Timestamp;
use tokio::{net::TcpListener, sync::watch};
use tracing::{info, warn};

use crate::{
    config::{Config, ConfigError},
    counter::SeqCounter,
    engine::{Engine, SinkSlot, Slot},
    mail::SEQ_MODULO,
    reconcile::{ReconcileOptions, ReconcileReport, run_prober, run_worker},
    smtp::{SmtpSettings, serve},
    target::{Journal, Registry, Target, TargetInstance},
};

/// How long deliveries may take to finish on shutdown.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

struct Built {
    journals: Vec<(String, Arc<dyn Journal>)>,
    sinks: Vec<(usize, Arc<dyn Target>)>,
}

fn build_targets(config: &Config, registry: &Registry) -> Result<Built, ConfigError> {
    config.validate()?;
    let mut journals = Vec::new();
    let mut sinks = Vec::new();
    for (index, target) in config.targets.iter().enumerate() {
        let factory = registry.get(&target.kind).ok_or_else(|| {
            let known: Vec<&str> = registry.kinds().collect();
            ConfigError::Invalid(format!(
                "target {:?}: unknown type {:?} (available: {})",
                target.name,
                target.kind,
                known.join(", ")
            ))
        })?;
        if factory.is_journal() && target.refill.is_some() {
            return Err(ConfigError::Invalid(format!(
                "target {:?}: trails always replicate everything; refill is not allowed",
                target.name
            )));
        }
        let instance = factory
            .create(&target.name, target.params.clone())
            .map_err(|e| {
                ConfigError::Invalid(format!("target {:?} ({}): {e}", target.name, target.kind))
            })?;
        match instance {
            TargetInstance::Journal(j) => journals.push((target.name.clone(), j)),
            TargetInstance::Target(t) => sinks.push((index, t)),
        }
    }
    if journals.is_empty() {
        return Err(ConfigError::Invalid(
            "at least one trail is required; every accepted mail is written there first".into(),
        ));
    }
    if config.acceptance.min_trails > journals.len() {
        return Err(ConfigError::Invalid(format!(
            "acceptance.min_trails is {}, but only {} trail(s) are configured",
            config.acceptance.min_trails,
            journals.len()
        )));
    }
    Ok(Built { journals, sinks })
}

/// A configured, not yet listening service.
pub struct Service {
    config: Config,
    engine: Arc<Engine>,
}

impl Service {
    /// Validates the configuration against the registered target types
    /// without touching any file system.
    pub fn check(config: &Config, registry: &Registry) -> Result<(), ConfigError> {
        build_targets(config, registry).map(|_| ())
    }

    /// Builds the service: creates the targets, opens the state directory
    /// and the sequence counter.
    pub async fn build(config: Config, registry: &Registry) -> Result<Self, ConfigError> {
        let built = build_targets(&config, registry)?;
        let rc = &config.reconcile;
        let state_dir = config.server.state_dir.clone();
        std::fs::create_dir_all(&state_dir).map_err(|source| ConfigError::Io {
            path: state_dir.clone(),
            source,
        })?;

        let journals: Vec<Arc<Slot<dyn Journal>>> = built
            .journals
            .into_iter()
            .map(|(name, j)| Arc::new(Slot::new(name, j, rc.op_timeout, rc.max_pending_per_target)))
            .collect();

        let sinks: Vec<Arc<SinkSlot>> = built
            .sinks
            .into_iter()
            .map(|(index, target)| {
                let cfg = &config.targets[index];
                Arc::new(SinkSlot {
                    slot: Slot::new(
                        cfg.name.clone(),
                        target,
                        rc.op_timeout,
                        rc.max_pending_per_target,
                    ),
                    refill: cfg.refill.unwrap_or(true),
                })
            })
            .collect();

        let counter_path = state_dir.join("counter");
        let seed = if counter_path.exists() {
            0
        } else {
            seed_from_trails(&journals).await
        };
        let counter =
            SeqCounter::open(&counter_path, || seed).map_err(|source| ConfigError::Io {
                path: counter_path.clone(),
                source,
            })?;
        if Timestamp::now() < "2024-01-01T00:00:00Z".parse::<Timestamp>().expect("valid") {
            warn!("the system clock looks wrong; ids and file names depend on it");
        }
        let engine = Arc::new(Engine::new(
            journals,
            sinks,
            counter,
            config.acceptance.min_trails,
            rc.op_timeout,
            state_dir.clone(),
        ));
        Ok(Service { config, engine })
    }

    /// The configuration in use.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The shared engine (acceptance, delivery, reconcile).
    #[cfg(test)]
    pub(crate) fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// Runs one reconcile pass now with the configured window.
    pub async fn reconcile_now(&self) -> ReconcileReport {
        self.reconcile(ReconcileOptions {
            window: self.config.reconcile.window,
            dry_run: false,
        })
        .await
    }

    /// Runs one reconcile pass with explicit options (window, dry run).
    /// It is not limited by `reconcile.run_timeout`.
    pub async fn reconcile(&self, options: ReconcileOptions) -> ReconcileReport {
        self.engine.reconcile_once(options).await
    }

    /// Binds the SMTP listener.
    pub async fn bind(self) -> std::io::Result<BoundService> {
        let lock = self.lock()?;
        let listener = TcpListener::bind(self.config.server.listen).await?;
        Ok(BoundService {
            service: self,
            listener,
            _lock: lock,
        })
    }

    /// Takes the exclusive lock of the state directory. The running
    /// service holds it; a one-shot reconcile that writes takes it too, so
    /// the two never work on the same trails at once (a dry run needs no
    /// lock). Fails if another process holds it.
    pub fn lock(&self) -> std::io::Result<std::fs::File> {
        let path = self.config.server.state_dir.join("mail2files.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "{} is locked: another mail2files process (the running service?) uses this \
                     state directory",
                    path.display()
                ),
            )),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

/// Starting value when the counter file is missing: one after the highest
/// sequence number of the newest mail in the trails. If a trail cannot be
/// read, a time-derived value is used instead of a fixed one (id conflicts
/// are detected on writing and retried).
async fn seed_from_trails(journals: &[Arc<Slot<dyn Journal>>]) -> u16 {
    let mut newest = None;
    let mut unreadable = Vec::new();
    for journal in journals {
        match journal.call(|j| async move { j.list().await }).await {
            Ok(ids) => newest = newest.max(ids.last().copied()),
            Err(e) => unreadable.push(format!("{}: {e}", journal.name)),
        }
    }
    if unreadable.is_empty() {
        return newest.map_or(0, |id| (id.seq() + 1) % SEQ_MODULO);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let seed = ((nanos / 1000) % u32::from(SEQ_MODULO)) as u16;
    warn!(
        unreadable = ?unreadable,
        seed,
        "sequence counter missing and not every trail readable; using a time-derived start"
    );
    seed
}

/// A service with a bound listener, ready to run.
pub struct BoundService {
    service: Service,
    listener: TcpListener,
    _lock: std::fs::File,
}

impl BoundService {
    /// The address the listener is bound to.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Serves until `shutdown` completes, then stops accepting, lets
    /// running sessions and deliveries finish and stops the workers.
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        let BoundService {
            service,
            listener,
            _lock,
        } = self;
        let engine = service.engine.clone();
        let server = &service.config.server;
        let settings = Arc::new(SmtpSettings {
            hostname: server.hostname.clone(),
            max_message_size: usize::try_from(server.max_message_size.as_u64())
                .unwrap_or(usize::MAX),
            allowed_networks: server.allowed_networks.clone(),
            idle_timeout: server.idle_timeout,
            data_timeout: server.data_timeout,
            session_timeout: server.session_timeout,
            max_connections: server.max_connections,
            max_connections_per_ip: server.max_connections_per_ip,
        });
        let (tx, rx) = watch::channel(false);
        let worker = tokio::spawn(run_worker(
            engine.clone(),
            service.config.reconcile.clone(),
            rx.clone(),
        ));
        let prober = tokio::spawn(run_prober(
            engine.clone(),
            service.config.reconcile.clone(),
            rx.clone(),
        ));
        let smtp = tokio::spawn(serve(listener, settings, engine.clone(), rx));
        info!(
            listen = %service.config.server.listen,
            trails = engine.journals.len(),
            targets = engine.sinks.len(),
            "mail2files running"
        );
        shutdown.await;
        info!("shutting down");
        let _ = tx.send(true);
        let _ = smtp.await;
        engine.wait_idle(DRAIN_TIMEOUT).await;
        prober.abort();
        if tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .is_err()
        {
            info!("reconcile pass interrupted by shutdown");
        }
    }
}

/// Convenience for tests: a service built from a TOML string.
#[cfg(test)]
pub(crate) async fn build_from_toml(
    text: &str,
    registry: &Registry,
) -> Result<Service, ConfigError> {
    let config = Config::from_toml(text)?;
    Service::build(config, registry).await
}
