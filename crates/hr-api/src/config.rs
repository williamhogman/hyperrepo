//! The configuration of a node, and of the server.
//!
//! One typed struct, [`Config`], read by every binary. Sources, later ones
//! winning:
//!
//! 1. the built-in defaults ([`Config::default`]: production paths);
//! 2. one TOML file: the path given on the command line, else
//!    `$HR_CONFIG`, else `/etc/hyperrepo/config.toml` when it exists;
//! 3. six environment variables, each for one key: `HR_STATE_DIR`
//!    (`node.state_dir`), `HR_RUN_DIR` (`node.run_dir`), `HR_SLOT_ROOT`
//!    (`node.slot_root`), `HR_VOLUME` (`volume.path`), `HR_SERVER`
//!    (`server.endpoint`) and `HR_GIT` (`repo.git`). Nothing else in the
//!    environment is read.
//!
//! Unknown keys are refused, so a typo is an error and not a default.
//! Every value is UTF-8: the file is TOML, and a variable of the list
//! above (or `HR_CONFIG`) whose value is not UTF-8 is an error, never
//! read as unset.
//! Every value marked `[M]` is the architecture's unmeasured default and
//! is named after the section that sets it.

use std::path::{Path, PathBuf};

use hr_common::error::{Classify, ErrorKind};
use hr_common::layout::{NodeLayout, RunLayout};
use serde::Deserialize;

/// The default configuration file.
const DEFAULT_CONFIG_PATH: &str = "/etc/hyperrepo/config.toml";

/// The environment variable that names the configuration file.
const ENV_CONFIG: &str = "HR_CONFIG";

/// One environment override: the variable, the key it sets, and how.
type EnvOverride = (&'static str, &'static str, fn(&mut Config, String));

/// Environment variables that override single keys. Nothing else in the
/// environment is read. Each row carries its own assignment, so a row
/// cannot exist without one.
const ENV_OVERRIDES: &[EnvOverride] = &[
    ("HR_STATE_DIR", "node.state_dir", |config, value| config.node.state_dir = value.into()),
    ("HR_RUN_DIR", "node.run_dir", |config, value| config.node.run_dir = value.into()),
    ("HR_SLOT_ROOT", "node.slot_root", |config, value| config.node.slot_root = value.into()),
    ("HR_VOLUME", "volume.path", |config, value| config.volume.path = value.into()),
    ("HR_SERVER", "server.endpoint", |config, value| config.server.endpoint = value),
    ("HR_GIT", "repo.git", |config, value| config.repo.git = value.into()),
];

/// Whether `git` and the shell read `path` as the same single word that
/// is written. The hook command goes into `config.worktree` unquoted and
/// git runs it through `sh`: in git's configuration syntax `#` and `;`
/// start a comment and `"` and `\` quote, and the shell splits, expands
/// or globs on most other punctuation. ASCII letters, digits and
/// `/._-+,:@` are literal to both; nothing else is accepted.
fn hook_safe(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+,:@".contains(byte))
}

/// Why a configuration could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file named explicitly, or by `$HR_CONFIG`, cannot be read.
    #[error("read configuration {path}: {source}", path = path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// The system error.
        source: std::io::Error,
    },
    /// The file is not valid TOML, or holds an unknown key or a value of
    /// the wrong type.
    #[error("configuration {path}: {message}", path = path.display())]
    Parse {
        /// The file.
        path: PathBuf,
        /// The parser's message, with line and column.
        message: String,
    },
    /// A value is out of its range or inconsistent with another, or an
    /// environment variable holds a value that cannot be used for its
    /// key.
    #[error("configuration key {key}: {message}")]
    Value {
        /// The dotted key.
        key: &'static str,
        /// What is wrong with it.
        message: String,
    },
}

impl Classify for ConfigError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Invalid
    }

    fn code(&self) -> &'static str {
        match self {
            ConfigError::Read { .. } => "config.read",
            ConfigError::Parse { .. } => "config.parse",
            ConfigError::Value { .. } => "config.value",
        }
    }
}

/// The whole configuration.
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Paths of the node.
    pub node: NodeConfig,
    /// The volume that holds worktrees.
    pub volume: VolumeConfig,
    /// How to reach hyperrepo-server.
    pub server: ServerEndpoint,
    /// The repository this node serves.
    pub repo: RepoConfig,
    /// snapfs and holder settings (architecture, section 5.3).
    pub snapfs: SnapfsConfig,
    /// Fetch settings (section 5.5).
    pub fetch: FetchConfig,
    /// Node store limits (section 8.4).
    pub store: StoreConfig,
    /// Node mirror upkeep (section 7.6).
    pub mirror: MirrorConfig,
    /// Leases (section 9.2).
    pub lease: LeaseConfig,
    /// hyperrepo-server's own settings. Unused on a node.
    pub service: ServiceConfig,
}

/// Paths of the node.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeConfig {
    /// Node state: store, templates, mirror, events.
    pub state_dir: PathBuf,
    /// Sockets and mount points.
    pub run_dir: PathBuf,
    /// The directory of the slot mount points `s000` to `s999`.
    pub slot_root: PathBuf,
    /// Where `hr` and `hr-fsmonitor` are installed. The hook's path in
    /// every `config.worktree` is `<bin_dir>/hr-fsmonitor`, so this path
    /// is absolute and holds only characters git and the shell read
    /// literally (see [`Config::hook_command`]).
    pub bin_dir: PathBuf,
    /// The node's name in leases and events. Empty means the host name.
    /// This crate does not apply that rule: the process that sends the
    /// name does.
    pub node_id: String,
}

impl Default for NodeConfig {
    fn default() -> NodeConfig {
        NodeConfig {
            state_dir: "/var/lib/hyperrepo".into(),
            run_dir: "/run/hyperrepo".into(),
            slot_root: "/hr/wt".into(),
            bin_dir: "/hr/bin".into(),
            node_id: String::new(),
        }
    }
}

/// The volume: a pod volume, or a local directory on one host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VolumeConfig {
    /// The volume's root. `.hyperrepo` is created below it.
    pub path: PathBuf,
}

impl Default for VolumeConfig {
    fn default() -> VolumeConfig {
        VolumeConfig { path: "/var/lib/hyperrepo/volume".into() }
    }
}

/// How a node reaches hyperrepo-server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerEndpoint {
    /// The gRPC endpoint, `http://host:port` or `unix:/path`.
    pub endpoint: String,
    /// Bound on connecting, in milliseconds.
    pub connect_timeout_ms: u64,
    /// Bound on a unary call, in milliseconds.
    pub call_timeout_ms: u64,
}

impl Default for ServerEndpoint {
    fn default() -> ServerEndpoint {
        ServerEndpoint {
            endpoint: "http://127.0.0.1:7411".into(),
            connect_timeout_ms: 2_000,
            call_timeout_ms: 10_000,
        }
    }
}

/// The repository this node serves.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepoConfig {
    /// The repository's name on the server.
    pub name: String,
    /// Refs kept fully present and pre-warmed (section 5.5).
    pub pinned_refs: Vec<String>,
    /// Directory names of ignored build state that walks skip while git
    /// confirms they are ignored (section 7.5, "Unvouched roots").
    pub unvouched_roots: Vec<String>,
    /// The stock git binary.
    pub git: PathBuf,
    /// The URL `git push` uses: `remote.origin.pushurl` of every common
    /// dir. Hyperrepo is not on the push path (architecture, section
    /// 7.8); it only writes this setting. Empty leaves the remote without
    /// a push URL, and the removal guard then counts every local commit
    /// as unpushed.
    pub push_url: String,
    /// The owner of worktrees when the caller's credentials do not say:
    /// the uid and gid of the view.
    pub owner_uid: u32,
    /// See `owner_uid`.
    pub owner_gid: u32,
}

impl Default for RepoConfig {
    fn default() -> RepoConfig {
        RepoConfig {
            name: "monorepo".into(),
            pinned_refs: vec!["refs/heads/main".into()],
            unvouched_roots: vec!["node_modules".into(), "target".into()],
            git: "git".into(),
            push_url: String::new(),
            owner_uid: 1000,
            owner_gid: 1000,
        }
    }
}

/// snapfs and holder settings: configuration c5 (section 5.3).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SnapfsConfig {
    /// Request threads, one cloned descriptor each. 12, tuned in S16.
    pub threads: u32,
    /// `max_background` sent in INIT. 256 `[M]`.
    pub max_background: u16,
    /// `congestion_threshold` sent in INIT. 192 `[M]`.
    pub congestion_threshold: u16,
    /// How long a request may stay parked, in the holder or on a missing
    /// blob, before it fails with `EIO`. 10 s `[M]`.
    pub park_timeout_ms: u64,
    /// Address space the holder reserves for the node table, in bytes.
    /// Memory is used only as nodes are issued: 80 bytes per node the
    /// kernel holds. 1 GiB `[M]`.
    pub node_table_reserve_bytes: u64,
    /// How long a snapshot pin lasts when the agent does not release it,
    /// in milliseconds: a dead agent leaks nothing. 60 s `[M]`.
    pub pin_ttl_ms: u64,
    /// File names the pre-warm walk probes in every directory, so that
    /// their negative entries are cached (section 5.5).
    pub prewarm_probe_names: Vec<String>,
}

impl Default for SnapfsConfig {
    fn default() -> SnapfsConfig {
        SnapfsConfig {
            threads: 12,
            max_background: 256,
            congestion_threshold: 192,
            park_timeout_ms: 10_000,
            node_table_reserve_bytes: 1 << 30,
            pin_ttl_ms: 60_000,
            prewarm_probe_names: [".gitignore", ".ignore", ".rgignore", ".git", ".gitattributes"]
                .map(String::from)
                .to_vec(),
        }
    }
}

/// Fetch settings (section 5.5). The number of `GetBlobs` streams and of
/// have roots are limits of the protocol, not settings: they live in
/// `hr-proto` (`MAX_BLOB_STREAMS`, `MAX_HAVE_ROOTS`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FetchConfig {
    /// Most blobs in one neighbour set. 256 `[M]`.
    pub neighbour_max_blobs: u32,
    /// Most content bytes in one neighbour set. 8 MiB `[M]`.
    pub neighbour_max_bytes: u64,
    /// Miss batches of one commit before the bulk switch. 32.
    pub bulk_after_batches: u32,
    /// Missed blobs of one commit before the bulk switch. 2,000.
    pub bulk_after_blobs: u32,
}

impl Default for FetchConfig {
    fn default() -> FetchConfig {
        FetchConfig {
            neighbour_max_blobs: 256,
            neighbour_max_bytes: 8 << 20,
            bulk_after_batches: 32,
            bulk_after_blobs: 2_000,
        }
    }
}

/// Node store limits (section 8.4).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StoreConfig {
    /// The hard byte cap of the node store, mirror and templates
    /// included: the threshold of B-NODE-STORE-BYTES.
    pub max_bytes: u64,
    /// Templates kept for commits that are not live. 64 `[M]`.
    pub templates_kept: u32,
}

impl Default for StoreConfig {
    fn default() -> StoreConfig {
        StoreConfig { max_bytes: 20 << 30, templates_kept: 64 }
    }
}

/// Node mirror upkeep (section 7.6).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MirrorConfig {
    /// The git URL of the server's mirror. Empty means the URL the server
    /// reports in `ResolveRef`.
    pub url: String,
    /// Least time between two fetches, in milliseconds. 1,000 `[M]`.
    pub fetch_min_interval_ms: u64,
    /// Pack count above which the agent runs a geometric repack. 16 `[M]`.
    pub repack_above_packs: u32,
}

impl Default for MirrorConfig {
    fn default() -> MirrorConfig {
        MirrorConfig { url: String::new(), fetch_min_interval_ms: 1_000, repack_above_packs: 16 }
    }
}

/// Leases (section 9.2).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LeaseConfig {
    /// How long a lease lasts, in seconds. 7 days `[M]`.
    pub duration_secs: u64,
    /// How often the node renews, in seconds. Hourly `[M]`.
    pub renew_secs: u64,
}

impl Default for LeaseConfig {
    fn default() -> LeaseConfig {
        LeaseConfig { duration_secs: 7 * 24 * 3600, renew_secs: 3600 }
    }
}

/// hyperrepo-server's own settings.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServiceConfig {
    /// The address the gRPC service listens on.
    pub listen: String,
    /// Server state: the bare mirror, the store, leases.
    pub state_dir: PathBuf,
    /// The upstream git URL the mirror fetches from. Until Q-SEC-2 is
    /// answered this is a local bare copy of the monorepo.
    pub upstream: String,
    /// Ref patterns that are ingested as they move.
    pub watched_refs: Vec<String>,
    /// How often upstream is polled when no webhook arrives, in
    /// milliseconds.
    pub poll_interval_ms: u64,
    /// Whether ingest resolves LFS pointers to content (section 7.6):
    /// `hr_ingest::LfsPolicy::Resolve` over the mirror's own git-lfs
    /// storage, `<state>/mirror.git/lfs`. False stores pointers
    /// (`LfsPolicy::Pointer`). A server store is bound to the policy it
    /// was first opened with.
    pub resolve_lfs: bool,
}

impl Default for ServiceConfig {
    fn default() -> ServiceConfig {
        ServiceConfig {
            listen: "127.0.0.1:7411".into(),
            state_dir: "/var/lib/hyperrepo-server".into(),
            upstream: String::new(),
            watched_refs: vec!["refs/heads/main".into()],
            poll_interval_ms: 1_000,
            resolve_lfs: true,
        }
    }
}

impl Config {
    /// The defaults for the rig (`dev/lima/hyperrepo.yaml`): data under
    /// `/var/lib/hyperrepo`, every mount point under `/tmp`, because the
    /// AppArmor profile of `fusermount3` on the rig refuses mount points
    /// under `/var/lib`.
    #[must_use]
    pub fn rig() -> Config {
        let mut config = Config::default();
        config.node.run_dir = "/tmp/hyperrepo/run".into();
        config.node.slot_root = "/tmp/hyperrepo/wt".into();
        config.node.bin_dir = "/var/lib/hyperrepo/bin".into();
        config.service.state_dir = "/var/lib/hyperrepo/server".into();
        config
    }

    /// Load the configuration: defaults, then the file, then the
    /// environment, then the checks. `explicit` is the path from the
    /// command line. `env` reads one environment variable; a binary
    /// passes `|name| std::env::var(name).ok()`, a test passes a map.
    ///
    /// `std::env::var` reports a value that is not UTF-8 as an error,
    /// and `.ok()` turns that into "not set". So that such a value is
    /// never dropped in silence, `load` also asks the process
    /// environment itself (`std::env::var_os`) for every variable `env`
    /// reports unset, and refuses the load when the process holds a
    /// value for it that is not UTF-8.
    pub fn load(
        explicit: Option<&Path>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Config, ConfigError> {
        Config::load_from(explicit, env, Path::new(DEFAULT_CONFIG_PATH))
    }

    /// [`Config::load`] with the default file's path as an argument, so
    /// that a test can aim it at a file of its own.
    fn load_from(
        explicit: Option<&Path>,
        env: &dyn Fn(&str) -> Option<String>,
        default_path: &Path,
    ) -> Result<Config, ConfigError> {
        let env = |variable: &'static str, key: &'static str| match env(variable) {
            Some(value) => Ok(Some(value)),
            None if std::env::var_os(variable).is_some_and(|value| value.to_str().is_none()) => {
                Err(ConfigError::Value {
                    key,
                    message: format!("the environment variable {variable} is not UTF-8"),
                })
            }
            None => Ok(None),
        };
        let named = match explicit {
            Some(path) => Some(path.to_path_buf()),
            None => env(ENV_CONFIG, "HR_CONFIG")?.map(PathBuf::from),
        };
        let mut config = match named {
            Some(path) => {
                let text = std::fs::read_to_string(&path)
                    .map_err(|source| ConfigError::Read { path: path.clone(), source })?;
                Config::from_toml(&text, &path)?
            }
            None => match std::fs::read_to_string(default_path) {
                Ok(text) => Config::from_toml(&text, default_path)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Config::default(),
                Err(source) => {
                    return Err(ConfigError::Read { path: default_path.to_path_buf(), source });
                }
            },
        };
        for &(variable, key, set) in ENV_OVERRIDES {
            if let Some(value) = env(variable, key)? {
                set(&mut config, value);
            }
        }
        config.validate()?;
        Ok(config)
    }

    /// Parse a TOML document over the defaults. `path` is for messages.
    /// The result is not checked: [`Config::load`] is the way in.
    fn from_toml(text: &str, path: &Path) -> Result<Config, ConfigError> {
        toml::from_str(text).map_err(|error| ConfigError::Parse {
            path: path.to_path_buf(),
            message: error.to_string(),
        })
    }

    /// Check ranges and cross-field rules.
    fn validate(&self) -> Result<(), ConfigError> {
        let value =
            |key: &'static str, message: &str| ConfigError::Value { key, message: message.into() };
        if !(1..=64).contains(&self.snapfs.threads) {
            return Err(value("snapfs.threads", "must be between 1 and 64"));
        }
        if self.snapfs.congestion_threshold > self.snapfs.max_background {
            return Err(value(
                "snapfs.congestion_threshold",
                "must not exceed snapfs.max_background",
            ));
        }
        if self.fetch.neighbour_max_blobs == 0 {
            return Err(value("fetch.neighbour_max_blobs", "must be at least 1"));
        }
        if self.snapfs.node_table_reserve_bytes < 1 << 20 {
            return Err(value("snapfs.node_table_reserve_bytes", "must be at least 1 MiB"));
        }
        if self.lease.renew_secs >= self.lease.duration_secs {
            return Err(value("lease.renew_secs", "must be shorter than lease.duration_secs"));
        }
        for (key, path) in [
            ("node.state_dir", &self.node.state_dir),
            ("node.run_dir", &self.node.run_dir),
            ("node.slot_root", &self.node.slot_root),
            ("node.bin_dir", &self.node.bin_dir),
            ("volume.path", &self.volume.path),
        ] {
            if !path.is_absolute() {
                return Err(value(key, "must be an absolute path"));
            }
        }
        // The two paths of the hook command (`hook_command`).
        for (key, path) in
            [("node.bin_dir", &self.node.bin_dir), ("node.run_dir", &self.node.run_dir)]
        {
            if !hook_safe(path) {
                return Err(value(
                    key,
                    "is part of the fsmonitor hook command, which git reads from a \
                     configuration file and runs through the shell: only ASCII letters, \
                     digits and the characters /._-+,:@ are allowed",
                ));
            }
        }
        Ok(())
    }

    /// The node state layout.
    #[must_use]
    pub fn node_layout(&self) -> NodeLayout {
        NodeLayout::new(&self.node.state_dir)
    }

    /// The run-time layout.
    #[must_use]
    pub fn run_layout(&self) -> RunLayout {
        RunLayout::new(&self.node.run_dir)
    }

    /// The command line of `hr-holder` for this configuration, without
    /// the program name. The holder links no configuration reader: it is
    /// the one process whose death loses the session, so it takes these
    /// numbers as arguments and has no defaults of its own. A service
    /// unit runs `hr-holder $(hr holder-args)`.
    #[must_use]
    pub fn holder_args(&self) -> Vec<String> {
        let snapfs = &self.snapfs;
        [
            ("--run-dir", self.node.run_dir.display().to_string()),
            ("--threads", snapfs.threads.to_string()),
            ("--max-background", snapfs.max_background.to_string()),
            ("--congestion-threshold", snapfs.congestion_threshold.to_string()),
            ("--park-timeout-ms", snapfs.park_timeout_ms.to_string()),
            ("--node-table-reserve", snapfs.node_table_reserve_bytes.to_string()),
        ]
        .into_iter()
        .flat_map(|(name, value)| [name.to_owned(), value])
        .collect()
    }

    /// The hook command written into every `config.worktree`:
    /// `<bin_dir>/hr-fsmonitor --wt <id>`, with `--sock <path>` appended
    /// only when the agent socket is not at the default run directory.
    ///
    /// The text goes into the file unquoted and git runs it through the
    /// shell. For a configuration that [`Config::load`] returned, git
    /// reads back exactly this text and the shell splits it into exactly
    /// these words: the load refuses a `node.bin_dir` or `node.run_dir`
    /// that is relative or holds a character either of them would read
    /// as syntax. A configuration built in code is not checked.
    #[must_use]
    pub fn hook_command(&self, worktree: hr_common::WorktreeId) -> String {
        let hook = self.node.bin_dir.join("hr-fsmonitor");
        let mut command = format!("{} --wt {worktree}", hook.display());
        if self.node.run_dir != NodeConfig::default().run_dir {
            command.push_str(&format!(" --sock {}", self.run_layout().agent_socket().display()));
        }
        command
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::process::Command;

    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    /// A directory of this test process, removed by the caller.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hr-api-config-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Load `text` as the explicit file, with no environment.
    fn load_text(dir: &Path, text: &str) -> Result<Config, ConfigError> {
        let path = dir.join("case.toml");
        std::fs::write(&path, text).unwrap();
        Config::load(Some(&path), &no_env)
    }

    #[test]
    fn defaults_are_valid_and_match_the_architecture() {
        let config = Config::default();
        config.validate().unwrap();
        Config::rig().validate().unwrap();
        assert_eq!(config.snapfs.threads, 12);
        assert_eq!((config.snapfs.max_background, config.snapfs.congestion_threshold), (256, 192));
        assert_eq!(
            (config.fetch.neighbour_max_blobs, config.fetch.neighbour_max_bytes),
            (256, 8 << 20)
        );
        assert_eq!(config.store.max_bytes, 20 << 30);
        assert_eq!(config.node_layout().mirror(), Path::new("/var/lib/hyperrepo/mirror.git"));
        assert!(Config::rig().run_layout().snap_mount().starts_with("/tmp"));
    }

    #[test]
    fn every_default_is_the_stated_value() {
        // Each default, written out a second time: a default that changes
        // changes what every node without that key does.
        let stated = Config {
            node: NodeConfig {
                state_dir: "/var/lib/hyperrepo".into(),
                run_dir: "/run/hyperrepo".into(),
                slot_root: "/hr/wt".into(),
                bin_dir: "/hr/bin".into(),
                node_id: String::new(),
            },
            volume: VolumeConfig { path: "/var/lib/hyperrepo/volume".into() },
            server: ServerEndpoint {
                endpoint: "http://127.0.0.1:7411".into(),
                connect_timeout_ms: 2_000,
                call_timeout_ms: 10_000,
            },
            repo: RepoConfig {
                name: "monorepo".into(),
                pinned_refs: vec!["refs/heads/main".into()],
                unvouched_roots: vec!["node_modules".into(), "target".into()],
                git: "git".into(),
                push_url: String::new(),
                owner_uid: 1000,
                owner_gid: 1000,
            },
            snapfs: SnapfsConfig {
                threads: 12,
                max_background: 256,
                congestion_threshold: 192,
                park_timeout_ms: 10_000,
                node_table_reserve_bytes: 1_073_741_824,
                pin_ttl_ms: 60_000,
                prewarm_probe_names: [
                    ".gitignore",
                    ".ignore",
                    ".rgignore",
                    ".git",
                    ".gitattributes",
                ]
                .map(String::from)
                .to_vec(),
            },
            fetch: FetchConfig {
                neighbour_max_blobs: 256,
                neighbour_max_bytes: 8_388_608,
                bulk_after_batches: 32,
                bulk_after_blobs: 2_000,
            },
            store: StoreConfig { max_bytes: 21_474_836_480, templates_kept: 64 },
            mirror: MirrorConfig {
                url: String::new(),
                fetch_min_interval_ms: 1_000,
                repack_above_packs: 16,
            },
            lease: LeaseConfig { duration_secs: 604_800, renew_secs: 3_600 },
            service: ServiceConfig {
                listen: "127.0.0.1:7411".into(),
                state_dir: "/var/lib/hyperrepo-server".into(),
                upstream: String::new(),
                watched_refs: vec!["refs/heads/main".into()],
                poll_interval_ms: 1_000,
                resolve_lfs: true,
            },
        };
        assert_eq!(Config::default(), stated);
        // The rig differs in four paths and in nothing else.
        let mut rig = stated;
        rig.node.run_dir = "/tmp/hyperrepo/run".into();
        rig.node.slot_root = "/tmp/hyperrepo/wt".into();
        rig.node.bin_dir = "/var/lib/hyperrepo/bin".into();
        rig.service.state_dir = "/var/lib/hyperrepo/server".into();
        assert_eq!(Config::rig(), rig);
    }

    #[test]
    fn holder_arguments_carry_every_number_the_holder_needs() {
        let mut config = Config::rig();
        config.snapfs.threads = 4;
        assert_eq!(
            config.holder_args().join(" "),
            "--run-dir /tmp/hyperrepo/run --threads 4 --max-background 256 \
             --congestion-threshold 192 --park-timeout-ms 10000 --node-table-reserve 1073741824"
        );
    }

    #[test]
    fn a_file_overrides_defaults_and_the_environment_overrides_the_file() {
        let dir = scratch("layers");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[node]\nstate_dir = \"/srv/hr\"\n[snapfs]\nthreads = 4\n").unwrap();
        let env: HashMap<&str, &str> =
            [("HR_STATE_DIR", "/env/hr"), ("HR_SERVER", "http://server:1")].into();
        let read = |name: &str| env.get(name).map(|value| (*value).to_owned());
        let config = Config::load(Some(&path), &read).unwrap();
        assert_eq!(config.node.state_dir, Path::new("/env/hr"));
        assert_eq!(config.server.endpoint, "http://server:1");
        assert_eq!(config.snapfs.threads, 4);
        assert_eq!(config.snapfs.max_background, 256);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_environment_override_sets_its_key_and_nothing_else() {
        let dir = scratch("env");
        let absent = dir.join("absent.toml");
        // The file sets all six keys, so each override is seen to win.
        let file = dir.join("config.toml");
        std::fs::write(
            &file,
            "[node]\nstate_dir = \"/file/state\"\nrun_dir = \"/file/run\"\n\
             slot_root = \"/file/wt\"\n[volume]\npath = \"/file/volume\"\n\
             [server]\nendpoint = \"http://file:1\"\n[repo]\ngit = \"/file/git\"\n",
        )
        .unwrap();
        let from_file = Config::load(Some(&file), &no_env).unwrap();
        assert_eq!(from_file.repo.git, Path::new("/file/git"));
        // The variable, its value, and what it must change.
        type Case = (&'static str, &'static str, fn(&mut Config));
        let cases: [Case; 6] = [
            ("HR_STATE_DIR", "/env/state", |config| config.node.state_dir = "/env/state".into()),
            ("HR_RUN_DIR", "/env/run", |config| config.node.run_dir = "/env/run".into()),
            ("HR_SLOT_ROOT", "/env/wt", |config| config.node.slot_root = "/env/wt".into()),
            ("HR_VOLUME", "/env/volume", |config| config.volume.path = "/env/volume".into()),
            ("HR_SERVER", "http://env:2", |config| config.server.endpoint = "http://env:2".into()),
            ("HR_GIT", "/env/git", |config| config.repo.git = "/env/git".into()),
        ];
        assert_eq!(
            cases.map(|(variable, ..)| variable).to_vec(),
            ENV_OVERRIDES.iter().map(|(variable, ..)| *variable).collect::<Vec<_>>()
        );
        for (variable, value, expect) in cases {
            let read = |name: &str| (name == variable).then(|| value.to_owned());
            for (explicit, base) in [(None, Config::default()), (Some(&*file), from_file.clone())] {
                let mut expected = base;
                expect(&mut expected);
                let loaded = Config::load_from(explicit, &read, &absent).unwrap();
                assert_eq!(loaded, expected, "{variable} over {explicit:?}");
            }
        }
        // Nothing else in the environment is read: these are the names
        // a load asks for.
        let asked = std::cell::RefCell::new(Vec::new());
        let record = |name: &str| {
            asked.borrow_mut().push(name.to_owned());
            None
        };
        assert_eq!(Config::load_from(None, &record, &absent).unwrap(), Config::default());
        assert_eq!(
            asked.into_inner(),
            [
                "HR_CONFIG",
                "HR_STATE_DIR",
                "HR_RUN_DIR",
                "HR_SLOT_ROOT",
                "HR_VOLUME",
                "HR_SERVER",
                "HR_GIT"
            ]
        );
        // An override is checked like a value of the file.
        let relative = |name: &str| (name == "HR_SLOT_ROOT").then(|| "wt".to_owned());
        let error = Config::load_from(None, &relative, &absent).unwrap_err();
        assert!(matches!(error, ConfigError::Value { key: "node.slot_root", .. }), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_file_is_the_explicit_path_then_hr_config_then_the_default_path() {
        fn threads(
            explicit: Option<&Path>,
            env: &dyn Fn(&str) -> Option<String>,
            default: &Path,
        ) -> Result<u32, ConfigError> {
            Config::load_from(explicit, env, default).map(|config| config.snapfs.threads)
        }
        let dir = scratch("sources");
        let file = |name: &str, threads: u32| {
            let path = dir.join(name);
            std::fs::write(&path, format!("[snapfs]\nthreads = {threads}\n")).unwrap();
            path
        };
        let (explicit, named, default) =
            (file("explicit.toml", 2), file("named.toml", 3), file("default.toml", 4));
        let absent = dir.join("absent.toml");
        let named_text = named.to_str().unwrap().to_owned();
        let by_env = |name: &str| (name == "HR_CONFIG").then(|| named_text.clone());
        assert_eq!(threads(Some(explicit.as_path()), &by_env, &default).unwrap(), 2);
        assert_eq!(threads(None, &by_env, &default).unwrap(), 3);
        assert_eq!(threads(None, &no_env, &default).unwrap(), 4);
        // No file at the default path is the defaults; a file named in
        // either way must exist; a default path that cannot be read is
        // an error, not the defaults.
        assert_eq!(Config::load_from(None, &no_env, &absent).unwrap(), Config::default());
        assert_eq!(
            threads(Some(absent.as_path()), &by_env, &default).unwrap_err().code(),
            "config.read"
        );
        let gone = |name: &str| (name == "HR_CONFIG").then(|| "/no/such/hyperrepo.toml".to_owned());
        assert_eq!(threads(None, &gone, &default).unwrap_err().code(), "config.read");
        assert_eq!(threads(None, &no_env, &dir).unwrap_err().code(), "config.read");
        // The default file is parsed and checked like any other.
        std::fs::write(&default, "[snapfs]\nthread = 4\n").unwrap();
        assert_eq!(threads(None, &no_env, &default).unwrap_err().code(), "config.parse");
        std::fs::write(&default, "[snapfs]\nthreads = 0\n").unwrap();
        assert_eq!(threads(None, &no_env, &default).unwrap_err().code(), "config.value");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn typos_bad_values_and_missing_files_are_errors() {
        let path = Path::new("test.toml");
        let unknown = Config::from_toml("[snapfs]\nthread = 4\n", path).unwrap_err();
        assert_eq!(unknown.code(), "config.parse");
        let mut config = Config::default();
        config.snapfs.threads = 0;
        assert_eq!(config.validate().unwrap_err().code(), "config.value");
        let missing =
            Config::load(Some(Path::new("/no/such/hyperrepo.toml")), &no_env).unwrap_err();
        assert_eq!(missing.code(), "config.read");
    }

    #[test]
    fn an_unknown_key_is_refused_in_every_section() {
        let dir = scratch("unknown");
        let sections = [
            "node", "volume", "server", "repo", "snapfs", "fetch", "store", "mirror", "lease",
            "service",
        ];
        for section in sections {
            // The section itself is known: empty, it loads as the defaults.
            assert_eq!(load_text(&dir, &format!("[{section}]\n")).unwrap(), Config::default());
            let error = load_text(&dir, &format!("[{section}]\nzz_unknown = 1\n")).unwrap_err();
            assert_eq!(error.code(), "config.parse", "[{section}]");
            assert!(error.to_string().contains("zz_unknown"), "{error}");
        }
        for text in [
            "zz_unknown = 1\n",
            "[zz_unknown]\nkey = 1\n",
            "[node.zz_unknown]\nkey = 1\n",
            // A value of the wrong type, and text that is not TOML.
            "[snapfs]\nthreads = \"four\"\n",
            "[snapfs]\nthreads = -1\n",
            "[node]\nstate_dir = 7\n",
            "[snapfs\n",
            // `service.retention_days` had no reader and is no key any more.
            "[service]\nretention_days = 30\n",
        ] {
            assert_eq!(load_text(&dir, text).unwrap_err().code(), "config.parse", "{text}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_rule_of_the_checks_refuses_its_case_and_accepts_its_edge() {
        let dir = scratch("rules");
        let refused: [(&str, &str); 17] = [
            ("[snapfs]\nthreads = 0\n", "snapfs.threads"),
            ("[snapfs]\nthreads = 65\n", "snapfs.threads"),
            (
                "[snapfs]\nmax_background = 8\ncongestion_threshold = 9\n",
                "snapfs.congestion_threshold",
            ),
            ("[snapfs]\nmax_background = 191\n", "snapfs.congestion_threshold"),
            ("[fetch]\nneighbour_max_blobs = 0\n", "fetch.neighbour_max_blobs"),
            ("[snapfs]\nnode_table_reserve_bytes = 1048575\n", "snapfs.node_table_reserve_bytes"),
            ("[lease]\nduration_secs = 60\nrenew_secs = 60\n", "lease.renew_secs"),
            ("[lease]\nrenew_secs = 604801\n", "lease.renew_secs"),
            ("[node]\nstate_dir = \"state\"\n", "node.state_dir"),
            ("[node]\nrun_dir = \"run\"\n", "node.run_dir"),
            ("[node]\nslot_root = \"\"\n", "node.slot_root"),
            ("[node]\nbin_dir = \"tools\"\n", "node.bin_dir"),
            ("[volume]\npath = \"./volume\"\n", "volume.path"),
            // Absolute, and not what git or the shell would read back.
            ("[node]\nrun_dir = \"/run/hr#1\"\n", "node.run_dir"),
            ("[node]\nrun_dir = \"/run/hr;1\"\n", "node.run_dir"),
            ("[node]\nbin_dir = \"/opt/hr \\\"v2\\\"/bin\"\n", "node.bin_dir"),
            ("[node]\nbin_dir = \"/opt/caf\\u00e9/bin\"\n", "node.bin_dir"),
        ];
        for (text, key) in refused {
            match load_text(&dir, text) {
                Err(ConfigError::Value { key: found, .. }) => assert_eq!(found, key, "{text}"),
                other => panic!("{text}: {other:?}"),
            }
        }
        for accepted in [
            "[snapfs]\nthreads = 1\n",
            "[snapfs]\nthreads = 64\n",
            "[snapfs]\nmax_background = 192\n",
            "[fetch]\nneighbour_max_blobs = 1\n",
            "[snapfs]\nnode_table_reserve_bytes = 1048576\n",
            "[lease]\nduration_secs = 60\nrenew_secs = 59\n",
            "[node]\nbin_dir = \"/opt/hr.A_b-c+d,e:f@g/bin9\"\nrun_dir = \"/run/hr.A_b-c+d,e:f@g\"\n",
            // The other paths are in no command line: any absolute path.
            "[node]\nstate_dir = \"/srv/hr #1\"\nslot_root = \"/srv/caf\\u00e9\"\n",
        ] {
            load_text(&dir, accepted).unwrap_or_else(|error| panic!("{accepted}: {error}"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_hook_paths_take_only_what_git_and_the_shell_read_literally() {
        // Every ASCII character but NUL and `/`, in the middle of each of
        // the two paths of the hook command. `tests/hook_git.rs` shows
        // with git and sh that the accepted ones are read back as written.
        let accepted = |c: char| c.is_ascii_alphanumeric() || "._-+,:@".contains(c);
        for c in (1u8..=127).map(char::from).filter(|c| *c != '/') {
            let mut bin = Config::default();
            bin.node.bin_dir = format!("/opt/a{c}b/bin").into();
            let mut run = Config::default();
            run.node.run_dir = format!("/run/a{c}b").into();
            for (config, key) in [(bin, "node.bin_dir"), (run, "node.run_dir")] {
                match config.validate() {
                    Ok(()) => assert!(accepted(c), "{c:?} was accepted in {key}"),
                    Err(ConfigError::Value { key: found, .. }) => {
                        assert!(
                            !accepted(c) && found == key,
                            "{c:?} was refused in {key}: {found}"
                        );
                    }
                    Err(other) => panic!("{c:?}: {other}"),
                }
            }
        }
    }

    #[test]
    fn the_hook_command_is_the_pinned_string() {
        let id: hr_common::WorktreeId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        assert_eq!(
            Config::default().hook_command(id),
            "/hr/bin/hr-fsmonitor --wt 01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert!(Config::rig().hook_command(id).ends_with(" --sock /tmp/hyperrepo/run/agent.sock"));
    }

    /// Set in the child process of the test below.
    const CHILD: &str = "HR_API_TEST_LOAD_CHILD";
    const CHILD_TEST: &str =
        "config::tests::a_binary_does_not_lose_an_environment_value_that_is_not_utf8";

    #[test]
    fn a_binary_does_not_lose_an_environment_value_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;

        if std::env::var_os(CHILD).is_some() {
            // The child: load exactly as the binaries do.
            match Config::load(None, &|name| std::env::var(name).ok()) {
                Ok(config) => {
                    println!("CHILD ok {:?} {:?}", config.node.slot_root, config.snapfs.threads);
                }
                Err(error) => println!("CHILD err {} {error}", error.code()),
            }
            return;
        }
        let dir = scratch("child");
        let file = dir.join("config.toml");
        std::fs::write(&file, "[snapfs]\nthreads = 7\n").unwrap();
        let child = |variable: &str, value: &std::ffi::OsStr| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", CHILD_TEST, "--nocapture"]).env(CHILD, "1");
            for (name, ..) in ENV_OVERRIDES {
                command.env_remove(name);
            }
            command.env(ENV_CONFIG, &file).env(variable, value);
            let output = command.output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.lines()
                .find_map(|line| line.find("CHILD ").map(|at| line[at..].to_owned()))
                .unwrap_or_else(|| panic!("the child did not report: {text}"))
        };
        // The control: a UTF-8 value is honoured, and so is the file.
        assert_eq!(
            child("HR_SLOT_ROOT", std::ffi::OsStr::new("/srv/hr/wt")),
            "CHILD ok \"/srv/hr/wt\" 7"
        );
        // `std::env::var(name).ok()` reports each of these as unset.
        let bytes = std::ffi::OsStr::from_bytes(b"/srv/hr-\xfe/x");
        let variables = ENV_OVERRIDES.iter().map(|(variable, ..)| *variable).chain([ENV_CONFIG]);
        for variable in variables {
            let line = child(variable, bytes);
            assert!(
                line.starts_with("CHILD err config.value ") && line.contains(variable),
                "{variable}: {line}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
