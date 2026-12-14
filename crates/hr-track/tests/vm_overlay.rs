//! The upper reader on real overlays (R-TEST-ON-THE-REAL-PLATFORM).
//!
//! Linux with root, on the VM: `DirUpper` with `trusted.overlay.*` and
//! `user.overlay.*` over overlays the kernel wrote; the model's rules
//! for the upper (`tests/model/world.rs`) against the kernel, operation
//! by operation; the order of change times and cookie stamps on the
//! upper's file system; walk times. Elsewhere every test prints
//! `SKIPPED`.
//!
//! Data lives under `/var/lib/hyperrepo/p5-track/`, mount points under
//! `/tmp/hr-p5-track-*`; both are removed when a test ends.
//!
//! As root of a user namespace of one identity (an unprivileged user namespace) the kernel
//! mounts an overlay only with the rootless options, so the tests of
//! what every tier has run with those and read `user.overlay.*`. The
//! test of redirected directories prints `SKIPPED` there; that a rename
//! of a snapshot directory is refused instead is asserted by
//! `user_attributes_are_read_from_a_userxattr_overlay` and, rename by
//! rename, by the model test. On real root nothing differs from before.

// Test helpers outside `#[test]` functions may unwrap too: any failure
// here is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use hr_testkit::privilege::{Privileges, skip_unless};

#[cfg(target_os = "linux")]
mod support;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "model/world.rs"]
mod world;

/// Run `body` when the machine allows it; print `SKIPPED` otherwise.
fn on_the_vm(allowed: bool, needs: &str, body: impl FnOnce()) {
    match skip_unless(allowed, needs) {
        Some(reason) => println!("{reason}"),
        None => body(),
    }
}

/// A test that needs Linux and root: runs `$body` there, prints
/// `SKIPPED` elsewhere.
macro_rules! root_test {
    ($name:ident, $body:path) => {
        #[test]
        fn $name() {
            let found = Privileges::detect();
            on_the_vm(found.linux && found.root, "Linux and root", || {
                #[cfg(target_os = "linux")]
                $body();
            });
        }
    };
}

root_test!(the_reader_reads_what_the_kernel_writes, linux::reader_on_a_real_overlay);
root_test!(the_model_of_the_upper_matches_the_kernel, linux::model_against_the_kernel);
root_test!(user_attributes_are_read_from_a_userxattr_overlay, linux::user_attributes);
root_test!(change_times_and_cookie_stamps_are_ordered, linux::stamp_order);
root_test!(
    the_first_lookup_of_a_made_directory_changes_the_upper,
    linux::first_lookup_sets_the_origin
);
root_test!(walk_times, linux::walk_times);

/// Linux without root: the trusted namespace cannot be read, and the
/// reader says so instead of reading "absent".
#[test]
fn trusted_attributes_are_refused_without_the_capability() {
    let found = Privileges::detect();
    on_the_vm(found.linux && !found.root, "Linux without root", || {
        #[cfg(target_os = "linux")]
        linux::unreadable_without_the_capability();
    });
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use hr_common::clock::BootId;
    use hr_common::{Epoch, Stamp, Token, WorktreeId};
    use hr_track::answer::Paths;
    use hr_track::judge::{EpochBinding, TrackState};
    use hr_track::rules::{self, Inputs, Outcome, RuleOptions};
    use hr_track::seen::{MemSeen, SeenFile};
    use hr_track::unvouched::{UnvouchedCache, UnvouchedNames};
    use hr_track::upper::linux::{KernelXattrs, XattrNamespace};
    use hr_track::upper::{DirUpper, MemBase, Walk};
    use hr_track::{SeenSet, UpperKind, UpperView};

    use super::support::{
        Cleanup, PRIVILEGED_OPTIONS, ctime_ns, mount_overlay, rootless, tier_options, tier_xattrs,
        touch_cookie, unique,
    };
    use super::world::{FsOp, Node, P, World};

    /// One overlay: a lower, an upper, a mount point.
    struct Overlay {
        upper: PathBuf,
        mount: PathBuf,
        state: PathBuf,
        _cleanup: Cleanup,
    }

    /// Make an overlay over `lower` files (a path ending in `/` is a
    /// directory). The upper starts as creation leaves it: a `.git`
    /// file and the top-level directories.
    fn overlay(label: &str, lower_tree: &BTreeMap<P, Node>, options: &str) -> Overlay {
        let name = unique(label);
        let data = PathBuf::from("/var/lib/hyperrepo/p5-track").join(&name);
        let point = PathBuf::from(format!("/tmp/hr-p5-track-{name}"));
        let mut cleanup = Cleanup::new();
        cleanup.tree(&data);
        cleanup.tree(&point);
        let (lower, upper, work, state) =
            (data.join("lower"), data.join("upper"), data.join("work"), data.join("state"));
        for dir in [&lower, &upper, &work, &state, &point] {
            fs::create_dir_all(dir).unwrap();
        }
        for (path, node) in lower_tree {
            let target = lower.join(std::ffi::OsStr::from_bytes(path));
            match node {
                Node::Dir(_) => fs::create_dir_all(&target).unwrap(),
                Node::File(version) => fs::write(&target, format!("{version}\n")).unwrap(),
            }
        }
        fs::write(upper.join(".git"), "gitdir: /nowhere\n").unwrap();
        for (path, node) in lower_tree {
            if matches!(node, Node::Dir(_)) && !path.contains(&b'/') {
                fs::create_dir(upper.join(std::ffi::OsStr::from_bytes(path))).unwrap();
            }
        }
        mount_overlay(&lower, &upper, &work, &point, options);
        cleanup.mount(&point);
        let overlay = Overlay { upper, mount: point, state, _cleanup: cleanup };
        // Creation ends with one look at every directory it made: see
        // `the_first_lookup_of_a_made_directory_changes_the_upper`.
        mounted_tree(&overlay.mount);
        overlay
    }

    fn tree(paths: &[&str]) -> BTreeMap<P, Node> {
        let mut out = BTreeMap::new();
        for (at, path) in paths.iter().enumerate() {
            match path.strip_suffix('/') {
                Some(dir) => out.insert(dir.as_bytes().to_vec(), Node::Dir(0)),
                None => out.insert(path.as_bytes().to_vec(), Node::File(at as u64 + 1)),
            };
        }
        out
    }

    const LOWER: &[&str] = &[
        ".gitignore",
        "top",
        "a/",
        "a/b/",
        "a/b/t",
        "a/b/sub/",
        "a/b/sub/s",
        "a/c/",
        "a/c/x",
        "d/",
        "d/x",
        "e/",
        "e/f/",
        "e/f/g/",
        "e/f/g/t1",
    ];

    /// The walk of a real upper as the model lists one: every
    /// non-directory that is not a whiteout is a `file`.
    fn listing(upper: &Path, namespace: XattrNamespace) -> Vec<String> {
        let mut lines = Vec::new();
        DirUpper::new(upper, KernelXattrs::new(namespace))
            .walk(&mut |entry| {
                let kind = match entry.kind {
                    UpperKind::Directory => "dir",
                    UpperKind::Whiteout => "whiteout",
                    _ => "file",
                };
                let mut line = format!("{kind} {}", String::from_utf8_lossy(entry.path));
                if entry.opaque {
                    line.push_str(" opaque");
                }
                if let Some(redirect) = entry.redirect {
                    line.push_str(&format!(" redirect={}", String::from_utf8_lossy(redirect)));
                }
                lines.push(line);
                Walk::Continue
            })
            .unwrap();
        lines
    }

    pub(super) fn reader_on_a_real_overlay() {
        if let Some(why) = hr_testkit::privilege::skip_in_one_identity(
            "an overlay with redirect_dir=on and trusted.overlay.* attributes",
        ) {
            println!("{why}");
            return;
        }
        let o = overlay("reader", &tree(LOWER), PRIVILEGED_OPTIONS);
        let m = &o.mount;
        KernelXattrs::new(XattrNamespace::Trusted).check_readable().unwrap();
        // As creation left it.
        assert_eq!(
            listing(&o.upper, XattrNamespace::Trusted),
            ["file .git", "dir a", "dir d", "dir e"]
        );

        // A deleted snapshot file is a whiteout.
        fs::remove_file(m.join("d/x")).unwrap();
        // A directory removed and made again hides the snapshot's.
        fs::remove_dir_all(m.join("a/c")).unwrap();
        fs::create_dir(m.join("a/c")).unwrap();
        // A renamed snapshot directory is a redirect, and a whiteout
        // where it was.
        fs::rename(m.join("a/b"), m.join("a/z")).unwrap();
        // An edit in place, a new file, a symlink, a socket.
        fs::OpenOptions::new().append(true).open(m.join("top")).unwrap().write_all(b"x").unwrap();
        fs::write(m.join("e/f/new"), b"n").unwrap();
        symlink("top", m.join("e/link")).unwrap();
        drop(std::os::unix::net::UnixListener::bind(m.join("e/sock")).unwrap());
        assert_eq!(
            listing(&o.upper, XattrNamespace::Trusted),
            [
                "file .git",
                "dir a",
                "whiteout a/b",
                "dir a/c opaque",
                "dir a/z redirect=b",
                "dir d",
                "whiteout d/x",
                "dir e",
                "dir e/f",
                "file e/f/new",
                "file e/link",
                "file e/sock",
                "file top",
            ]
        );
        // The kinds, unmerged.
        let mut kinds = BTreeMap::new();
        DirUpper::new(&o.upper, KernelXattrs::new(XattrNamespace::Trusted))
            .walk(&mut |entry| {
                kinds.insert(String::from_utf8_lossy(entry.path).into_owned(), entry.kind);
                Walk::Continue
            })
            .unwrap();
        assert_eq!(kinds["e/link"], UpperKind::Symlink);
        assert_eq!(kinds["e/sock"], UpperKind::Other);
        assert_eq!(kinds["d/x"], UpperKind::Whiteout);
        assert_eq!(kinds["top"], UpperKind::File);

        // To another parent: the redirect is absolute.
        fs::rename(m.join("a/z"), m.join("e/moved")).unwrap();
        let lines = listing(&o.upper, XattrNamespace::Trusted);
        assert!(lines.contains(&"dir e/moved redirect=/a/b".to_owned()), "{lines:#?}");
        // The snapshot's content shows through the redirect.
        assert_eq!(fs::read(m.join("e/moved/sub/s")).unwrap(), b"7\n");

        // The user namespace of attributes is empty on this overlay: a
        // reader of the wrong namespace sees plain directories.
        let wrong = listing(&o.upper, XattrNamespace::User);
        assert!(wrong.contains(&"dir a/c".to_owned()) && wrong.contains(&"dir e/moved".to_owned()));
    }

    /// A kernel fact creation has to know [measured here, kernel 7.0]:
    /// the first lookup, through the overlay, of a directory that was
    /// made in the upper by hand stores `overlay.origin` on it and,
    /// once, `overlay.impure` on its parent. Both are attribute writes:
    /// the change times of the directory and of the upper root move.
    /// A creation stamp taken before those lookups is older than the
    /// root, and the first answer is `/`.
    pub(super) fn first_lookup_sets_the_origin() {
        let name = unique("origin");
        let data = PathBuf::from("/var/lib/hyperrepo/p5-track").join(&name);
        let point = PathBuf::from(format!("/tmp/hr-p5-track-{name}"));
        let mut cleanup = Cleanup::new();
        cleanup.tree(&data);
        cleanup.tree(&point);
        for dir in ["lower/d", "lower/e/f", "upper/d", "upper/e", "work"] {
            fs::create_dir_all(data.join(dir)).unwrap();
        }
        fs::create_dir_all(&point).unwrap();
        fs::write(data.join("lower/d/x"), b"1").unwrap();
        let upper = data.join("upper");
        mount_overlay(&data.join("lower"), &upper, &data.join("work"), &point, tier_options());
        cleanup.mount(&point);
        let times = |upper: &Path| {
            [ctime_ns(upper), ctime_ns(&upper.join("d")), ctime_ns(&upper.join("e"))]
        };
        let mounted = times(&upper);
        std::thread::sleep(std::time::Duration::from_millis(20));
        // The mount point itself: nothing moves.
        fs::metadata(&point).unwrap();
        assert_eq!(times(&upper), mounted);
        // One directory: it and the root move, the other does not.
        fs::metadata(point.join("d")).unwrap();
        let first = times(&upper);
        assert!(first[0] > mounted[0] && first[1] > mounted[1], "{mounted:?} {first:?}");
        assert_eq!(first[2], mounted[2]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        // The other: it moves, the root does not move again.
        fs::read_dir(point.join("e")).unwrap().count();
        let second = times(&upper);
        assert!(second[2] > first[2]);
        assert_eq!(second[..2], first[..2]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        // From here on reads change nothing.
        mounted_tree(&point);
        fs::read(point.join("d/x")).unwrap();
        assert_eq!(times(&upper), second);
        // And to the reader they are plain directories throughout.
        assert_eq!(listing(&upper, tier_xattrs()), ["dir d", "dir e"]);
    }

    pub(super) fn user_attributes() {
        // The rootless tier's options: `userxattr`, no redirects. Mounted
        // by root here: the rig blocks unprivileged user namespaces.
        let o = overlay("userxattr", &tree(LOWER), "userxattr,index=off,metacopy=off");
        let m = &o.mount;
        fs::remove_file(m.join("d/x")).unwrap();
        fs::remove_dir_all(m.join("a/c")).unwrap();
        fs::create_dir(m.join("a/c")).unwrap();
        fs::write(m.join("a/c/new"), b"n").unwrap();
        let lines = listing(&o.upper, XattrNamespace::User);
        assert_eq!(
            lines,
            [
                "file .git",
                "dir a",
                "dir a/c opaque",
                "file a/c/new",
                "dir d",
                "whiteout d/x",
                "dir e"
            ]
        );
        KernelXattrs::new(XattrNamespace::User).check_readable().unwrap();
        // The trusted reader finds nothing here.
        assert!(listing(&o.upper, XattrNamespace::Trusted).contains(&"dir a/c".to_owned()));
        // Renaming a snapshot directory is refused in this tier.
        let error = fs::rename(m.join("a/b"), m.join("a/z")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EXDEV));
    }

    pub(super) fn unreadable_without_the_capability() {
        let error = KernelXattrs::new(XattrNamespace::Trusted).check_readable().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        KernelXattrs::new(XattrNamespace::User).check_readable().unwrap();
    }

    /// A small generator with a fixed seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n as u64).unwrap()
        }

        fn pick<T: Clone>(&mut self, list: &[T]) -> Option<T> {
            (!list.is_empty()).then(|| list[self.below(list.len())].clone())
        }
    }

    const NAMES: &[&str] = &["a", "b", "c", "n", "-x", "f", "g", "t"];

    fn draw(rng: &mut Rng, world: &World) -> Option<FsOp> {
        let mut dirs: Vec<P> = vec![Vec::new()];
        let mut files = Vec::new();
        for (path, node) in &world.plain {
            match node {
                Node::Dir(_) if path.iter().filter(|b| **b == b'/').count() < 3 => {
                    dirs.push(path.clone());
                }
                Node::Dir(_) => {}
                Node::File(_) => files.push(path.clone()),
            }
        }
        let new_name = |rng: &mut Rng, dirs: &[P]| {
            let dir = rng.pick(dirs)?;
            Some(super::world::join(&dir, NAMES[rng.below(NAMES.len())].as_bytes()))
        };
        Some(match rng.below(13) {
            0..=2 => FsOp::Write(new_name(rng, &dirs)?),
            3 => FsOp::Replace(new_name(rng, &dirs)?),
            4 => FsOp::Write(rng.pick(&files)?),
            5 => FsOp::Replace(rng.pick(&files)?),
            6 | 7 => FsOp::Delete(rng.pick(&files)?),
            8 => FsOp::Mkdir(new_name(rng, &dirs)?),
            9 => FsOp::RemoveTree(rng.pick(&dirs[1..])?),
            10 => FsOp::RenameFile(rng.pick(&files)?, new_name(rng, &dirs)?),
            11 => FsOp::RenameDir(rng.pick(&dirs[1..])?, new_name(rng, &dirs)?),
            _ => FsOp::CopyUp(rng.pick(&files)?),
        })
    }

    /// Apply an operation through the mount, as a tool would.
    fn apply(mount: &Path, op: &FsOp) {
        let at = |path: &P| mount.join(std::ffi::OsStr::from_bytes(path));
        match op {
            FsOp::Write(path) => {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(at(path))
                    .unwrap();
                file.write_all(b"w").unwrap();
            }
            FsOp::Replace(path) => {
                let temporary = at(path).with_extension("tmp~");
                fs::write(&temporary, b"r").unwrap();
                fs::rename(&temporary, at(path)).unwrap();
            }
            FsOp::Delete(path) => fs::remove_file(at(path)).unwrap(),
            FsOp::Mkdir(path) => fs::create_dir(at(path)).unwrap(),
            FsOp::RemoveTree(path) => fs::remove_dir_all(at(path)).unwrap(),
            FsOp::RenameFile(from, to) | FsOp::RenameDir(from, to) => {
                fs::rename(at(from), at(to)).unwrap();
            }
            FsOp::CopyUp(path) => {
                drop(fs::OpenOptions::new().write(true).open(at(path)).unwrap());
            }
            FsOp::SetIgnore(..) => unreachable!("not drawn here"),
        }
    }

    /// The change times of the upper's directories, the root as "".
    fn directory_times(upper: &Path) -> BTreeMap<String, u64> {
        let mut times = BTreeMap::from([(String::new(), ctime_ns(upper))]);
        DirUpper::new(upper, KernelXattrs::new(tier_xattrs()))
            .walk(&mut |entry| {
                if entry.kind == UpperKind::Directory {
                    times.insert(String::from_utf8_lossy(entry.path).into_owned(), entry.ctime_ns);
                }
                Walk::Continue
            })
            .unwrap();
        times
    }

    /// The merged tree as the mount shows it: files and directories.
    fn mounted_tree(mount: &Path) -> BTreeSet<String> {
        fn below(dir: &Path, relative: &str, out: &mut BTreeSet<String>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = if relative.is_empty() { name } else { format!("{relative}/{name}") };
                if path == ".git" {
                    continue;
                }
                if entry.file_type().unwrap().is_dir() {
                    out.insert(format!("{path}/"));
                    below(&entry.path(), &path, out);
                } else {
                    out.insert(path);
                }
            }
        }
        let mut out = BTreeSet::new();
        below(mount, "", &mut out);
        out
    }

    pub(super) fn model_against_the_kernel() {
        let steps: usize =
            std::env::var("HR_TRACK_KERNEL_STEPS").ok().and_then(|t| t.parse().ok()).unwrap_or(400);
        let (mut total, mut refused) = (0, 0u32);
        for seed in 1..=4u64 {
            let lower = tree(LOWER);
            let o = overlay("model", &lower, tier_options());
            let mut world = World::new(lower, 1, BTreeSet::new());
            // The model of the tier the overlay was mounted in.
            world.redirects = !rootless();
            let mut rng = Rng(0x6872_2d74_7261_636b ^ (seed << 32));
            let mut ran = Vec::new();
            for _ in 0..steps {
                let Some(op) = draw(&mut rng, &world) else { continue };
                // The rootless tier has no redirects: the kernel refuses
                // the rename of a directory that merges with the
                // snapshot, before it changes anything, and the model
                // of that tier does not apply it either.
                if let FsOp::RenameDir(from, to) = &op
                    && rootless()
                    && world.rename_needs_a_redirect(from, to)
                {
                    let at = |path: &P| o.mount.join(std::ffi::OsStr::from_bytes(path));
                    let before = listing(&o.upper, tier_xattrs());
                    let error = fs::rename(at(from), at(to)).unwrap_err();
                    assert_eq!(error.raw_os_error(), Some(libc::EXDEV), "{error}");
                    assert_eq!(listing(&o.upper, tier_xattrs()), before);
                    refused += 1;
                    continue;
                }
                // A second apart in the model, so that "changed by this
                // operation" is "has the current time".
                world.clock.advance(1_000_000_000);
                let mut before = directory_times(&o.upper);
                // A change is seen by its change time. Where the clock of
                // the file system ticks coarsely (Linux before 6.13: once
                // a timer tick) an operation in the tick of the last
                // change would leave no trace: wait for the next tick.
                // The wait is bounded: a cookie whose clock never passes
                // the upper's is a failure with a reason, not a hang.
                let newest = before.values().copied().max().unwrap_or(0);
                let waiting = std::time::Instant::now();
                while touch_cookie(&o.state.join("tick")).unwrap() <= newest {
                    assert!(
                        waiting.elapsed() < std::time::Duration::from_secs(5),
                        "the change time of a new file stayed at or below {newest} ns for 5 s: \
                         the clock of {} is behind the upper's",
                        o.state.display()
                    );
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                if !world.apply(&op) {
                    continue;
                }
                if let FsOp::RenameDir(from, to) = &op {
                    // What moved with the directory keeps its times under
                    // its new path.
                    let (from, to) = (String::from_utf8_lossy(from), String::from_utf8_lossy(to));
                    before = before
                        .into_iter()
                        .map(|(path, time)| match path.strip_prefix(&*from) {
                            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                                (format!("{to}{rest}"), time)
                            }
                            _ => (path, time),
                        })
                        .collect();
                }
                apply(&o.mount, &op);
                ran.push(op);
                total += 1;
                let context = || {
                    let text = |path: &P| String::from_utf8_lossy(path).into_owned();
                    let ops: Vec<String> = ran
                        .iter()
                        .map(|op: &FsOp| match op {
                            FsOp::Write(p) => format!("write {}", text(p)),
                            FsOp::Replace(p) => format!("replace {}", text(p)),
                            FsOp::Delete(p) => format!("delete {}", text(p)),
                            FsOp::Mkdir(p) => format!("mkdir {}", text(p)),
                            FsOp::RemoveTree(p) => format!("rm -r {}", text(p)),
                            FsOp::RenameFile(a, b) => format!("mv {} {}", text(a), text(b)),
                            FsOp::RenameDir(a, b) => format!("mv dir {} {}", text(a), text(b)),
                            FsOp::CopyUp(p) => format!("open for write {}", text(p)),
                            FsOp::SetIgnore(..) => String::new(),
                        })
                        .collect();
                    format!(
                        "seed {seed}\noperations: {ops:#?}\nupper: {:#?}",
                        listing(&o.upper, tier_xattrs())
                    )
                };
                world.check().unwrap();

                // The same entries, kinds and attributes.
                let model: Vec<String> =
                    world.upper_listing().into_iter().filter(|line| line != "file .git").collect();
                let kernel: Vec<String> = listing(&o.upper, tier_xattrs())
                    .into_iter()
                    .filter(|line| line != "file .git")
                    .collect();
                assert_eq!(model, kernel, "the upper differs (model, kernel): {}", context());

                // The same merged tree.
                let plain: BTreeSet<String> = world
                    .plain
                    .iter()
                    .map(|(path, node)| {
                        let path = String::from_utf8_lossy(path).into_owned();
                        if matches!(node, Node::Dir(_)) { format!("{path}/") } else { path }
                    })
                    .collect();
                assert_eq!(plain, mounted_tree(&o.mount), "the merged tree differs: {}", context());

                // The same directories got a new change time.
                let after = directory_times(&o.upper);
                let changed: BTreeSet<&String> = after
                    .iter()
                    .filter(|(path, time)| before.get(*path) != Some(*time))
                    .map(|(path, _)| path)
                    .collect();
                let now = world.fs_time();
                let mut expected = BTreeSet::new();
                if world.upper.root_ctime_ns == now {
                    expected.insert(String::new());
                }
                for (path, entry) in &world.upper.entries {
                    if entry.kind == UpperKind::Directory && entry.ctime_ns == now {
                        expected.insert(String::from_utf8_lossy(path).into_owned());
                    }
                }
                assert_eq!(
                    changed.into_iter().cloned().collect::<BTreeSet<_>>(),
                    expected,
                    "other directories changed (kernel, model): {}",
                    context()
                );
            }
        }
        println!(
            "KERNEL-MODEL: {total} operations on real overlays ({}), 0 differences from the model; \
             {refused} renames of a merging directory refused with EXDEV",
            tier_options()
        );
        assert!(total > steps);
        // Each tier's own truth about such a rename was seen: redirects
        // in the privileged tier (the listings above), refusals here.
        assert_eq!(refused > 0, rootless());
    }

    pub(super) fn stamp_order() {
        let o = overlay("stamps", &tree(LOWER), tier_options());
        let cookie = o.state.join("cookie");
        let rounds = 3_000u32;
        let (mut equal_after, mut equal_before) = (0u32, 0u32);
        for round in 0..rounds {
            // A stamp, then a change: the change is not older.
            let stamp = touch_cookie(&cookie).unwrap();
            let file = o.mount.join(format!("a/b/order-{}", round % 7));
            if round % 2 == 0 {
                fs::write(&file, b"x").unwrap();
            } else {
                let _ = fs::remove_file(&file);
                fs::write(o.mount.join("a/b/other"), b"y").unwrap();
                fs::remove_file(o.mount.join("a/b/other")).unwrap();
            }
            let changed = ctime_ns(&o.upper.join("a/b"));
            assert!(
                changed >= stamp,
                "round {round}: change {changed} is older than stamp {stamp}"
            );
            equal_after += u32::from(changed == stamp);
            // A change, then a stamp: the stamp is not older.
            let later = touch_cookie(&cookie).unwrap();
            assert!(
                later >= changed,
                "round {round}: stamp {later} is older than change {changed}"
            );
            equal_before += u32::from(later == changed);
        }
        println!(
            "STAMP-ORDER: {rounds} rounds on {}, 0 out of order; a change equal to the stamp \
             before it {equal_after} times, a stamp equal to the change before it {equal_before} times",
            fs::read_to_string("/proc/sys/kernel/osrelease").unwrap().trim()
        );
    }

    fn median(mut times: Vec<f64>) -> (f64, f64) {
        times.sort_by(f64::total_cmp);
        (times[0], times[times.len() / 2])
    }

    pub(super) fn walk_times() {
        let load = fs::read_to_string("/proc/loadavg").unwrap();
        for dirty in [10usize, 1_000, 50_000] {
            let o = overlay("walk", &tree(LOWER), tier_options());
            // Fifty files to a directory, two levels down, as an agent's
            // edits and build output are spread.
            for at in 0..dirty {
                let dir = o.mount.join(format!("a/gen/d{:04}", at / 50));
                if at % 50 == 0 {
                    fs::create_dir_all(&dir).unwrap();
                }
                fs::write(dir.join(format!("f{at}")), b"content\n").unwrap();
            }
            let upper = DirUpper::new(&o.upper, KernelXattrs::new(tier_xattrs()));
            let mut entries = 0u64;
            let walks: Vec<f64> = (0..7)
                .map(|_| {
                    entries = 0;
                    let started = Instant::now();
                    upper
                        .walk(&mut |_| {
                            entries += 1;
                            Walk::Continue
                        })
                        .unwrap();
                    started.elapsed().as_secs_f64() * 1e3
                })
                .collect();

            // A whole answer: the walk, the rules and the seen set.
            let id = WorktreeId::from_bytes([5; 16]);
            let binding = EpochBinding { boot_id: BootId([1; 16]), attach: 1, clock_offset_ns: 0 };
            let created = Stamp::from_ctime_ns(ctime_ns(&o.upper.join(".git")));
            let mut seen = SeenFile::create(&o.state.join("seen"), id, Epoch(5), binding).unwrap();
            let names = UnvouchedNames::new(&["node_modules".to_owned()]);
            let verdicts = UnvouchedCache::new();
            let mut token = Token::creation(id).encode().to_vec();
            let mut answers = Vec::new();
            let mut listed = 0;
            for _ in 0..8 {
                let walk_stamp =
                    Stamp::from_ctime_ns(touch_cookie(&o.state.join("cookie")).unwrap());
                let state = TrackState {
                    caller: id,
                    epoch: Epoch(5),
                    creation_epoch: Epoch(5),
                    creation_stamp: created,
                    walk_stamp,
                };
                let started = Instant::now();
                let outcome = rules::answer(&mut Inputs {
                    token: &token,
                    state,
                    binding,
                    upper: &upper,
                    base: &MemBase::default(),
                    seen: &mut seen,
                    unvouched: &names,
                    verdicts: &verdicts,
                    external_inputs: 0,
                    options: RuleOptions::default(),
                })
                .unwrap();
                answers.push(started.elapsed().as_secs_f64() * 1e3);
                let Outcome::Answer(answer, _) = outcome else { panic!("verdicts needed") };
                if let Paths::Listed(list) = &answer.paths {
                    listed = list.len();
                }
                token = answer.token.encode().to_vec();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let first = answers.remove(0);
            let (walk_min, walk_median) = median(walks);
            let (answer_min, answer_median) = median(answers);
            let mut in_memory = MemSeen::new(Epoch(5), binding);
            seen.for_each(&mut |path| {
                let mut one = hr_track::PathList::new();
                one.push_path(path);
                in_memory.record_answer(&one, 0, binding).unwrap();
            });
            assert_eq!(in_memory.len(), dirty);
            println!(
                "WALK dirty={dirty} upper_entries={entries} walk_ms min={walk_min:.2} \
                 median={walk_median:.2} | answer_ms first={first:.2} (appends {dirty} paths) \
                 later min={answer_min:.2} median={answer_median:.2} listed={listed} | \
                 loadavg {}",
                load.trim()
            );
        }
    }
}
