//! Ingest as the service shows it: the attribute check, one ingest per
//! commit, and the commit table across a restart.

use hr_common::Counter;
use hr_core::Oid;
use hr_proto::v1::IngestState;
use tonic::Code;

use crate::support::{Objects, Rig, Upstream, oid_of};

#[test]
fn a_commit_that_asks_for_another_conversion_is_refused_until_it_no_longer_does() {
    let rig = Rig::new(31, 16, 3);
    let running = rig.start(&["refs/heads/main"]);
    let up = &rig.upstream;
    assert_eq!(running.poll(), 1);
    let attributes = std::fs::read(up.dir.join(".gitattributes")).unwrap();
    assert!(
        String::from_utf8_lossy(&attributes).contains("eol=lf"),
        "the fixture has text and eol=lf rules, which convert nothing on checkout"
    );

    // A rule that no path matches refuses nothing.
    let mut with_rule = attributes.clone();
    with_rule.extend_from_slice(b"*.crlf eol=crlf\n");
    let ruled = up.commit_file(".gitattributes", &with_rule, "a line-ending rule");
    assert_eq!(running.poll(), 1);

    // A path it matches refuses the commit: stock git would write other
    // bytes than the blob's.
    let converting = up.commit_file("docs/windows.crlf", b"one\ntwo\n", "a file under the rule");
    assert_eq!(running.poll(), 0, "a refused commit is never announced");
    assert_eq!(running.server().refs().tips()["refs/heads/main"], ruled);
    let answer = running.resolve(&["refs/heads/main"], &[converting], true);
    for item in &answer.items {
        assert_eq!(item.state, IngestState::Refused as i32);
        assert_eq!(oid_of(&item.commit), converting);
        assert!(item.root_tree.is_empty(), "a refused commit has no root to mount");
        assert!(item.refusal.contains("docs/windows.crlf"), "{}", item.refusal);
        assert!(item.refusal.contains("eol=crlf"), "{}", item.refusal);
        assert!(item.refusal.starts_with("1 path(s)"), "{}", item.refusal);
    }
    let root = up.tree_of(&converting);
    let refused = running.try_trees(&root, &[], Some(&converting)).map(|_| ()).unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(refused.message().contains("eol=crlf"));

    // Its child still converts; a commit without the rule does not.
    let child = up.commit_file("docs/other.txt", b"other\n", "another file");
    assert_eq!(running.poll(), 0);
    assert_eq!(running.resolve(&[], &[child], false).items[0].state, IngestState::Refused as i32);
    let fixed = up.commit_file(".gitattributes", &attributes, "drop the rule");
    assert_eq!(running.poll(), 1);
    let mut watch = running.watch(&[], 2);
    let event = running.next_event(&mut watch);
    assert_eq!(oid_of(&event.old_commit), ruled, "the log goes from the last mountable commit");
    assert_eq!(oid_of(&event.new_commit), fixed);
    assert_eq!(oid_of(&event.root_tree), up.tree_of(&fixed));

    // Each other conversion refuses; LFS and plain text rules do not.
    let cases: [(&str, &str, &[u8], Option<&str>); 6] = [
        ("*.id ident\n", "docs/stamp.id", b"$Id$\n", Some("ident=set")),
        (
            "*.w16 working-tree-encoding=UTF-16LE\n",
            "docs/wide.w16",
            b"w\0i\0d\0e\0\n\0",
            Some("working-tree-encoding=UTF-16LE"),
        ),
        ("*.enc filter=crypt\n", "docs/secret.enc", b"secret\n", Some("filter=crypt")),
        ("*.big filter=lfs diff=lfs merge=lfs -text\n", "docs/model.big", b"not a pointer\n", None),
        ("*.note text\n*.unix text eol=lf\n", "docs/plain.note", b"plain\n", None),
        // An emptied filter names no driver: the monorepo opts paths out
        // of LFS this way.
        ("*.raw filter= diff= merge=\n", "docs/opted-out.raw", b"raw\n", None),
    ];
    for (index, (rule, path, content, refusal)) in cases.into_iter().enumerate() {
        up.git(&["checkout", "-q", "-b", &format!("case/{index}"), "main"]);
        let mut rules = attributes.clone();
        rules.extend_from_slice(rule.as_bytes());
        std::fs::write(up.dir.join(".gitattributes"), &rules).unwrap();
        up.git(&["add", ".gitattributes"]);
        let commit = up.commit_file(path, content, "a case");
        let item = running.resolve(&[], &[commit], true).items.remove(0);
        match refusal {
            Some(reason) => {
                assert_eq!(item.state, IngestState::Refused as i32, "{rule}");
                assert!(item.refusal.contains(reason), "{}", item.refusal);
                assert!(item.refusal.contains(path), "{}", item.refusal);
            }
            None => {
                assert_eq!(item.state, IngestState::Ingested as i32, "{rule}");
                assert_eq!(oid_of(&item.root_tree), up.tree_of(&commit));
            }
        }
    }
}

#[test]
fn git_is_asked_about_as_few_paths_as_the_answer_needs() {
    let rig = Rig::new(32, 20, 3);
    let running = rig.start(&["refs/heads/main"]);
    let up = &rig.upstream;
    let asked = || rig.ingests().last().unwrap().fields["attribute_paths"].as_u64().unwrap();
    let regular = |commit: &Oid| up.closure(&up.tree_of(commit)).regular as u64;

    // The first commit of a store: every regular file.
    running.poll();
    assert_eq!(asked(), regular(&up.rev("main")));

    // A changed file at a path that existed: nothing to ask, no git.
    up.commit_file("shared/clean-main.txt", b"changed\n", "change a file");
    running.poll();
    assert_eq!(asked(), 0);

    // Added paths: those, and no other.
    up.commit_file("docs/added.md", b"added\n", "add a file");
    running.poll();
    assert_eq!(asked(), 1);
    for name in ["one.txt", "two.txt", "three.txt"] {
        std::fs::create_dir_all(up.dir.join("fresh/dir")).unwrap();
        std::fs::write(up.dir.join("fresh/dir").join(name), name).unwrap();
    }
    up.git(&["add", "fresh"]);
    up.git(&["commit", "-q", "-m", "a new directory"]);
    running.poll();
    assert_eq!(asked(), 3);

    // A changed attribute file can change the answer for any path
    // below it: everything is asked again.
    let mut rules = std::fs::read(up.dir.join(".gitattributes")).unwrap();
    rules.extend_from_slice(b"*.never eol=crlf\n");
    let tip = up.commit_file(".gitattributes", &rules, "a rule");
    running.poll();
    assert_eq!(asked(), regular(&tip));
    assert_eq!(rig.ingests().len(), 5);
}

#[test]
fn a_commit_asked_for_by_many_is_ingested_once() {
    let rig = Rig::new(33, 30, 4);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let oldest = rig.upstream.first_parents("main")[0];
    let root = rig.upstream.tree_of(&oldest);
    let before = running.server().counters().get(Counter::ServerIngestCommits);
    std::thread::scope(|scope| {
        let callers: Vec<_> = (0..6)
            .map(|_| scope.spawn(|| running.resolve(&[], &[oldest], true).items.remove(0)))
            .collect();
        for caller in callers {
            let item = caller.join().unwrap();
            assert_eq!(item.state, IngestState::Ingested as i32);
            assert_eq!(oid_of(&item.root_tree), root);
        }
    });
    let counters = running.server().counters();
    assert_eq!(counters.get(Counter::ServerIngestCommits), before + 1);
    assert_eq!(
        rig.ingests().iter().filter(|event| event.commit == Some(oldest.to_string())).count(),
        1
    );
}

#[test]
fn verdicts_survive_a_restart_and_a_torn_table() {
    let rig = Rig::new(34, 16, 3);
    let up = &rig.upstream;
    let main = up.rev("main");
    let refused = {
        let running = rig.start(&["refs/heads/main"]);
        running.poll();
        up.git(&["checkout", "-q", "-b", "side"]);
        std::fs::write(up.dir.join(".gitattributes"), b"*.txt eol=crlf\n").unwrap();
        up.git(&["add", ".gitattributes"]);
        let refused = up.commit_file("side.txt", b"side\n", "a refused commit");
        up.git(&["checkout", "-q", "main"]);
        let item = running.resolve(&[], &[refused], true).items.remove(0);
        assert_eq!(item.state, IngestState::Refused as i32);
        running.stop();
        refused
    };
    // A crash while a record was appended: the tail is dropped.
    let table = rig.state_dir().join("commits");
    let mut bytes = std::fs::read(&table).unwrap();
    let whole = bytes.len();
    bytes.extend_from_slice(&[0x2a, 0, 0, 0, 1, 2, 3]);
    std::fs::write(&table, &bytes).unwrap();

    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(std::fs::metadata(&table).unwrap().len(), whole as u64);
    let answer = running.resolve(&["refs/heads/main"], &[refused], false);
    assert_eq!(answer.items[0].state, IngestState::Ingested as i32);
    assert_eq!(oid_of(&answer.items[0].root_tree), up.tree_of(&main));
    assert_eq!(answer.items[1].state, IngestState::Refused as i32);
    assert!(answer.items[1].refusal.contains("eol=crlf"));
    // Nothing was ingested or judged again, and nothing is announced
    // twice.
    assert_eq!(running.poll(), 0);
    assert_eq!(running.server().counters().get(Counter::ServerIngestCommits), 0);
}

/// A refusal names the first refused path. A path can be longer than a
/// record of the commit table holds; the reason is bounded, so that the
/// verdict is stored and answered as a refusal, also after a restart.
#[test]
fn a_refusal_that_names_a_very_long_path_is_stored_as_a_refusal() {
    let rig = Rig::new(35, 12, 2);
    let objects = Objects::new(&rig);
    let blob = objects.blob(b"one\ntwo\n");
    let name = "n".repeat(240).into_bytes();
    let mut tree = objects.tree(&[("100644", b"f.txt".to_vec(), blob)]);
    for _ in 0..300 {
        tree = objects.tree(&[("40000", name.clone(), tree)]);
    }
    let rules = objects.blob(b"f.txt eol=crlf\n");
    let root = objects
        .tree(&[("100644", b".gitattributes".to_vec(), rules), ("40000", name.clone(), tree)]);
    // 301 directories of 240 bytes, their slashes, and `f.txt`.
    let commit = objects.commit(&root, &[], "a path of 72,546 bytes");
    objects.set_ref("refs/heads/long", &commit);

    let running = rig.start(&["refs/heads/none"]);
    running.poll();
    let first = running.resolve(&[], &[commit], true);
    let item = &first.items[0];
    assert_eq!(item.state, IngestState::Refused as i32);
    assert!(item.refusal.starts_with("1 path(s)"), "{}", item.refusal);
    assert!(item.refusal.contains("eol=crlf"), "{}", item.refusal);
    assert!(item.refusal.contains("72546 bytes"), "the reason says what it cut: {}", item.refusal);
    assert!(item.refusal.len() < 4096, "a reason of {} bytes", item.refusal.len());
    // The verdict was stored: the second call judges nothing again.
    let judged = rig.ingests().len();
    let second = running.resolve(&[], &[commit], true);
    assert_eq!(second.items[0].refusal, item.refusal);
    assert_eq!(rig.ingests().len(), judged);
    running.stop();
    let running = rig.start(&["refs/heads/none"]);
    let third = running.resolve(&[], &[commit], false);
    assert_eq!(third.items[0].state, IngestState::Refused as i32);
    assert_eq!(third.items[0].refusal, item.refusal);
    assert_eq!(rig.ingests().len(), judged, "a restart keeps the verdict");
}

/// Stock git without the user's or the system's configuration.
fn stock_git(cwd: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    command
}

/// The server answers for a commit what stock git answers for it from
/// the mirror: a commit the mirror holds can be fetched by id also when
/// no ref reaches it any more, and it is ingested on request; a commit
/// the mirror lacks is unknown to both.
#[test]
fn a_commit_is_served_when_stock_git_hands_it_out_of_the_mirror() {
    let rig = Rig::new(36, 12, 2);
    let up = &rig.upstream;
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    up.git(&["checkout", "-q", "-b", "gone", "main"]);
    let gone = up.commit_file("gone.txt", b"the content of gone.txt\n", "on a branch");
    up.git(&["checkout", "-q", "main"]);
    running.poll();
    up.git(&["branch", "-D", "gone"]);
    running.poll();
    let absent = Oid::from_bytes([0x36; 20]);
    assert!(rig.mirror_git(&["for-each-ref", &format!("--contains={gone}")]).is_empty());
    assert_eq!(rig.mirror_git(&["cat-file", "-t", &gone.to_string()]), "commit");

    // The model: a node mirror fetches by id from the server's mirror.
    let node = rig.scratch().join("node.git");
    assert!(
        stock_git(rig.scratch())
            .args(["init", "-q", "--bare"])
            .arg(&node)
            .status()
            .unwrap()
            .success()
    );
    let fetched = |commit: &Oid| {
        let mirror = rig.state_dir().join("mirror.git");
        let out =
            stock_git(&node).arg("fetch").arg(mirror).arg(commit.to_string()).output().unwrap();
        out.status.success()
    };
    let answer = running.resolve(&[], &[gone, absent], true);
    for (item, commit) in answer.items.iter().zip([gone, absent]) {
        let expected = if fetched(&commit) { IngestState::Ingested } else { IngestState::Unknown };
        assert_eq!(item.state, expected as i32, "{commit}");
    }
    assert_eq!(answer.items[0].state, IngestState::Ingested as i32, "git 2.56 hands it out");
    assert_eq!(answer.items[1].state, IngestState::Unknown as i32);
    let ingest = rig.ingests().pop().unwrap();
    let steps: Vec<&str> = ingest.steps.iter().map(|step| step.name.as_str()).collect();
    assert_eq!(steps, ["ingest", "attributes"]);
}

/// The server keeps one handle on the mirror for ingest and one for
/// states, for as long as it runs. Both read what later fetches bring:
/// loose objects, a new pack, and the one pack left after an operator
/// repacked the mirror.
#[test]
fn a_handle_opened_before_a_fetch_reads_what_the_fetch_brought() {
    let rig = Rig::new(37, 12, 2);
    let up = &rig.upstream;
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    up.git(&["checkout", "-q", "-b", "side", "main"]);
    // Both handles are open after one on-demand commit.
    let opened = up.commit_file("side/first.txt", b"first\n", "first");
    let state = |commit: &Oid, ingest: bool| {
        running.server().upkeep().fetch().unwrap();
        running.resolve(&[], &[*commit], ingest).items[0].state
    };
    assert_eq!(state(&opened, false), IngestState::Pending as i32);
    assert_eq!(state(&opened, true), IngestState::Ingested as i32);
    let packs = || {
        let pack = rig.state_dir().join("mirror.git/objects/pack");
        std::fs::read_dir(pack).map_or(0, |entries| {
            entries
                .filter(|entry| {
                    entry.as_ref().unwrap().path().extension().is_some_and(|ext| ext == "pack")
                })
                .count()
        })
    };

    // A small push arrives as loose objects.
    let small = up.commit_file("side/small.txt", b"small\n", "a small push");
    assert_eq!(state(&small, false), IngestState::Pending as i32);
    assert_eq!(state(&small, true), IngestState::Ingested as i32);
    // A large push arrives as one new pack.
    for round in 0..2 {
        let before = packs();
        for file in 0..150 {
            let path = up.dir.join(format!("side/bulk{round}/f{file}.txt"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("bulk {round} {file}\n")).unwrap();
        }
        up.git(&["add", "-f", "--", "side"]);
        up.git(&["commit", "-q", "-m", "a large push"]);
        let large = up.rev("HEAD");
        assert_eq!(state(&large, false), IngestState::Pending as i32);
        assert_eq!(packs(), before + 1, "the push arrived as a pack");
        assert_eq!(state(&large, true), IngestState::Ingested as i32);
    }
    // The mirror repacked into one pack, the old packs deleted, then
    // commits made before and after it.
    let before_repack = up.commit_file("side/before.txt", b"before\n", "before the repack");
    running.server().upkeep().fetch().unwrap();
    rig.mirror_git(&["repack", "-a", "-d", "-q"]);
    assert_eq!(packs(), 1);
    let after_repack = up.commit_file("side/after.txt", b"after\n", "after the repack");
    assert_eq!(state(&before_repack, false), IngestState::Pending as i32);
    assert_eq!(state(&after_repack, false), IngestState::Pending as i32);
    assert_eq!(state(&after_repack, true), IngestState::Ingested as i32);
    assert_eq!(state(&before_repack, true), IngestState::Ingested as i32);
}

/// The commit table is appended and not synced; the ref log is synced.
/// After a power loss the ref log can name a commit whose record the
/// table lost (modelled here by cutting the table back to its header
/// while the server is down). Upkeep ingests such a commit again, in
/// the step it runs before its first fetch and in every sync, and
/// publishes nothing twice. Until then the server fails closed.
#[test]
fn a_published_commit_the_commit_table_lost_is_ingested_again_by_upkeep() {
    let rig = Rig::new(36, 12, 3);
    let up = &rig.upstream;
    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(running.poll(), 1);
    let commit = up.rev("main");
    let root = up.tree_of(&commit);
    running.stop();
    let table = rig.state_dir().join("commits");
    let lose_the_table = || {
        assert!(std::fs::metadata(&table).unwrap().len() > 32, "the table holds the commit");
        std::fs::OpenOptions::new().write(true).open(&table).unwrap().set_len(32).unwrap();
    };
    let state = |running: &crate::support::Running| {
        running.resolve(&["refs/heads/main"], &[], false).items.remove(0).state
    };

    lose_the_table();
    let running = rig.start(&["refs/heads/main"]);
    // Before upkeep ran the log names a commit the server calls
    // pending: it answers so, and refuses a call that names the commit.
    assert_eq!(running.server().refs().tips()["refs/heads/main"], commit);
    assert_eq!(state(&running), IngestState::Pending as i32);
    let named = running.try_trees(&root, &[], Some(&commit)).map(|_| ()).unwrap_err();
    assert_eq!(named.code(), Code::NotFound);
    // What the loop does before its first fetch.
    let ingests = rig.ingests().len();
    assert_eq!(running.server().upkeep().sync().unwrap(), 0);
    assert_eq!(rig.ingests().len(), ingests + 1, "the commit is ingested again");
    assert_eq!(state(&running), IngestState::Ingested as i32);
    let records = running.trees(&root, &[], Some(&commit)).records.len();
    assert_eq!(records, up.closure(&root).trees.len());
    // Nothing is published twice, and with nothing lost a pass ingests
    // nothing.
    assert_eq!(running.poll(), 0);
    assert_eq!(running.server().refs().head(), 1);
    assert_eq!(rig.ingests().len(), ingests + 1);
    running.stop();

    // The same loss again: a whole pass makes it good as well.
    lose_the_table();
    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(state(&running), IngestState::Pending as i32);
    assert_eq!(running.poll(), 0);
    assert_eq!(state(&running), IngestState::Ingested as i32);
    assert_eq!(rig.ingests().len(), ingests + 2);
    assert_eq!(running.server().refs().head(), 1);
}

/// An attribute file below the root is judged like the one at the root:
/// added beside a file it names, changed in place, moved one directory
/// up with a pattern that has a path in it, and removed. In none of
/// these commits is the converting file itself added.
#[test]
fn an_attribute_file_below_the_root_is_judged_at_every_change() {
    let rig = Rig::new(37, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    let up = &rig.upstream;
    running.poll();
    let judge = |commit: &Oid| running.resolve(&[], &[*commit], true).items.remove(0);
    let asked = || rig.ingests().last().unwrap().fields["attribute_paths"].as_u64().unwrap();
    let regular = |commit: &Oid| up.closure(&up.tree_of(commit)).regular as u64;

    let plain = up.commit_file("deep/er/notes.win", b"one\ntwo\n", "a file two directories down");
    assert_eq!(judge(&plain).state, IngestState::Ingested as i32);
    assert_eq!(asked(), 1);

    // A rule appears beside the file.
    let ruled = up.commit_file("deep/er/.gitattributes", b"*.win eol=crlf\n", "a rule beside it");
    let item = judge(&ruled);
    assert_eq!(item.state, IngestState::Refused as i32);
    assert!(item.refusal.contains("deep/er/notes.win has eol=crlf"), "{}", item.refusal);

    // The rule changes in place to one that converts nothing, and back.
    let relaxed = up.commit_file("deep/er/.gitattributes", b"*.win eol=lf\n", "a harmless rule");
    assert_eq!(judge(&relaxed).state, IngestState::Ingested as i32);
    let again = up.commit_file("deep/er/.gitattributes", b"*.win eol=crlf\n", "the rule again");
    let item = judge(&again);
    assert_eq!(item.state, IngestState::Refused as i32, "a rule changed below the root");
    assert!(item.refusal.starts_with("1 path(s)"), "{}", item.refusal);
    assert_eq!(asked(), regular(&again), "every path is asked about again");

    // The rule moves one directory up, with a path in its pattern.
    up.git(&["rm", "-q", "deep/er/.gitattributes"]);
    let above = up.commit_file("deep/.gitattributes", b"er/*.win ident\n", "a rule above");
    let item = judge(&above);
    assert_eq!(item.state, IngestState::Refused as i32);
    assert!(item.refusal.contains("deep/er/notes.win has ident=set"), "{}", item.refusal);

    // The rule is removed: nothing converts, and git was asked again.
    up.git(&["rm", "-q", "deep/.gitattributes"]);
    up.git(&["commit", "-q", "-m", "no rule"]);
    let bare = up.rev("HEAD");
    assert_eq!(judge(&bare).state, IngestState::Ingested as i32);
    assert_eq!(asked(), regular(&bare));
    // And from here a commit that adds no path asks nothing.
    let quiet = up.commit_file("deep/er/notes.win", b"three\n", "a change in place");
    assert_eq!(judge(&quiet).state, IngestState::Ingested as i32);
    assert_eq!(asked(), 0);
}

/// Numbers for a test's choices, the same on every run.
struct Choices(u64);

impl Choices {
    fn below(&mut self, limit: usize) -> usize {
        self.0 =
            self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % limit
    }
}

/// Whether a stock checkout of `commit` converts any file, by asking
/// stock git about every regular file of the commit in the server's
/// mirror: the model of a check that takes no shortcut.
fn converts_anywhere(rig: &Rig, up: &Upstream, commit: &Oid) -> bool {
    use std::io::Write;
    use std::process::Stdio;
    let mut paths = Vec::new();
    let listing = up.git_bytes(&["ls-tree", "-r", "-z", &commit.to_string()]);
    for line in listing.split(|byte| *byte == 0).filter(|line| line.starts_with(b"100")) {
        let tab = line.iter().position(|byte| *byte == b'\t').unwrap();
        paths.extend_from_slice(&line[tab + 1..]);
        paths.push(0);
    }
    if paths.is_empty() {
        return false;
    }
    let mut git = stock_git(&rig.state_dir().join("mirror.git"));
    git.env("XDG_CONFIG_HOME", "/nonexistent").env("GIT_ATTR_NOSYSTEM", "1");
    git.args(["--git-dir", ".", "check-attr", "--source", &commit.to_string(), "-z", "--stdin"]);
    git.args(["eol", "ident", "working-tree-encoding", "filter"]);
    let mut child = git.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let feeder = std::thread::spawn(move || stdin.write_all(&paths).unwrap());
    let output = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    assert!(output.status.success());
    let fields: Vec<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
    fields.as_chunks::<3>().0.iter().any(|answer| match (answer[1], answer[2]) {
        (b"eol", value) => value == b"crlf",
        (b"ident", value) => value == b"set",
        (b"working-tree-encoding", value) => {
            !matches!(value, b"unspecified" | b"" | b"utf-8" | b"UTF-8")
        }
        (b"filter", value) => !matches!(value, b"unspecified" | b"" | b"set" | b"unset" | b"lfs"),
        _ => false,
    })
}

/// The incremental attribute check against a model that asks stock git
/// about every path of every commit: ninety commits that add, change
/// and remove files and attribute files in nested directories and move
/// a directory. The verdict of each commit, judged against its first
/// parent or the last accepted commit and asking as few paths as the
/// check thinks it needs, is the verdict of the model.
#[test]
fn the_incremental_check_gives_the_verdict_of_asking_about_every_path() {
    const DIRS: [&str; 6] = ["", "a/", "a/b/", "a/b/c/", "x/", "x/y/"];
    const KINDS: [&str; 4] = ["txt", "win", "id", "bin"];
    const RULES: [&str; 10] = [
        "*.win eol=crlf",
        "*.txt eol=crlf",
        "*.id ident",
        "*.win eol=lf",
        "*.txt -text",
        "b/*.txt eol=crlf",
        "c/** ident",
        "*.bin filter=other",
        "*.win !eol",
        "* text=auto",
    ];
    let rig = Rig::new(38, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    let up = &rig.upstream;
    running.poll();
    up.git(&["checkout", "-q", "-b", "churn", "main"]);
    let mut choices = Choices(0x38);
    let mut commits = Vec::new();
    for step in 0..90usize {
        let dir = DIRS[choices.below(DIRS.len())];
        let exists = |path: &str| up.dir.join(path).exists();
        let write = |path: String, content: String| {
            let file = up.dir.join(&path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        };
        match choices.below(10) {
            // An attribute file with up to two rules, new or changed.
            0..=2 => {
                let rules: Vec<&str> =
                    (0..choices.below(3)).map(|_| RULES[choices.below(RULES.len())]).collect();
                write(format!("{dir}.gitattributes"), format!("# {step}\n{}\n", rules.join("\n")));
            }
            // A file or an attribute file goes.
            3 => {
                let name = match choices.below(3) {
                    0 => ".gitattributes".to_owned(),
                    _ => format!("f{}.{}", choices.below(3), KINDS[choices.below(KINDS.len())]),
                };
                if exists(&format!("{dir}{name}")) {
                    std::fs::remove_file(up.dir.join(format!("{dir}{name}"))).unwrap();
                }
            }
            // A directory moves, and back.
            4 => {
                let (from, to) = if exists("a/b") { ("a/b", "x/b") } else { ("x/b", "a/b") };
                if exists(from) && !exists(to) {
                    std::fs::create_dir_all(up.dir.join(to).parent().unwrap()).unwrap();
                    std::fs::rename(up.dir.join(from), up.dir.join(to)).unwrap();
                }
            }
            // A file, new or changed.
            _ => {
                let name = format!("f{}.{}", choices.below(3), KINDS[choices.below(KINDS.len())]);
                write(format!("{dir}{name}"), format!("step {step}\n"));
            }
        }
        // Every commit differs from its parent.
        write("step.txt".to_owned(), format!("{step}\n"));
        up.git(&["add", "-A", "-f", "."]);
        up.git(&["commit", "-q", "-m", &format!("step {step}")]);
        commits.push(up.rev("HEAD"));
    }
    up.git(&["checkout", "-q", "main"]);
    running.server().upkeep().fetch().unwrap();

    let (mut refused, mut accepted, mut partly) = (0usize, 0usize, 0usize);
    for (step, commit) in commits.iter().enumerate() {
        let item = running.resolve(&[], &[*commit], true).items.remove(0);
        let converts = converts_anywhere(&rig, up, commit);
        let expected = if converts { IngestState::Refused } else { IngestState::Ingested };
        assert_eq!(
            item.state, expected as i32,
            "step {step}, commit {commit}: stock git converts a file: {converts}; the server \
             says: {:?}",
            item.refusal
        );
        let event = rig.ingests().pop().unwrap();
        let asked = event.fields["attribute_paths"].as_u64().unwrap();
        partly += usize::from(asked < up.closure(&up.tree_of(commit)).regular as u64);
        if converts {
            refused += 1;
        } else {
            accepted += 1;
        }
    }
    println!("{refused} refused, {accepted} accepted, {partly} judged by asking about a part");
    // The run saw every case often enough to mean something.
    assert!(refused >= 10 && accepted >= 10 && partly >= 10, "{refused} {accepted} {partly}");
}
