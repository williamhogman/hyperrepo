//! The lint over write sites to git state (INV-GIT-OWNS-STATE,
//! R-ENG-GIT-OWNS-GIT-STATE).
//!
//! After creation only stock git changes HEAD, refs, the index or tracked
//! files of a worktree. Hyperrepo writes a gitdir, a `.git` file and a
//! first index once, before a worktree is live, and those writes have
//! two homes: `hr_worktree::gitdir` and `hr_worktree::template`. This
//! test reads the sources of every node-side crate and fails when a file
//! outside those two both names a gitdir file and calls something that
//! writes a file.
//!
//! It is a lint by text, on purpose simple: it cannot prove the
//! invariant, it makes a new write site visible in review. The oracle
//! proves the behaviour.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

/// Crates whose sources are scanned: everything that runs on a node.
const CRATES: [&str; 7] =
    ["hr-worktree", "hyperrepod", "hr-track", "hr-snapfs", "hr-fuse", "hr-cli", "hr-fsmonitor"];

/// The only files that may write gitdir files.
const ALLOWED: [&str; 2] = ["hr-worktree/src/gitdir.rs", "hr-worktree/src/template.rs"];

/// Names of files in a gitdir, as string literals or path joins.
const GITDIR_TOKENS: [&str; 6] = [
    "\"HEAD\"",
    "\"index\"",
    "\"commondir\"",
    "\"config.worktree\"",
    "\"packed-refs\"",
    "join(\"refs",
];

/// Calls that create or change a file.
const WRITE_TOKENS: [&str; 7] = [
    "fs::write(",
    "File::create(",
    "OpenOptions::new()",
    "write_atomic(",
    "fs::rename(",
    "fs::copy(",
    "fs::remove_file(",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

/// The code of a file: no comment lines, and nothing after the unit
/// tests begin.
fn code_of(text: &str) -> String {
    text.lines()
        .take_while(|line| !line.starts_with("#[cfg(test)]"))
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn gitdir_files_are_written_in_two_modules_only() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("crates directory");
    let mut offenders = Vec::new();
    let mut scanned = 0;
    for name in CRATES {
        let mut files = Vec::new();
        rust_files(&crates.join(name).join("src"), &mut files);
        assert!(!files.is_empty(), "{name} has no sources: the crate list is stale");
        for file in files {
            scanned += 1;
            let relative = file.strip_prefix(crates).unwrap().to_string_lossy().replace('\\', "/");
            let code = code_of(&std::fs::read_to_string(&file).unwrap());
            let names_gitdir = GITDIR_TOKENS.iter().any(|token| code.contains(token));
            let writes = WRITE_TOKENS.iter().any(|token| code.contains(token));
            if names_gitdir && writes && !ALLOWED.contains(&relative.as_str()) {
                offenders.push(relative);
            }
        }
    }
    assert!(scanned > 30, "only {scanned} files scanned");
    assert!(
        offenders.is_empty(),
        "these files name a gitdir file and write files; git state is written only in {ALLOWED:?}, \
         and by stock git: {offenders:?}"
    );
}

#[test]
fn the_lint_sees_a_write_site() {
    let offending =
        "fn f(gitdir: &Path) {\n    std::fs::write(gitdir.join(\"HEAD\"), b\"x\").unwrap();\n}\n";
    let code = code_of(offending);
    assert!(GITDIR_TOKENS.iter().any(|token| code.contains(token)));
    assert!(WRITE_TOKENS.iter().any(|token| code.contains(token)));
    // A comment or a test that names one is not a write site.
    let harmless =
        "// fs::write(\"HEAD\")\n#[cfg(test)]\nmod tests { fn f() { fs::write(\"HEAD\"); } }\n";
    let code = code_of(harmless);
    assert!(!WRITE_TOKENS.iter().any(|token| code.contains(token)));
}
