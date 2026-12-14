//! The dependency walls gate (R-ENG-DEPENDENCY-WALLS).
//!
//! `walls.toml` is the table; this test compares it with what
//! `cargo metadata` resolves, for Linux on arm64 and x86_64 and for the
//! host. It fails on:
//!
//! - a workspace crate without a row, or a row without a crate;
//! - a normal or build dependency on a workspace crate that the row's
//!   `may` does not list;
//! - a crate of the row's `never` anywhere in what the crate links: the
//!   closure over normal dependencies. A build dependency of a
//!   dependency runs on the build host and is not linked, so it does not
//!   count (blake3's build script uses `cc`, which may use libc);
//! - a dev-dependency on a workspace crate that neither `may` nor `dev`
//!   lists;
//! - a normal or build dependency on `hr-testkit`.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    may: Vec<String>,
    #[serde(default)]
    never: Vec<String>,
    #[serde(default)]
    dev: Vec<String>,
}

/// The platforms the product runs on. The host is added at run time.
const PLATFORMS: [&str; 2] = ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"];

/// The host's target triple, from `rustc -vV`.
fn host() -> String {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let output = Command::new(rustc).arg("-vV").output().expect("run rustc -vV");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .expect("rustc -vV names the host")
        .to_owned()
}

fn metadata(workspace: &Path, platform: &str) -> Value {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut command = Command::new(cargo);
    command
        .args(["metadata", "--format-version", "1", "--locked", "--filter-platform", platform])
        .current_dir(workspace);
    let output = command.output().expect("run cargo metadata");
    // `cargo metadata` reads the manifest of every crate in Cargo.lock,
    // also of those no build on this machine needed: `cargo fetch` puts
    // them in the local registry once.
    assert!(
        output.status.success(),
        "cargo metadata failed (run `cargo fetch` once if crates are missing): {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("cargo metadata prints JSON")
}

/// One resolved package: its name and its dependencies.
struct Node {
    name: String,
    deps: Vec<Dep>,
}

struct Dep {
    id: String,
    /// A normal dependency: linked into the crate.
    linked: bool,
    /// A dev-dependency and nothing else.
    dev_only: bool,
}

fn nodes(metadata: &Value) -> BTreeMap<String, Node> {
    let names: BTreeMap<&str, &str> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|package| (package["id"].as_str().unwrap(), package["name"].as_str().unwrap()))
        .collect();
    metadata["resolve"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| {
            let id = node["id"].as_str().unwrap();
            let deps = node["deps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|dep| {
                    let kinds = dep["dep_kinds"].as_array().unwrap();
                    Dep {
                        id: dep["pkg"].as_str().unwrap().to_owned(),
                        linked: kinds.iter().any(|kind| kind["kind"].is_null()),
                        dev_only: kinds.iter().all(|kind| kind["kind"].as_str() == Some("dev")),
                    }
                })
                .collect();
            (id.to_owned(), Node { name: names[id].to_owned(), deps })
        })
        .collect()
}

/// The names of everything a package links: the closure over normal
/// dependencies, itself excluded.
fn closure(nodes: &BTreeMap<String, Node>, root: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut pending = vec![root.to_owned()];
    let mut names = BTreeSet::new();
    while let Some(id) = pending.pop() {
        for dep in &nodes[&id].deps {
            if dep.linked && seen.insert(dep.id.clone()) {
                names.insert(nodes[&dep.id].name.clone());
                pending.push(dep.id.clone());
            }
        }
    }
    names
}

#[test]
fn every_crate_stays_inside_its_walls() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest_dir.parent().and_then(Path::parent).expect("workspace root");
    let table: BTreeMap<String, Row> =
        toml::from_str(&std::fs::read_to_string(manifest_dir.join("walls.toml")).unwrap())
            .expect("walls.toml parses");

    let mut failures = Vec::new();
    let host = host();
    let mut platforms: Vec<&str> = PLATFORMS.to_vec();
    if !platforms.contains(&host.as_str()) {
        platforms.push(&host);
    }
    for on in platforms {
        let metadata = metadata(workspace, on);
        let nodes = nodes(&metadata);
        let members: BTreeMap<String, String> = metadata["workspace_members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| {
                let id = id.as_str().unwrap();
                (nodes[id].name.clone(), id.to_owned())
            })
            .collect();

        for name in members.keys().filter(|name| !table.contains_key(*name)) {
            failures.push(format!("{name} has no row in walls.toml"));
        }
        for (name, row) in &table {
            let Some(id) = members.get(name) else {
                failures.push(format!("walls.toml has a row for {name}, which is not a crate"));
                continue;
            };
            for dep in &nodes[id].deps {
                let dep_name = &nodes[&dep.id].name;
                if !members.contains_key(dep_name) {
                    continue;
                }
                let allowed =
                    row.may.contains(dep_name) || (dep.dev_only && row.dev.contains(dep_name));
                if !allowed {
                    let kind = if dep.dev_only { "dev-depends" } else { "depends" };
                    failures.push(format!("{name} {kind} on {dep_name} ({on})"));
                }
            }
            let linked = closure(&nodes, id);
            for forbidden in row.never.iter().filter(|forbidden| linked.contains(*forbidden)) {
                failures.push(format!("{name} links {forbidden} ({on})"));
            }
            if linked.contains("hr-testkit") {
                failures.push(format!("{name} links hr-testkit outside its tests ({on})"));
            }
        }
    }
    failures.sort();
    failures.dedup();
    assert!(failures.is_empty(), "dependency walls are broken:\n{}", failures.join("\n"));
}
