//! `hr init`: generate a ready-to-run single-node local `config.toml`.
//!
//! Creates the local state, runtime, slot, volume, and server directories,
//! picks a runtime directory on a separate mount from the volume when one
//! is available (required on Linux by `Mounter::upper_in_use`), writes a
//! clean TOML configuration, and validates it through [`Config::load`]
//! before moving it into place.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use hr_api::Config;
use hr_common::error::{Classify, ErrorKind};
use hr_worktree::git::{GitCall, GitRunner};

/// Parsed arguments for `hr init`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InitRequest {
    /// Local Git repository path or remote URL (`--repo`). Defaults to the
    /// caller's working directory.
    pub repo: Option<String>,
    /// Persistent state root for node, volume, and server data (`--root`).
    pub root: Option<PathBuf>,
    /// Runtime directory for sockets, snapfs mount, and slots (`--run-dir`).
    pub run_dir: Option<PathBuf>,
    /// Listen address for `hyperrepo-server` (`--listen`).
    pub listen: Option<String>,
    /// Repository name (`--name`).
    pub name: Option<String>,
    /// Default watched and pinned Git ref (`--ref`).
    pub git_ref: Option<String>,
    /// Configure `owner_uid = 0` and `owner_gid = 0` for rootless
    /// `unshare -Urm` operation (`--rootless`).
    pub rootless: bool,
    /// Overwrite an existing configuration file (`--force`).
    pub force: bool,
}

/// What `hr init` generated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitReport {
    /// Path of the generated configuration file.
    pub config: PathBuf,
    /// Repository name.
    pub repo: String,
    /// Upstream Git path or URL mirrored by `hyperrepo-server`.
    pub upstream: String,
    /// Watched and pinned ref.
    pub git_ref: String,
    /// Whether rootless (`uid = 0, gid = 0`) ownership was configured.
    pub rootless: bool,
    /// `node.state_dir`.
    pub state_dir: PathBuf,
    /// `node.run_dir`.
    pub run_dir: PathBuf,
    /// `node.slot_root`.
    pub slot_root: PathBuf,
    /// `volume.path`.
    pub volume_path: PathBuf,
    /// `node.bin_dir`.
    pub bin_dir: PathBuf,
    /// `service.state_dir`.
    pub server_state_dir: PathBuf,
    /// `service.listen`.
    pub server_listen: String,
    /// `server.endpoint`.
    pub server_endpoint: String,
    /// Configured `repo.owner_uid`.
    pub owner_uid: u32,
    /// Configured `repo.owner_gid`.
    pub owner_gid: u32,
}

impl InitReport {
    /// Machine-readable JSON output for `hr --json init`.
    #[must_use]
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "initialized": {
                "config": self.config,
                "repo": self.repo,
                "upstream": self.upstream,
                "ref": self.git_ref,
                "rootless": self.rootless,
                "state_dir": self.state_dir,
                "run_dir": self.run_dir,
                "slot_root": self.slot_root,
                "volume_path": self.volume_path,
                "bin_dir": self.bin_dir,
                "server_state_dir": self.server_state_dir,
                "server_listen": self.server_listen,
                "server_endpoint": self.server_endpoint,
                "owner_uid": self.owner_uid,
                "owner_gid": self.owner_gid,
            }
        })
    }

    /// Human-readable output with quickstart commands.
    #[must_use]
    pub fn render_text(&self) -> String {
        let cfg = self.config.display();
        let mut out = String::new();
        let _ = writeln!(out, "wrote {cfg}");
        let _ = writeln!(out, "repo: {} ({}, ref {})", self.repo, self.upstream, self.git_ref);
        let _ = writeln!(out, "state: {}", self.state_dir.display());
        let _ =
            writeln!(out, "run: {} (slots: {})", self.run_dir.display(), self.slot_root.display());
        let _ = writeln!(out, "volume: {}", self.volume_path.display());
        let _ = writeln!(
            out,
            "server: {} (state: {})",
            self.server_endpoint,
            self.server_state_dir.display()
        );
        let _ = writeln!(out);
        let _ = writeln!(out, "Next steps:");
        let _ = writeln!(out, "  export HR_CONFIG={cfg}");
        if self.rootless {
            let _ = writeln!(out, "  # Start the rootless local stack (Linux with /dev/fuse):");
            let _ = writeln!(out, "  unshare -Urm sh -c '");
            let _ = writeln!(out, "    mount --make-rshared /");
            let _ = writeln!(out, "    hyperrepo-server --config \"$HR_CONFIG\" &");
            let _ = writeln!(out, "    hr-holder $(hr --config \"$HR_CONFIG\" holder-args) &");
            let _ = writeln!(out, "    sleep 0.5 && snapfs --config \"$HR_CONFIG\" &");
            let _ = writeln!(out, "    sleep 0.5 && hyperrepod --config \"$HR_CONFIG\" &");
            let _ = writeln!(out, "    exec \"${{SHELL:-sh}}\"'");
        } else {
            let _ = writeln!(out, "  # Start the local stack:");
            let _ = writeln!(out, "  hyperrepo-server --config \"$HR_CONFIG\" &");
            let _ = writeln!(out, "  hr-holder $(hr --config \"$HR_CONFIG\" holder-args) &");
            let _ = writeln!(out, "  snapfs --config \"$HR_CONFIG\" &");
            let _ = writeln!(out, "  hyperrepod --config \"$HR_CONFIG\" &");
        }
        let _ = writeln!(out, "  hr hello && hr create --base {}", self.git_ref);
        out
    }
}

/// Errors returned by `hr init`.
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    /// Target config already exists and `--force` was not passed.
    #[error("configuration already exists at {} (pass --force to overwrite)", .0.display())]
    Exists(PathBuf),
    /// An invalid argument or unusable path.
    #[error("{0}")]
    Invalid(String),
    /// A filesystem error while creating directories or writing the file.
    #[error("{op} {}: {source}", path.display())]
    Io {
        /// What failed.
        op: &'static str,
        /// The path involved.
        path: PathBuf,
        /// The underlying OS error.
        source: std::io::Error,
    },
    /// The generated configuration did not pass [`Config::load`].
    #[error("generated configuration is invalid: {0}")]
    Validate(#[from] hr_api::ConfigError),
}

impl Classify for InitError {
    fn kind(&self) -> ErrorKind {
        match self {
            InitError::Exists(_) => ErrorKind::Refused,
            InitError::Invalid(_) | InitError::Validate(_) => ErrorKind::Invalid,
            InitError::Io { .. } => ErrorKind::Unavailable,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            InitError::Exists(_) => "cli.init.exists",
            InitError::Invalid(_) => "cli.init.invalid",
            InitError::Io { .. } => "cli.init.io",
            InitError::Validate(_) => "cli.init.validate",
        }
    }
}

/// Generate a single-node local configuration file and create its directories.
pub fn run(
    request: &InitRequest,
    explicit_config: Option<&Path>,
    git: &dyn GitRunner,
    cwd: &Path,
) -> Result<InitReport, InitError> {
    let raw_repo = request.repo.clone().unwrap_or_else(|| cwd.display().to_string());
    let (upstream, local_repo) = resolve_repo(&raw_repo, git, cwd);
    let repo_name = match &request.name {
        Some(name) => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err(InitError::Invalid("--name must not be empty".into()));
            }
            trimmed.to_owned()
        }
        None => infer_repo_name(&upstream),
    };
    let git_ref = match &request.git_ref {
        Some(value) => normalize_ref(value)?,
        None => local_repo
            .as_deref()
            .and_then(|repo| detect_head_ref(git, repo))
            .unwrap_or_else(|| "refs/heads/main".to_owned()),
    };

    let root = match &request.root {
        Some(path) => absolutize(cwd, path),
        None => default_root(&repo_name),
    };

    let config_path = if let Some(path) = explicit_config {
        absolutize(cwd, path)
    } else if let Some(env_path) = env_non_empty("HR_CONFIG") {
        absolutize(cwd, Path::new(&env_path))
    } else {
        root.join("config.toml")
    };

    if config_path.exists() && !request.force {
        return Err(InitError::Exists(config_path));
    }

    let state_dir = root.join("node");
    let volume_path = root.join("volume");
    let server_state_dir = root.join("server");

    for dir in [&root, &state_dir, &volume_path, &server_state_dir] {
        create_dir(dir)?;
    }

    let (current_uid, current_gid) = current_owner(&root);
    let rootless = request.rootless || in_one_identity_namespace();
    let (owner_uid, owner_gid) = if rootless { (0, 0) } else { (current_uid, current_gid) };

    let run_dir = match &request.run_dir {
        Some(path) => absolutize(cwd, path),
        None => default_run_dir(&repo_name, &root, current_uid),
    };
    let slot_root = run_dir.join("wt");
    create_dir(&run_dir)?;
    create_dir(&slot_root)?;
    if let Some(parent) = config_path.parent() {
        create_dir(parent)?;
    }

    let bin_dir = detect_bin_dir();
    let git_bin = detect_git_bin();

    let raw_listen = request.listen.as_deref().unwrap_or("127.0.0.1:7411").trim();
    if raw_listen.is_empty() {
        return Err(InitError::Invalid("--listen must not be empty".into()));
    }
    let (server_listen, server_endpoint) = resolve_endpoints(raw_listen);

    let report = InitReport {
        config: config_path.clone(),
        repo: repo_name,
        upstream,
        git_ref,
        rootless,
        state_dir,
        run_dir,
        slot_root,
        volume_path,
        bin_dir,
        server_state_dir,
        server_listen,
        server_endpoint,
        owner_uid,
        owner_gid,
    };

    let toml_text = render_toml(&report, &git_bin);

    // Write to a sibling temp file, validate with `Config::load`, then
    // atomically rename so a broken config is never placed at `config_path`.
    let tmp_path = config_path.with_extension(format!("toml.tmp.{}", std::process::id()));
    std::fs::write(&tmp_path, &toml_text).map_err(|source| InitError::Io {
        op: "write",
        path: tmp_path.clone(),
        source,
    })?;
    let loaded = Config::load(Some(&tmp_path), &|_| None);
    if let Err(error) = loaded {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(InitError::Validate(error));
    }
    std::fs::rename(&tmp_path, &config_path).map_err(|source| {
        let _ = std::fs::remove_file(&tmp_path);
        InitError::Io { op: "rename", path: config_path.clone(), source }
    })?;

    Ok(report)
}

fn render_toml(report: &InitReport, git_bin: &Path) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "# Generated by `hr init` for single-node local use.");
    let _ = writeln!(text);
    let _ = writeln!(text, "[node]");
    let _ = writeln!(text, "state_dir = {}", toml_string(&report.state_dir.display().to_string()));
    let _ = writeln!(text, "run_dir = {}", toml_string(&report.run_dir.display().to_string()));
    let _ = writeln!(text, "slot_root = {}", toml_string(&report.slot_root.display().to_string()));
    let _ = writeln!(text, "bin_dir = {}", toml_string(&report.bin_dir.display().to_string()));
    let _ = writeln!(text);
    let _ = writeln!(text, "[volume]");
    let _ = writeln!(text, "path = {}", toml_string(&report.volume_path.display().to_string()));
    let _ = writeln!(text);
    let _ = writeln!(text, "[server]");
    let _ = writeln!(text, "endpoint = {}", toml_string(&report.server_endpoint));
    let _ = writeln!(text);
    let _ = writeln!(text, "[repo]");
    let _ = writeln!(text, "name = {}", toml_string(&report.repo));
    let _ = writeln!(text, "pinned_refs = [{}]", toml_string(&report.git_ref));
    let _ = writeln!(text, "git = {}", toml_string(&git_bin.display().to_string()));
    let _ = writeln!(text, "push_url = {}", toml_string(&report.upstream));
    let _ = writeln!(text, "owner_uid = {}", report.owner_uid);
    let _ = writeln!(text, "owner_gid = {}", report.owner_gid);
    let _ = writeln!(text);
    let _ = writeln!(text, "[service]");
    let _ = writeln!(text, "listen = {}", toml_string(&report.server_listen));
    let _ = writeln!(
        text,
        "state_dir = {}",
        toml_string(&report.server_state_dir.display().to_string())
    );
    let _ = writeln!(text, "upstream = {}", toml_string(&report.upstream));
    let _ = writeln!(text, "watched_refs = [{}]", toml_string(&report.git_ref));
    text
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn create_dir(path: &Path) -> Result<(), InitError> {
    std::fs::create_dir_all(path).map_err(|source| InitError::Io {
        op: "create",
        path: path.to_path_buf(),
        source,
    })
}

fn absolutize(cwd: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) };
    joined.components().collect()
}

fn is_remote_url(value: &str) -> bool {
    if value.contains("://") {
        return true;
    }
    // SCP-like syntax: `user@host:path` (colon before any slash).
    if let Some(colon) = value.find(':') {
        let prefix = &value[..colon];
        if !prefix.is_empty() && !prefix.contains('/') && prefix.contains('@') {
            return true;
        }
    }
    false
}

fn resolve_repo(raw: &str, git: &dyn GitRunner, cwd: &Path) -> (String, Option<PathBuf>) {
    if is_remote_url(raw) {
        return (raw.to_owned(), None);
    }
    let abs = absolutize(cwd, Path::new(raw));
    let canonical = std::fs::canonicalize(&abs).unwrap_or(abs);
    if canonical.is_dir() {
        if let Some(top) = git_stdout(git, &canonical, &["rev-parse", "--show-toplevel"]) {
            let root = PathBuf::from(top);
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            return (root.display().to_string(), Some(root));
        }
        if git_stdout(git, &canonical, &["rev-parse", "--is-bare-repository"]).as_deref()
            == Some("true")
        {
            return (canonical.display().to_string(), Some(canonical));
        }
        return (canonical.display().to_string(), Some(canonical));
    }
    (canonical.display().to_string(), None)
}

fn detect_head_ref(git: &dyn GitRunner, repo: &Path) -> Option<String> {
    // Stock git owns gitdir inspection (INV-GIT-OWNS-STATE).
    let ref_name = git_stdout(git, repo, &["rev-parse", "--symbolic-full-name", "@"])?;
    ref_name.starts_with("refs/").then_some(ref_name)
}

fn git_stdout(git: &dyn GitRunner, cwd: &Path, args: &[&str]) -> Option<String> {
    let output = git.run(&GitCall { cwd, args, env: &[], run_as: None }).ok()?;
    if output.code != Some(0) {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn infer_repo_name(upstream: &str) -> String {
    let trimmed = upstream.trim_end_matches('/');
    let tail = trimmed.rsplit(['/', ':']).next().unwrap_or("");
    let stem = tail.strip_suffix(".git").unwrap_or(tail);
    let sanitized: String = stem
        .chars()
        .map(
            |ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') { ch } else { '-' }
            },
        )
        .collect();
    let clean = sanitized.trim_matches(['-', '.']);
    if clean.is_empty() { "repo".to_owned() } else { clean.to_owned() }
}

fn normalize_ref(raw: &str) -> Result<String, InitError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(InitError::Invalid("--ref must not be empty".into()));
    }
    if trimmed.starts_with("refs/") {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("refs/heads/{trimmed}"))
    }
}

fn resolve_endpoints(raw: &str) -> (String, String) {
    if let Some(listen) = raw.strip_prefix("http://") {
        (listen.to_owned(), raw.to_owned())
    } else if raw.starts_with("https://") || raw.starts_with("unix:") {
        (raw.to_owned(), raw.to_owned())
    } else {
        (raw.to_owned(), format!("http://{raw}"))
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn default_root(repo_name: &str) -> PathBuf {
    if let Some(xdg) = env_non_empty("XDG_DATA_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return path.join("hyperrepo").join(repo_name);
        }
    }
    if let Some(home) = env_non_empty("HOME") {
        let path = PathBuf::from(home);
        if path.is_absolute() {
            return path.join(".local/share/hyperrepo").join(repo_name);
        }
    }
    PathBuf::from("/var/tmp/hyperrepo").join(repo_name)
}

fn hook_safe(path: &Path) -> bool {
    path.is_absolute()
        && path
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+,:@".contains(byte))
}

fn default_run_dir(repo_name: &str, root: &Path, uid: u32) -> PathBuf {
    let mut candidates = Vec::new();
    if let Some(runtime) = env_non_empty("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(runtime).join("hr").join(repo_name));
    }
    candidates.push(PathBuf::from(format!("/dev/shm/hr-{uid}")).join(repo_name));
    candidates.push(PathBuf::from(format!("/tmp/hr-{uid}")).join(repo_name));

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let root_dev = existing_ancestor_meta(root).map(|meta| meta.dev());
        if let Some(dev) = root_dev {
            for candidate in &candidates {
                if hook_safe(candidate)
                    && let Some(meta) = existing_ancestor_meta(candidate)
                    && meta.dev() != dev
                    && can_use_dir(candidate)
                {
                    return candidate.clone();
                }
            }
        }
    }
    let _ = root;
    for candidate in &candidates {
        if hook_safe(candidate) && can_use_dir(candidate) {
            return candidate.clone();
        }
    }
    PathBuf::from(format!("/tmp/hr-{uid}")).join(repo_name)
}

fn existing_ancestor_meta(path: &Path) -> Option<std::fs::Metadata> {
    for ancestor in path.ancestors() {
        if let Ok(meta) = std::fs::metadata(ancestor) {
            return Some(meta);
        }
    }
    None
}

fn can_use_dir(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".hr-probe-{}", std::process::id()));
    if std::fs::File::create(&probe).is_ok() {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}

fn detect_bin_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let canonical = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        if canonical.join("hr-fsmonitor").is_file() && hook_safe(&canonical) {
            return canonical;
        }
    }
    if let Some(found) = find_on_path("hr-fsmonitor")
        && let Some(parent) = found.parent()
    {
        let canonical = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        if hook_safe(&canonical) {
            return canonical;
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let canonical = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        if hook_safe(&canonical) {
            return canonical;
        }
    }
    PathBuf::from("/usr/local/bin")
}

fn detect_git_bin() -> PathBuf {
    find_on_path("git").unwrap_or_else(|| PathBuf::from("git"))
}

fn find_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn current_owner(fallback_dir: &Path) -> (u32, u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata("/proc/self") {
            return (meta.uid(), meta.gid());
        }
        if let Ok(meta) = std::fs::metadata(fallback_dir) {
            return (meta.uid(), meta.gid());
        }
    }
    let _ = fallback_dir;
    (1000, 1000)
}

fn in_one_identity_namespace() -> bool {
    let Ok(uids) = std::fs::read_to_string("/proc/self/uid_map") else {
        return false;
    };
    let Ok(gids) = std::fs::read_to_string("/proc/self/gid_map") else {
        return false;
    };
    let is_one = |text: &str| {
        let mut lines = text.lines().filter(|line| !line.trim().is_empty());
        let Some(first) = lines.next() else { return false };
        if lines.next().is_some() {
            return false;
        }
        let mut fields = first.split_ascii_whitespace();
        let Some(inside) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
            return false;
        };
        let Some(count) = fields.nth(1).and_then(|s| s.parse::<u32>().ok()) else {
            return false;
        };
        inside == 0 && count == 1
    };
    is_one(&uids) && is_one(&gids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_repo_names_and_normalizes_refs() {
        assert_eq!(infer_repo_name("/tmp/work/my-repo"), "my-repo");
        assert_eq!(infer_repo_name("https://github.com/example/hyperrepo.git"), "hyperrepo");
        assert_eq!(infer_repo_name("git@github.com:example/cool_repo.git"), "cool_repo");
        assert_eq!(normalize_ref("main").unwrap(), "refs/heads/main");
        assert_eq!(normalize_ref("refs/heads/dev").unwrap(), "refs/heads/dev");
        assert!(normalize_ref("   ").is_err());
    }

    #[test]
    fn generates_valid_config_and_refuses_overwrite_without_force() {
        let base = std::env::temp_dir().join(format!("hr-cli-init-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("demo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = hr_worktree::git::ScriptedGit::new();
        // `resolve_repo` checks `--show-toplevel`, then `detect_head_ref` calls `symbolic-ref`.
        git.then(0, format!("{}\n", repo.display()).as_bytes(), b"");
        git.then(0, b"refs/heads/trunk\n", b"");

        let root = base.join("state");
        let run_dir = base.join("run");
        let config_file = base.join("custom.toml");

        let req = InitRequest {
            repo: Some(repo.display().to_string()),
            root: Some(root.clone()),
            run_dir: Some(run_dir.clone()),
            listen: Some("127.0.0.1:7422".into()),
            name: None,
            git_ref: None,
            rootless: true,
            force: false,
        };
        let report = run(&req, Some(&config_file), &git, &base).unwrap();
        assert_eq!(report.config, config_file);
        assert_eq!(report.repo, "demo");
        assert_eq!(report.git_ref, "refs/heads/trunk");
        assert!(report.rootless);
        assert_eq!((report.owner_uid, report.owner_gid), (0, 0));
        assert_eq!(report.server_listen, "127.0.0.1:7422");
        assert_eq!(report.server_endpoint, "http://127.0.0.1:7422");

        // Reloading through Config::load succeeds and matches.
        let loaded = Config::load(Some(&config_file), &|_| None).unwrap();
        assert_eq!(loaded.repo.name, "demo");
        assert_eq!(loaded.repo.pinned_refs, vec!["refs/heads/trunk"]);
        assert_eq!(loaded.service.watched_refs, vec!["refs/heads/trunk"]);
        assert_eq!(loaded.server.endpoint, "http://127.0.0.1:7422");

        // Second init without --force is refused.
        git.then(0, format!("{}\n", repo.display()).as_bytes(), b"");
        git.then(0, b"refs/heads/trunk\n", b"");
        let conflict = run(&req, Some(&config_file), &git, &base).unwrap_err();
        assert_eq!(conflict.kind(), ErrorKind::Refused);
        assert_eq!(conflict.code(), "cli.init.exists");

        // With --force it overwrites cleanly.
        git.then(0, format!("{}\n", repo.display()).as_bytes(), b"");
        git.then(0, b"refs/heads/trunk\n", b"");
        let forced = InitRequest { force: true, ..req };
        let report2 = run(&forced, Some(&config_file), &git, &base).unwrap();
        assert_eq!(report2.config, config_file);

        let _ = std::fs::remove_dir_all(&base);
    }
}
