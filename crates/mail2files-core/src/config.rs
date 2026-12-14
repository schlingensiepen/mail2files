//! Configuration model, loading and validation.

use std::{
    collections::BTreeSet,
    fmt, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use bytesize::ByteSize;
use serde::{Deserialize, Deserializer, de};

use crate::{durations, net::Cidr};

/// Error while loading or validating the configuration.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The configuration file could not be read.
    #[error("cannot read {path}: {source}")]
    Io {
        /// File that failed.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// The file is not valid TOML or does not match the schema.
    #[error("invalid configuration: {0}")]
    Parse(String),
    /// The configuration is structurally valid but not usable.
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

/// Complete configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// SMTP server and process settings.
    #[serde(default)]
    pub server: ServerConfig,
    /// Rules for accepting a mail.
    #[serde(default)]
    pub acceptance: AcceptanceConfig,
    /// Reconcile worker settings.
    #[serde(default)]
    pub reconcile: ReconcileConfig,
    /// Ordered list of targets (`[[target]]`).
    #[serde(default, rename = "target")]
    pub targets: Vec<TargetConfig>,
}

/// `[server]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Listen address, default `0.0.0.0:2525`.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Name used in the SMTP greeting.
    #[serde(default = "default_hostname")]
    pub hostname: String,
    /// Largest accepted message, default `32 MiB`.
    #[serde(default = "default_max_message_size")]
    pub max_message_size: ByteSize,
    /// Client networks allowed to connect; empty means everybody.
    #[serde(default)]
    pub allowed_networks: Vec<Cidr>,
    /// Directory for the sequence counter and other small state.
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    /// Idle timeout of an SMTP session, default `5m`.
    #[serde(
        default = "default_idle_timeout",
        deserialize_with = "durations::deserialize"
    )]
    pub idle_timeout: Duration,
    /// Maximum number of concurrent SMTP sessions, default 32.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    /// Maximum number of concurrent sessions per client address, default 8.
    #[serde(default = "default_max_connections_per_ip")]
    pub max_connections_per_ip: usize,
    /// Upper bound for receiving the message data of one mail (after
    /// `DATA`), default `10m`. Protects against clients that send very
    /// slowly.
    #[serde(
        default = "default_data_timeout",
        deserialize_with = "durations::deserialize"
    )]
    pub data_timeout: Duration,
    /// Upper bound for a whole SMTP session, default `30m`. Protects
    /// against clients that keep a session open by sending commands very
    /// slowly.
    #[serde(
        default = "default_session_timeout",
        deserialize_with = "durations::deserialize"
    )]
    pub session_timeout: Duration,
}

/// `[acceptance]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptanceConfig {
    /// How many trails must store a mail before it is acknowledged with
    /// `250`, default 1.
    #[serde(default = "default_min_trails")]
    pub min_trails: usize,
}

/// `[reconcile]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileConfig {
    /// Run a reconcile pass at least this often, default `15m`.
    #[serde(
        default = "default_interval",
        deserialize_with = "durations::deserialize"
    )]
    pub interval: Duration,
    /// Check target availability this often, default `1m`. A target that
    /// comes back triggers a reconcile pass.
    #[serde(
        default = "default_probe_interval",
        deserialize_with = "durations::deserialize"
    )]
    pub probe_interval: Duration,
    /// Timeout of a single target operation, default `30s`.
    #[serde(
        default = "default_op_timeout",
        deserialize_with = "durations::deserialize"
    )]
    pub op_timeout: Duration,
    /// Upper bound of a whole reconcile pass, default `10m`.
    #[serde(
        default = "default_run_timeout",
        deserialize_with = "durations::deserialize"
    )]
    pub run_timeout: Duration,
    /// Run a pass right after start, default `true`.
    #[serde(default = "default_true")]
    pub on_startup: bool,
    /// Operations per target that may be pending at once. A target whose
    /// operations hang (for example on a dead network mount) blocks only
    /// these slots, never other targets. Default 4.
    #[serde(default = "default_max_pending")]
    pub max_pending_per_target: usize,
}

/// How the reconcile worker fills a target from the trails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RefillMode {
    /// Deliver every mail the target has not confirmed yet. Files removed
    /// from the target later are not restored.
    #[default]
    Undelivered,
    /// Deliver every mail missing from the target's inventory, even if it
    /// was delivered before and removed since (unless removed by shrinking).
    Missing,
    /// Never refill.
    None,
}

impl FromStr for RefillMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "undelivered" => Ok(RefillMode::Undelivered),
            "missing" => Ok(RefillMode::Missing),
            "none" => Ok(RefillMode::None),
            other => Err(format!(
                "invalid refill mode {other:?} (expected undelivered, missing or none)"
            )),
        }
    }
}

impl fmt::Display for RefillMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RefillMode::Undelivered => "undelivered",
            RefillMode::Missing => "missing",
            RefillMode::None => "none",
        })
    }
}

/// How far back a target is filled, relative to when it was first
/// configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backfill {
    /// Only mails received after the target was added.
    #[default]
    None,
    /// Mails received up to this long before the target was added.
    Window(Duration),
    /// Every mail in the trails.
    All,
}

impl FromStr for Backfill {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(Backfill::None),
            "all" => Ok(Backfill::All),
            other => durations::parse_duration(other)
                .map(Backfill::Window)
                .map_err(|e| format!("invalid backfill {other:?}: {e} (or use none / all)")),
        }
    }
}

/// One `[[target]]` entry: the common keys plus the type-specific
/// parameters, which the target type validates itself.
#[derive(Debug, Clone)]
pub struct TargetConfig {
    /// Unique name; receipts refer to it, so do not rename lightly.
    pub name: String,
    /// Target type, e.g. `trail` or `path`.
    pub kind: String,
    /// Refill mode (not allowed for trails).
    pub refill: Option<RefillMode>,
    /// Backfill (not allowed for trails).
    pub backfill: Option<Backfill>,
    /// Remaining, type-specific keys.
    pub params: toml::Table,
}

impl<'de> Deserialize<'de> for TargetConfig {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut table = toml::Table::deserialize(d)?;
        let mut take_str = |key: &str| -> Result<Option<String>, D::Error> {
            match table.remove(key) {
                None => Ok(None),
                Some(toml::Value::String(s)) => Ok(Some(s)),
                Some(other) => Err(de::Error::custom(format!(
                    "target key {key:?} must be a string, got {}",
                    other.type_str()
                ))),
            }
        };
        let name = take_str("name")?.ok_or_else(|| de::Error::missing_field("name"))?;
        let kind = take_str("type")?
            .ok_or_else(|| de::Error::custom(format!("target {name:?}: missing field `type`")))?;
        let refill = take_str("refill")?
            .map(|s| s.parse())
            .transpose()
            .map_err(|e: String| de::Error::custom(format!("target {name:?}: {e}")))?;
        let backfill = take_str("backfill")?
            .map(|s| s.parse())
            .transpose()
            .map_err(|e: String| de::Error::custom(format!("target {name:?}: {e}")))?;
        Ok(TargetConfig {
            name,
            kind,
            refill,
            backfill,
            params: table,
        })
    }
}

fn default_listen() -> SocketAddr {
    "0.0.0.0:2525".parse().expect("valid address")
}
fn default_hostname() -> String {
    "mail2files".to_string()
}
fn default_max_message_size() -> ByteSize {
    ByteSize::mib(32)
}
fn default_state_dir() -> PathBuf {
    PathBuf::from("/var/lib/mail2files")
}
fn default_idle_timeout() -> Duration {
    Duration::from_secs(300)
}
fn default_max_connections() -> usize {
    32
}
fn default_max_connections_per_ip() -> usize {
    8
}
fn default_data_timeout() -> Duration {
    Duration::from_secs(600)
}
fn default_session_timeout() -> Duration {
    Duration::from_secs(1800)
}
fn default_min_trails() -> usize {
    1
}
fn default_interval() -> Duration {
    Duration::from_secs(900)
}
fn default_probe_interval() -> Duration {
    Duration::from_secs(60)
}
fn default_op_timeout() -> Duration {
    Duration::from_secs(30)
}
fn default_run_timeout() -> Duration {
    Duration::from_secs(600)
}
fn default_true() -> bool {
    true
}
fn default_max_pending() -> usize {
    4
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            listen: default_listen(),
            hostname: default_hostname(),
            max_message_size: default_max_message_size(),
            allowed_networks: Vec::new(),
            state_dir: default_state_dir(),
            idle_timeout: default_idle_timeout(),
            max_connections: default_max_connections(),
            max_connections_per_ip: default_max_connections_per_ip(),
            data_timeout: default_data_timeout(),
            session_timeout: default_session_timeout(),
        }
    }
}

impl Default for AcceptanceConfig {
    fn default() -> Self {
        AcceptanceConfig {
            min_trails: default_min_trails(),
        }
    }
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        ReconcileConfig {
            interval: default_interval(),
            probe_interval: default_probe_interval(),
            op_timeout: default_op_timeout(),
            run_timeout: default_run_timeout(),
            on_startup: true,
            max_pending_per_target: default_max_pending(),
        }
    }
}

/// Environment variables that override single settings.
pub const ENV_OVERRIDES: &[(&str, &str)] = &[
    ("MAIL2FILES_LISTEN", "server.listen"),
    ("MAIL2FILES_HOSTNAME", "server.hostname"),
    ("MAIL2FILES_STATE_DIR", "server.state_dir"),
    ("MAIL2FILES_MAX_MESSAGE_SIZE", "server.max_message_size"),
];

impl Config {
    /// Reads, parses and structurally validates a configuration file, then
    /// applies the `MAIL2FILES_*` environment overrides.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut config = Config::from_toml(&text)?;
        config.apply_env(|key| std::env::var(key).ok())?;
        config.validate()?;
        Ok(config)
    }

    /// Parses TOML text without environment overrides or validation.
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))
    }

    /// Applies overrides from a variable lookup (see [`ENV_OVERRIDES`]).
    pub fn apply_env(
        &mut self,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<(), ConfigError> {
        let bad = |key: &str, e: String| ConfigError::Invalid(format!("{key}: {e}"));
        if let Some(v) = lookup("MAIL2FILES_LISTEN") {
            self.server.listen = v
                .parse()
                .map_err(|e: std::net::AddrParseError| bad("MAIL2FILES_LISTEN", e.to_string()))?;
        }
        if let Some(v) = lookup("MAIL2FILES_HOSTNAME") {
            self.server.hostname = v;
        }
        if let Some(v) = lookup("MAIL2FILES_STATE_DIR") {
            self.server.state_dir = PathBuf::from(v);
        }
        if let Some(v) = lookup("MAIL2FILES_MAX_MESSAGE_SIZE") {
            self.server.max_message_size = v
                .parse()
                .map_err(|e: String| bad("MAIL2FILES_MAX_MESSAGE_SIZE", e))?;
        }
        Ok(())
    }

    /// Checks everything that does not need the target types: names,
    /// limits and timeouts. Target types are checked when the service is
    /// built (see [`crate::Service::build`]).
    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |m: String| Err(ConfigError::Invalid(m));
        if self.targets.is_empty() {
            return invalid("no targets configured; at least one trail is required".into());
        }
        let mut names = BTreeSet::new();
        for t in &self.targets {
            if t.name.trim().is_empty() {
                return invalid("target names must not be empty".into());
            }
            if !t
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                return invalid(format!(
                    "target name {:?} may only contain letters, digits, '-', '_' and '.'",
                    t.name
                ));
            }
            if t.name.chars().all(|c| c == '.') {
                return invalid(format!("target name {:?} is not allowed", t.name));
            }
            if !names.insert(t.name.as_str()) {
                return invalid(format!("duplicate target name {:?}", t.name));
            }
        }
        if self.acceptance.min_trails == 0 {
            return invalid("acceptance.min_trails must be at least 1".into());
        }
        if self.server.max_message_size.as_u64() == 0 {
            return invalid("server.max_message_size must be greater than zero".into());
        }
        if self.server.hostname.trim().is_empty()
            || self.server.hostname.contains(char::is_whitespace)
        {
            return invalid("server.hostname must be a single non-empty word".into());
        }
        if self.server.max_connections == 0 || self.server.max_connections_per_ip == 0 {
            return invalid(
                "server.max_connections and server.max_connections_per_ip must be at least 1"
                    .into(),
            );
        }
        if self.reconcile.op_timeout > self.reconcile.run_timeout {
            return invalid("reconcile.op_timeout must not exceed reconcile.run_timeout".into());
        }
        self.validate_paths()?;
        if self.reconcile.max_pending_per_target == 0 {
            return invalid("reconcile.max_pending_per_target must be at least 1".into());
        }
        for (key, value) in [
            ("reconcile.interval", self.reconcile.interval),
            ("reconcile.probe_interval", self.reconcile.probe_interval),
            ("reconcile.op_timeout", self.reconcile.op_timeout),
            ("reconcile.run_timeout", self.reconcile.run_timeout),
            ("server.idle_timeout", self.server.idle_timeout),
            ("server.data_timeout", self.server.data_timeout),
            ("server.session_timeout", self.server.session_timeout),
        ] {
            if value.is_zero() {
                return invalid(format!("{key} must be greater than zero"));
            }
        }
        Ok(())
    }
}

impl Config {
    /// Targets that store into the same directory, or into a directory
    /// inside another target's directory, would see each other's files.
    /// Checks the conventional `path` parameter of all targets.
    fn validate_paths(&self) -> Result<(), ConfigError> {
        let paths: Vec<(&str, PathBuf)> = self
            .targets
            .iter()
            .filter_map(|t| match t.params.get("path") {
                Some(toml::Value::String(p)) => Some((t.name.as_str(), normalize(Path::new(p)))),
                _ => None,
            })
            .collect();
        for (i, (name_a, a)) in paths.iter().enumerate() {
            for (name_b, b) in &paths[i + 1..] {
                if a == b {
                    return Err(ConfigError::Invalid(format!(
                        "targets {name_a:?} and {name_b:?} use the same path {}",
                        a.display()
                    )));
                }
                if a.starts_with(b) || b.starts_with(a) {
                    return Err(ConfigError::Invalid(format!(
                        "the paths of targets {name_a:?} and {name_b:?} are nested ({} / {})",
                        a.display(),
                        b.display()
                    )));
                }
            }
        }
        Ok(())
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[server]
listen = "127.0.0.1:2526"
hostname = "gateway.example.org"
max_message_size = "10 MiB"
allowed_networks = ["192.0.2.0/24", "2001:db8::/32"]
state_dir = "/tmp/m2f-state"

[acceptance]
min_trails = 1

[reconcile]
interval = "5m"
op_timeout = "10s"

[[target]]
name = "trail-a"
type = "trail"
path = "/srv/trail"

[[target]]
name = "scans"
type = "path"
path = "/srv/scans"
refill = "missing"
backfill = "30d"
max_size = "10 GiB"
"#;

    #[test]
    fn parses_sample() {
        let c = Config::from_toml(SAMPLE).unwrap();
        c.validate().unwrap();
        assert_eq!(c.server.listen.port(), 2526);
        assert_eq!(c.server.max_message_size, ByteSize::mib(10));
        assert_eq!(c.server.allowed_networks.len(), 2);
        assert_eq!(c.reconcile.interval, Duration::from_secs(300));
        assert_eq!(c.reconcile.run_timeout, Duration::from_secs(600));
        assert_eq!(c.targets.len(), 2);
        let scans = &c.targets[1];
        assert_eq!(scans.kind, "path");
        assert_eq!(scans.refill, Some(RefillMode::Missing));
        assert_eq!(
            scans.backfill,
            Some(Backfill::Window(Duration::from_secs(30 * 86_400)))
        );
        assert!(scans.params.contains_key("max_size"));
        assert!(!scans.params.contains_key("name"));
    }

    #[test]
    fn rejects_unknown_top_level_and_section_keys() {
        assert!(Config::from_toml("[server]\nlisten_port = 25\n").is_err());
        assert!(Config::from_toml("[nonsense]\n").is_err());
    }

    #[test]
    fn rejects_bad_target_entries() {
        assert!(Config::from_toml("[[target]]\ntype = \"trail\"\n").is_err());
        assert!(Config::from_toml("[[target]]\nname = \"a\"\n").is_err());
        assert!(
            Config::from_toml(
                "[[target]]\nname = \"a\"\ntype = \"path\"\nrefill = \"sometimes\"\n"
            )
            .is_err()
        );
        assert!(
            Config::from_toml(
                "[[target]]\nname = \"a\"\ntype = \"path\"\nbackfill = \"yesterday\"\n"
            )
            .is_err()
        );
    }

    #[test]
    fn validation_catches_semantic_errors() {
        let dup = "[[target]]\nname=\"a\"\ntype=\"trail\"\n[[target]]\nname=\"a\"\ntype=\"path\"\n";
        assert!(Config::from_toml(dup).unwrap().validate().is_err());
        assert!(Config::from_toml("").unwrap().validate().is_err());
        let zero = "[acceptance]\nmin_trails = 0\n[[target]]\nname=\"a\"\ntype=\"trail\"\n";
        assert!(Config::from_toml(zero).unwrap().validate().is_err());
        let bad_name = "[[target]]\nname=\"a b\"\ntype=\"trail\"\n";
        assert!(Config::from_toml(bad_name).unwrap().validate().is_err());
        let dots = "[[target]]\nname=\"..\"\ntype=\"trail\"\n";
        assert!(Config::from_toml(dots).unwrap().validate().is_err());
        let timeouts = "[reconcile]\nop_timeout=\"20m\"\nrun_timeout=\"10m\"\n[[target]]\nname=\"a\"\ntype=\"trail\"\n";
        assert!(Config::from_toml(timeouts).unwrap().validate().is_err());
    }

    #[test]
    fn validation_rejects_shared_or_nested_paths() {
        let two = |a: &str, b: &str| {
            format!(
                "[[target]]\nname=\"a\"\ntype=\"trail\"\npath={a:?}\n[[target]]\nname=\"b\"\ntype=\"path\"\npath={b:?}\n"
            )
        };
        let check = |a: &str, b: &str| Config::from_toml(&two(a, b)).unwrap().validate();
        assert!(check("/srv/x", "/srv/x").is_err());
        assert!(check("/srv/x", "/srv/x/").is_err());
        assert!(check("/srv/x", "/srv/x/scans").is_err());
        assert!(check("/srv/x/./a/../scans", "/srv/x").is_err());
        assert!(check("/srv/trail", "/srv/scans").is_ok());
        assert!(check("/srv/x", "/srv/xy").is_ok());
    }

    #[test]
    fn env_overrides_apply() {
        let mut c = Config::from_toml(SAMPLE).unwrap();
        c.apply_env(|k| match k {
            "MAIL2FILES_LISTEN" => Some("0.0.0.0:25".into()),
            "MAIL2FILES_MAX_MESSAGE_SIZE" => Some("1 MiB".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.server.listen.port(), 25);
        assert_eq!(c.server.max_message_size, ByteSize::mib(1));
        assert!(
            c.apply_env(|k| (k == "MAIL2FILES_LISTEN").then(|| "x".into()))
                .is_err()
        );
    }
}
