//! Replay files: a recorded run, enough to apply the same operations to
//! fresh twins.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, IoContext, Result};
use crate::ops::Op;
use crate::provider::SubjectSpec;
use crate::runner::{ContentPolicy, Divergence, IndexStat, RunConfig};

fn enabled() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayFile {
    /// Format version of this file.
    pub format: u32,
    pub source: PathBuf,
    pub commit: String,
    pub subject: SubjectSpec,
    /// Seed and profile the operations were generated from, for the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub observe_every: u64,
    #[serde(default)]
    pub excluded_roots: Vec<String>,
    #[serde(default)]
    pub ignored_ref_prefixes: Vec<String>,
    /// Which files observations read in full.
    #[serde(default)]
    pub content: ContentPolicy,
    /// When the unrefreshed stat state of the index was compared.
    #[serde(default)]
    pub index_stat: IndexStat,
    /// Whether the provider's settle hook ran before observations.
    #[serde(default = "enabled")]
    pub settle: bool,
    /// Length of the sequence this one was shrunk from, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrunk_from: Option<usize>,
    /// The divergence seen when the file was written.
    #[serde(default)]
    pub divergence: Option<Divergence>,
    pub ops: Vec<Op>,
}

/// The format this version writes. Format 1 files, written before the
/// vocabulary and the run options grew, still load: everything they lack
/// has a default.
pub const REPLAY_FORMAT: u32 = 2;
const OLDEST_READABLE_FORMAT: u32 = 1;

impl ReplayFile {
    #[must_use]
    pub fn new(cfg: &RunConfig, ops: Vec<Op>, divergence: Option<Divergence>) -> Self {
        Self {
            format: REPLAY_FORMAT,
            source: cfg.source.clone(),
            commit: cfg.commit.clone(),
            subject: cfg.subject.clone(),
            seed: None,
            profile: None,
            observe_every: cfg.observe_every,
            excluded_roots: cfg.excluded_roots.clone(),
            ignored_ref_prefixes: cfg.ignored_ref_prefixes.clone(),
            content: cfg.content,
            index_stat: cfg.index_stat,
            settle: cfg.settle,
            shrunk_from: None,
            divergence,
            ops,
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).ctx(|| format!("read {}", path.display()))?;
        let file: Self = serde_json::from_str(&text)
            .map_err(|e| Error::Replay { path: path.to_path_buf(), message: e.to_string() })?;
        if !(OLDEST_READABLE_FORMAT..=REPLAY_FORMAT).contains(&file.format) {
            return Err(Error::Replay {
                path: path.to_path_buf(),
                message: format!(
                    "format {} is not supported (expected {OLDEST_READABLE_FORMAT} to {REPLAY_FORMAT})",
                    file.format
                ),
            });
        }
        Ok(file)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut text = serde_json::to_string_pretty(self)
            .map_err(|e| Error::Replay { path: path.to_path_buf(), message: e.to_string() })?;
        text.push('\n');
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ctx(|| format!("create {}", dir.display()))?;
        }
        std::fs::write(path, text).ctx(|| format!("write {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmp::TempDir;

    #[test]
    fn files_round_trip_and_old_ones_load() {
        let tmp = TempDir::new("hr-oracle-replay").unwrap();
        let mut cfg =
            RunConfig::new("/src".into(), "main".into(), SubjectSpec::Plain, "/work".into());
        cfg.content = ContentPolicy::Cold;
        cfg.index_stat = IndexStat::Initial;
        cfg.settle = false;
        cfg.ignored_ref_prefixes = vec!["refs/hr/".into()];
        let file = ReplayFile::new(&cfg, vec![Op::Delete { path: "a".into() }], None);
        let path = tmp.path().join("deep/dir/x.replay.json");
        file.save(&path).unwrap();
        assert_eq!(ReplayFile::load(&path).unwrap(), file);

        // What format 1 looked like.
        let old = r#"{"format":1,"source":"/s","commit":"main","subject":{"kind":"plain"},
            "observe_every":3,"divergence":{"step":1,"op":null,"record":"status","detail":"x"},
            "ops":[{"op":"touch","path":"a"}]}"#;
        std::fs::write(&path, old).unwrap();
        let loaded = ReplayFile::load(&path).unwrap();
        assert_eq!(loaded.content, ContentPolicy::Full);
        assert_eq!(loaded.index_stat, IndexStat::Every);
        assert!(loaded.settle);
        assert_eq!(loaded.observe_every, 3);
        assert_eq!(loaded.divergence.unwrap().also, Vec::<String>::new());

        std::fs::write(&path, old.replace("\"format\":1", "\"format\":99")).unwrap();
        let err = ReplayFile::load(&path).unwrap_err().to_string();
        assert!(err.contains("format 99"), "{err}");
    }
}
