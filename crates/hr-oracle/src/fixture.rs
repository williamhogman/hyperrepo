//! A deterministic synthetic repository to run the oracle against.
//!
//! The fixture has the shapes that matter for working-tree equivalence:
//! nested directories, symlinks to files and directories, executables,
//! nested `.gitignore` files, a `.gitattributes`, binary and larger files,
//! and branches that fast-forward, merge cleanly, or conflict with `main`.
//! The same seed always yields the same commit ids.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde::Serialize;

use crate::error::{Error, IoContext, Result};
use crate::gitenv::GitEnv;
use crate::ops::Content;
use crate::rng::Rng;
use crate::tmp::TempDir;

#[derive(Debug, Clone, Copy)]
pub struct FixtureConfig {
    pub seed: u64,
    /// Ordinary files in the first commit. The fixture adds a fixed set of
    /// special files on top (ignore and attribute files, symlinks, the files
    /// the branches are built around).
    pub files: usize,
    /// Commits on `main`. At least 2, so that `main` can move past the point
    /// where the feature branches fork.
    pub commits: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FixtureInfo {
    /// Tip of `main`, which is checked out.
    pub head: String,
    pub branches: Vec<String>,
    pub tags: Vec<String>,
    /// Paths in the index at `main`.
    pub tracked_paths: usize,
}

const TOP_DIRS: &[&str] = &["apps", "packages", "docs", "scripts", "assets", "tools"];
const SUB_DIRS: &[&str] = &[
    "src",
    "lib",
    "components",
    "utils",
    "tests",
    "api",
    "core",
    "ui",
    "web",
    "server",
    "hooks",
    "models",
    "config",
    "internal",
    "common",
];
const STEMS: &[&str] = &[
    "index", "main", "util", "types", "client", "server", "config", "readme", "handler", "model",
    "view", "state", "route", "schema", "helper",
];
/// Extension and relative frequency.
const EXTENSIONS: &[(&str, u32)] = &[
    ("ts", 30),
    ("rs", 15),
    ("md", 12),
    ("json", 10),
    ("txt", 10),
    ("sh", 6),
    ("bin", 6),
    ("png", 4),
    ("lock", 2),
];
const MAX_DEPTH: usize = 6;

const ROOT_GITIGNORE: &str = "*.log\nbuild/\nnode_modules/\n.cache/\n*.tmp\n";
const NESTED_GITIGNORE: &str = "!keep.log\nlocal-*\nout/\n";
const GITATTRIBUTES: &str =
    "*.bin binary\n*.png binary\n*.lock -diff\n*.md text\n*.sh text eol=lf\n";

struct Builder<'a> {
    dir: &'a Path,
    env: &'a GitEnv,
    rng: Rng,
    /// Commits made so far; also the clock: commit N is dated N minutes
    /// after the base date.
    commits: u64,
    /// Text files on `main` that later commits may edit, by path.
    editable: BTreeMap<String, Vec<String>>,
    serial: u64,
}

fn text_lines(rng: &mut Rng, count: u64) -> Vec<String> {
    (0..count)
        .map(|_| {
            let len = u32::try_from(rng.between(8, 60)).unwrap_or(8);
            let line = Content::text(rng.next_u64(), len).bytes();
            String::from_utf8_lossy(&line).replace('\n', " ").trim_end().to_owned()
        })
        .collect()
}

fn join_lines(lines: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for line in lines {
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    out
}

impl Builder<'_> {
    fn write(&self, rel: &str, bytes: &[u8], exec: bool) -> Result<()> {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ctx(|| format!("create {}", parent.display()))?;
        }
        std::fs::write(&path, bytes).ctx(|| format!("write {}", path.display()))?;
        let mode = if exec { 0o755 } else { 0o644 };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .ctx(|| format!("chmod {}", path.display()))
    }

    fn symlink(&self, rel: &str, target: &str) -> Result<()> {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ctx(|| format!("create {}", parent.display()))?;
        }
        std::os::unix::fs::symlink(target, &path).ctx(|| format!("symlink {}", path.display()))
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        Ok(self.env.git_ok(self.dir, self.commits * 60, args)?.stdout_text())
    }

    fn commit(&mut self, message: &str) -> Result<String> {
        self.commits += 1;
        self.git(&["add", "-A"])?;
        self.git(&["commit", "-q", "-m", message])?;
        self.git(&["rev-parse", "HEAD"])
    }

    fn directories(&mut self, files: usize) -> Vec<String> {
        let top = (files / 8).clamp(2, TOP_DIRS.len());
        let mut dirs: Vec<String> = TOP_DIRS[..top].iter().map(|d| (*d).to_owned()).collect();
        let target = (files / 5).clamp(top, 400);
        let mut attempts = 0;
        while dirs.len() < target && attempts < target * 20 {
            attempts += 1;
            let parent = dirs[self.rng.index(dirs.len())].clone();
            if parent.split('/').count() >= MAX_DEPTH {
                continue;
            }
            let child = format!("{parent}/{}", SUB_DIRS[self.rng.index(SUB_DIRS.len())]);
            if !dirs.contains(&child) {
                dirs.push(child);
            }
        }
        dirs
    }

    fn ordinary_file(&mut self, dirs: &[String]) -> Result<String> {
        let weights: Vec<u32> = EXTENSIONS.iter().map(|(_, w)| *w).collect();
        let ext = EXTENSIONS[self.rng.weighted(&weights).unwrap_or(0)].0;
        let dir = &dirs[self.rng.index(dirs.len())];
        self.serial += 1;
        let stem = STEMS[self.rng.index(STEMS.len())];
        let rel = format!("{dir}/{stem}{}.{ext}", self.serial);
        match ext {
            "bin" | "png" => {
                let len = u32::try_from(self.rng.between(100, 4000)).unwrap_or(100);
                let bytes = Content::binary(self.rng.next_u64(), len).bytes();
                self.write(&rel, &bytes, false)?;
            }
            "sh" => {
                let mut lines = vec!["#!/bin/sh".to_owned()];
                let count = self.rng.between(2, 12);
                lines.extend(text_lines(&mut self.rng, count));
                self.write(&rel, &join_lines(&lines), true)?;
                self.editable.insert(rel.clone(), lines);
            }
            _ => {
                let count = self.rng.between(3, 60);
                let lines = text_lines(&mut self.rng, count);
                self.write(&rel, &join_lines(&lines), false)?;
                self.editable.insert(rel.clone(), lines);
            }
        }
        Ok(rel)
    }

    fn special_files(&mut self, dirs: &[String], ordinary: &[String]) -> Result<()> {
        self.write(".gitignore", ROOT_GITIGNORE.as_bytes(), false)?;
        self.write(".gitattributes", GITATTRIBUTES.as_bytes(), false)?;
        // A nested ignore file that re-includes one name, with that file
        // tracked next to it.
        let nested = dirs[dirs.len() / 2].clone();
        self.write(&format!("{nested}/.gitignore"), NESTED_GITIGNORE.as_bytes(), false)?;
        self.write(&format!("{nested}/keep.log"), b"kept on purpose\n", false)?;
        let last = dirs[dirs.len() - 1].clone();
        self.write(&format!("{last}/.gitignore"), b"*.generated\n", false)?;
        // Tracked although ignored: added with force in the first commit.
        self.write("docs/forced.log", b"tracked despite *.log\n", false)?;

        // Symlinks: to a file in the same directory, to directories, and one
        // that points nowhere.
        for target in ordinary.iter().take(3) {
            let (dir, name) = target.rsplit_once('/').unwrap_or(("", target));
            self.serial += 1;
            self.symlink(&format!("{dir}/link{}", self.serial), name)?;
        }
        self.symlink("apps-link", TOP_DIRS[0])?;
        self.symlink(&format!("{nested}/up"), "..")?;
        self.symlink("docs/dangling", "missing-target")?;

        // Larger files, so that content comparison is not only about tiny
        // blobs.
        let large_text = Content::text(self.rng.next_u64(), 150_000).bytes();
        self.write("assets/large-text.txt", &large_text, false)?;
        let large_blob = Content::binary(self.rng.next_u64(), 300_000).bytes();
        self.write("assets/large-blob.bin", &large_blob, false)?;

        // The files the feature branches are built around. Random edits on
        // main never touch `shared/`.
        for name in ["conflict.txt", "clean-main.txt", "clean-branch.txt"] {
            let lines = text_lines(&mut self.rng, 20);
            self.write(&format!("shared/{name}"), &join_lines(&lines), false)?;
        }
        Ok(())
    }

    /// A new text file of `count` random lines.
    fn write_lines(&mut self, rel: &str, count: u64) -> Result<()> {
        let bytes = join_lines(&text_lines(&mut self.rng, count));
        self.write(rel, &bytes, false)
    }

    /// Change one line of a file on disk. The line number picks which.
    fn edit_line(&mut self, rel: &str, line: usize, tag: &str) -> Result<()> {
        let path = self.dir.join(rel);
        let text = std::fs::read_to_string(&path).ctx(|| format!("read {}", path.display()))?;
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let fresh = format!("{tag} {}", text_lines(&mut self.rng, 1).join(" "));
        match lines.get_mut(line) {
            Some(slot) => *slot = fresh,
            None => lines.push(fresh),
        }
        std::fs::write(&path, join_lines(&lines)).ctx(|| format!("write {}", path.display()))
    }

    /// One commit's worth of ordinary work on `main`.
    fn random_changes(&mut self, dirs: &[String]) -> Result<()> {
        let edits = self.rng.between(1, 4);
        for _ in 0..edits {
            let paths: Vec<String> = self.editable.keys().cloned().collect();
            let Some(rel) = self.rng.pick(&paths).cloned() else {
                break;
            };
            let fresh = text_lines(&mut self.rng, 1).remove(0);
            let Some(lines) = self.editable.get_mut(&rel) else {
                continue;
            };
            if lines.len() > 1 && self.rng.chance(2, 3) {
                // Keep line 0: a script's interpreter line stays in place.
                let at = 1 + self.rng.index(lines.len() - 1);
                lines[at] = fresh;
            } else {
                lines.push(fresh);
            }
            let bytes = join_lines(lines);
            let exec = rel.ends_with(".sh");
            self.write(&rel, &bytes, exec)?;
        }
        if self.rng.chance(3, 10) {
            self.ordinary_file(dirs)?;
        }
        if self.editable.len() > 4 && self.rng.chance(1, 10) {
            let paths: Vec<String> = self.editable.keys().cloned().collect();
            if let Some(rel) = self.rng.pick(&paths).cloned() {
                self.editable.remove(&rel);
                let path = self.dir.join(&rel);
                std::fs::remove_file(&path).ctx(|| format!("remove {}", path.display()))?;
            }
        }
        if self.editable.len() > 4 && self.rng.chance(1, 12) {
            let paths: Vec<String> = self.editable.keys().cloned().collect();
            if let Some(rel) = self.rng.pick(&paths).cloned() {
                self.serial += 1;
                let (dir, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
                let renamed = format!("{dir}/moved{}-{name}", self.serial);
                std::fs::rename(self.dir.join(&rel), self.dir.join(&renamed))
                    .ctx(|| format!("rename {rel}"))?;
                if let Some(lines) = self.editable.remove(&rel) {
                    self.editable.insert(renamed, lines);
                }
            }
        }
        Ok(())
    }
}

/// Generate the fixture repository in `dir`, which must be empty or absent.
pub fn generate(dir: &Path, cfg: &FixtureConfig) -> Result<FixtureInfo> {
    if cfg.commits < 2 {
        return Err(Error::Usage("a fixture needs at least 2 commits".into()));
    }
    if cfg.files < 4 {
        return Err(Error::Usage("a fixture needs at least 4 files".into()));
    }
    if dir.exists() && dir.read_dir().ctx(|| format!("read {}", dir.display()))?.next().is_some() {
        return Err(Error::Usage(format!("{} exists and is not empty", dir.display())));
    }
    std::fs::create_dir_all(dir).ctx(|| format!("create {}", dir.display()))?;
    // The pinned git config lives outside the fixture and is gone afterwards:
    // nothing in the repository refers to it.
    let scratch = TempDir::new("hr-oracle-fixture-env")?;
    let dir = &std::fs::canonicalize(dir).ctx(|| format!("canonicalize {}", dir.display()))?;
    let ceiling = dir.parent().unwrap_or(dir);
    let env = GitEnv::prepare(scratch.path(), ceiling)?;
    let mut b = Builder {
        dir,
        env: &env,
        rng: Rng::new(cfg.seed),
        commits: 0,
        editable: BTreeMap::new(),
        serial: 0,
    };

    b.git(&["init", "-q"])?;
    let dirs = b.directories(cfg.files);
    let mut ordinary = Vec::with_capacity(cfg.files);
    for _ in 0..cfg.files {
        ordinary.push(b.ordinary_file(&dirs)?);
    }
    b.special_files(&dirs, &ordinary)?;
    b.git(&["add", "-A"])?;
    b.git(&["add", "-f", "docs/forced.log"])?;
    let first = b.commit("initial")?;

    // main, with the fork point in the middle. The commit right after the
    // fork edits the shared files, so that main and the branches have both
    // moved since they parted.
    let fork_at = (cfg.commits / 2).max(1);
    let mut fork = first.clone();
    for n in 2..=cfg.commits {
        if n == fork_at + 1 {
            b.edit_line("shared/conflict.txt", 0, "main")?;
            b.edit_line("shared/clean-main.txt", 3, "main")?;
        }
        b.random_changes(&dirs)?;
        let id = b.commit(&format!("main commit {n}"))?;
        if n == fork_at {
            fork = id;
        }
    }

    // Merges and rebases cleanly: touches only what main left alone.
    b.git(&["checkout", "-q", "-b", "feature/clean", &fork])?;
    b.edit_line("shared/clean-branch.txt", 5, "clean")?;
    b.write_lines("feature-clean/added.txt", 8)?;
    b.commit("clean: first")?;
    b.edit_line("shared/clean-branch.txt", 12, "clean")?;
    b.write_lines("feature-clean/more.md", 5)?;
    b.commit("clean: second")?;

    // Conflicts: rewrites the line main rewrote after the fork.
    b.git(&["checkout", "-q", "-b", "feature/conflict", &fork])?;
    b.edit_line("shared/conflict.txt", 0, "branch")?;
    b.commit("conflict: first")?;
    b.edit_line("shared/conflict.txt", 10, "branch")?;
    b.commit("conflict: second")?;

    // Fast-forwards: starts at the tip of main.
    b.git(&["checkout", "-q", "-b", "feature/ff", "main"])?;
    b.write_lines("feature-ff/ahead.txt", 6)?;
    b.commit("ff: first")?;
    b.edit_line("shared/clean-main.txt", 8, "ff")?;
    b.commit("ff: second")?;

    // Behind main, and tags of both kinds.
    b.git(&["branch", "release/old", &first])?;
    b.git(&["tag", "v0.1", &first])?;
    b.git(&["tag", "-a", "-m", "fork point", "v0.2", &fork])?;
    b.git(&["checkout", "-q", "main"])?;

    let list = |args: &[&str]| -> Result<Vec<String>> {
        Ok(b.git(args)?.lines().map(str::to_owned).collect())
    };
    Ok(FixtureInfo {
        head: b.git(&["rev-parse", "HEAD"])?,
        branches: list(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])?,
        tags: list(&["for-each-ref", "--format=%(refname:short)", "refs/tags"])?,
        tracked_paths: list(&["ls-files"])?.len(),
    })
}
