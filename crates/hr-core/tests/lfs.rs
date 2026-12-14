//! hr-core's pointer rules against stock git-lfs.
//!
//! `LfsPointer::recognize` claims to draw the line between "a pointer"
//! and "an ordinary blob" exactly where git-lfs's smudge filter draws it.
//! These tests ask git-lfs itself: they run `git lfs smudge` on a blob
//! and require hr-core to predict what came out. They need `git-lfs` on
//! the PATH and print `SKIPPED` without it.

// Test helpers outside `#[test]` functions may unwrap too: any failure here
// is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::process::Command;

use hr_core::{LfsPointer, LfsPointerError, Sha256};

use common::Repo;

/// The content of the one LFS object the fixture repository holds.
const OBJECT: &[u8] = b"real content of the object\n";

/// What `git lfs smudge` did with a blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Smudge {
    /// Wrote the object's content.
    Object,
    /// Wrote the blob unchanged.
    PassedThrough,
    /// Wrote nothing and succeeded: a pointer of size 0.
    Empty,
    /// Failed: a pointer whose object it cannot produce (another id or
    /// size, or extensions that are not configured).
    Failed,
}

/// A repository with git-lfs's object store holding [`OBJECT`], or `None`
/// (after printing why) when git-lfs is not installed.
struct Fixture {
    repo: Repo,
    sha256: Sha256,
}

impl Fixture {
    fn new(label: &str) -> Option<Fixture> {
        if Command::new("git-lfs").arg("version").output().is_err() {
            println!("SKIPPED: git-lfs is not installed");
            return None;
        }
        let repo = Repo::init(label);
        // The id is computed by a tool that is not this crate's.
        let (ok, out) = repo.git_outcome(&["lfs", "pointer", "--file=/dev/stdin"], OBJECT);
        let text = String::from_utf8(out).unwrap();
        assert!(ok, "git lfs pointer failed");
        let hex = text.split("oid sha256:").nth(1).unwrap().lines().next().unwrap().to_owned();
        let fixture = Fixture { repo, sha256: hex.parse().unwrap() };
        fixture.put_object();
        Some(fixture)
    }

    /// Git-lfs removes a local object whose length differs from the size
    /// a pointer states, so the object is put back before every run.
    fn put_object(&self) {
        let hex = self.sha256.to_string();
        let dir = self.repo.path().join(".git/lfs/objects").join(&hex[..2]).join(&hex[2..4]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&hex), OBJECT).unwrap();
    }

    fn pointer(&self) -> LfsPointer {
        LfsPointer { sha256: self.sha256, size: OBJECT.len() as u64 }
    }

    fn smudge(&self, blob: &[u8]) -> Smudge {
        self.put_object();
        let (ok, out) = self.repo.git_outcome(&["lfs", "smudge"], blob);
        if !ok {
            Smudge::Failed
        } else if out == blob {
            Smudge::PassedThrough
        } else if out == OBJECT {
            Smudge::Object
        } else if out.is_empty() {
            Smudge::Empty
        } else {
            panic!("git lfs smudge wrote {} unexpected bytes", out.len());
        }
    }

    /// What hr-core says git-lfs does with `blob`.
    fn predicted(&self, blob: &[u8]) -> Smudge {
        match LfsPointer::recognize(blob) {
            Ok(None) => Smudge::PassedThrough,
            Ok(Some(pointer)) if pointer.size == 0 && !blob.is_empty() => Smudge::Empty,
            Ok(Some(pointer)) if pointer == self.pointer() => Smudge::Object,
            Ok(Some(_)) | Err(LfsPointerError::Extension) => Smudge::Failed,
            Err(other) => panic!("recognize returned {other:?}"),
        }
    }
}

/// The review that found the old classification wrong: thirteen
/// encodings, of which git-lfs smudges ten. `parse` must not call any of
/// those ten an ordinary blob, and must not resolve what git-lfs passes
/// through.
#[test]
fn blobs_git_lfs_smudges_are_never_classified_as_ordinary_blobs() {
    let Some(fixture) = Fixture::new("lfs-review") else { return };
    let (sha, size) = (fixture.sha256.to_string(), OBJECT.len());
    let v1 = "version https://git-lfs.github.com/spec/v1";
    let variants: Vec<(&str, String)> = vec![
        ("canonical", format!("{v1}\noid sha256:{sha}\nsize {size}\n")),
        (
            "hawser version url",
            format!("version https://hawser.github.com/spec/v1\noid sha256:{sha}\nsize {size}\n"),
        ),
        (
            "git-media version url",
            format!("version http://git-media.io/v/2\noid sha256:{sha}\nsize {size}\n"),
        ),
        ("CRLF line ends", format!("{v1}\r\noid sha256:{sha}\r\nsize {size}\r\n")),
        ("no final newline", format!("{v1}\noid sha256:{sha}\nsize {size}")),
        ("trailing blank line", format!("{v1}\noid sha256:{sha}\nsize {size}\n\n")),
        ("leading space", format!(" {v1}\noid sha256:{sha}\nsize {size}\n")),
        ("leading newline", format!("\n{v1}\noid sha256:{sha}\nsize {size}\n")),
        ("size with leading zero", format!("{v1}\noid sha256:{sha}\nsize 0{size}\n")),
        ("size with plus sign", format!("{v1}\noid sha256:{sha}\nsize +{size}\n")),
        ("keys reordered", format!("{v1}\nsize {size}\noid sha256:{sha}\n")),
        ("upper-case hex", format!("{v1}\noid sha256:{}\nsize {size}\n", sha.to_uppercase())),
        ("not a pointer", "just some text\n".to_owned()),
    ];
    let mut smudged_count = 0;
    for (label, text) in &variants {
        let smudged = fixture.smudge(text.as_bytes()) == Smudge::Object;
        smudged_count += usize::from(smudged);
        let parsed = LfsPointer::parse(text.as_bytes());
        let recognized = LfsPointer::recognize(text.as_bytes());
        println!("{label}: git-lfs smudges it: {smudged}; hr-core: {parsed:?}");
        if smudged {
            assert_ne!(
                parsed,
                Err(LfsPointerError::NotAPointer),
                "{label}: called an ordinary blob"
            );
            assert_eq!(recognized, Ok(Some(fixture.pointer())), "{label}");
        } else {
            assert_eq!(parsed, Err(LfsPointerError::NotAPointer), "{label}");
            assert_eq!(recognized, Ok(None), "{label}: resolved what git-lfs passes through");
        }
    }
    assert_eq!(smudged_count, 10, "the fixture lost its meaning");
}

/// Pointers with extension lines. Git-lfs fails on one whose object it
/// would have to run through extension programs, but a pointer of size 0
/// is an empty file to it before it looks at anything else, extension
/// lines included (found by the review of T24, round 1, and by the fuzz
/// below at `HR_LFS_FUZZ_SEED=7`, case 9977).
#[test]
fn extension_pointers_are_predicted() {
    let Some(fixture) = Fixture::new("lfs-ext") else { return };
    let (sha, size) = (fixture.sha256.to_string(), OBJECT.len());
    let v1 = "version https://git-lfs.github.com/spec/v1";
    let ext = format!("ext-0-foo sha256:{sha}\n");
    let cases: Vec<(&str, String, Smudge)> = vec![
        ("no extension", format!("{v1}\noid sha256:{sha}\nsize {size}\n"), Smudge::Object),
        ("no extension, size 0", format!("{v1}\noid sha256:{sha}\nsize 0\n"), Smudge::Empty),
        ("extension", format!("{v1}\n{ext}oid sha256:{sha}\nsize {size}\n"), Smudge::Failed),
        ("extension, size 0", format!("{v1}\n{ext}oid sha256:{sha}\nsize 0\n"), Smudge::Empty),
        (
            "two extensions, size -0, CRLF",
            format!("{v1}\r\n{ext}ext-1-bar sha256:{sha}\r\noid sha256:{sha}\r\nsize -0\r\n"),
            Smudge::Empty,
        ),
        (
            "extension with a bad value, size 0",
            format!("{v1}\next-0-foo sha256:bad\noid sha256:{sha}\nsize 0\n"),
            Smudge::PassedThrough,
        ),
    ];
    for (label, text, recorded) in &cases {
        let actual = fixture.smudge(text.as_bytes());
        let predicted = fixture.predicted(text.as_bytes());
        println!("{label}: git lfs smudge: {actual:?}; hr-core predicts: {predicted:?}");
        assert_eq!(actual, *recorded, "{label}: git-lfs no longer does what was recorded");
        assert_eq!(predicted, actual, "{label}");
    }
}

/// A small deterministic generator, so that a failure can be replayed.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % bound as u64).unwrap()
    }

    fn pick<'a, T: ?Sized>(&mut self, items: &[&'a T]) -> &'a T {
        items[self.below(items.len())]
    }
}

/// One edit of a blob, chosen to land on the rules the decoder has.
fn mutate(rng: &mut XorShift, blob: &mut Vec<u8>, sha: &str) {
    let spaces: [&[u8]; 14] = [
        b" ",
        b"\n",
        b"\r",
        b"\t",
        b"\x0b",
        b"\x0c",
        b"\r\n",
        b"\xc2\xa0",
        b"\xc2\x85",
        b"\xe2\x80\x83",
        b"\xe3\x80\x80",
        b"\x85",
        b"\xe2\x80\x8b",
        b"\0",
    ];
    let bytes: &[u8] = b"0123456789abcdefABCDEFgz+-_: \n\r\t.xvsieo";
    match rng.below(14) {
        0 => {
            let at = rng.below(blob.len());
            blob[at] = bytes[rng.below(bytes.len())];
        }
        1 => {
            let at = rng.below(blob.len() + 1);
            blob.insert(at, bytes[rng.below(bytes.len())]);
        }
        2 => {
            let at = rng.below(blob.len());
            blob.remove(at);
        }
        3 => {
            let mut next = rng.pick(&spaces).to_vec();
            next.extend_from_slice(blob);
            *blob = next;
        }
        4 => blob.extend_from_slice(rng.pick(&spaces)),
        5 => {
            // A line moved, doubled or dropped.
            let mut lines: Vec<Vec<u8>> =
                blob.split_inclusive(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
            let from = rng.below(lines.len());
            match rng.below(3) {
                0 => {
                    let line = lines.remove(from);
                    let to = rng.below(lines.len() + 1);
                    lines.insert(to, line);
                }
                1 => lines.insert(from, lines[from].clone()),
                _ => {
                    lines.remove(from);
                }
            }
            *blob = lines.concat();
        }
        6 => {
            let urls: [&str; 5] = [
                "http://git-media.io/v/2",
                "https://hawser.github.com/spec/v1",
                "https://git-lfs.github.com/spec/v1",
                "https://git-lfs.github.com/spec/v2",
                "http://git-lfs.github.com/spec/v1",
            ];
            let text = String::from_utf8_lossy(blob).replacen(
                "https://git-lfs.github.com/spec/v1",
                rng.pick(&urls),
                1,
            );
            *blob = text.into_bytes();
        }
        7 => {
            // An extension line somewhere, well formed or not.
            let keys: [&str; 8] = [
                "ext-0-foo",
                "ext-1-bar",
                "ext-0-bar",
                "ext-9-a_b",
                "ext-0-a.b",
                "ext-10-foo",
                "ext--foo",
                "ext-0-",
            ];
            let values: [&str; 3] = ["sha256:", "sha1:", "sha256:x"];
            let line = format!("{} {}{sha}\n", rng.pick(&keys), rng.pick(&values));
            let mut lines: Vec<Vec<u8>> =
                blob.split_inclusive(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
            let at = rng.below(lines.len() + 1);
            lines.insert(at, line.into_bytes());
            *blob = lines.concat();
        }
        8 => {
            let sizes: [&str; 12] = [
                "0",
                "-0",
                "+0",
                "027",
                "+27",
                "-27",
                "27 ",
                " 27",
                "1_0",
                "0x1b",
                "9223372036854775808",
                "",
            ];
            let size = OBJECT.len().to_string();
            let text = String::from_utf8_lossy(blob).replacen(
                &format!("size {size}"),
                &format!("size {}", rng.pick(&sizes)),
                1,
            );
            *blob = text.into_bytes();
        }
        9 => {
            // Line ends as CRLF.
            let mut next = Vec::new();
            for &byte in blob.iter() {
                if byte == b'\n' {
                    next.push(b'\r');
                }
                next.push(byte);
            }
            *blob = next;
        }
        10 => {
            // Padding up to, or just short of, the 1,024 bytes git-lfs
            // reads, then bytes it must not look at.
            let target = 1024 - rng.below(3);
            if blob.len() < target {
                let pad = rng.pick(&[&b" "[..], b"\n", b"\r\n"]);
                while blob.len() + pad.len() <= target {
                    blob.extend_from_slice(pad);
                }
                blob.resize(target, b' ');
                blob.extend_from_slice(b"JUNK beyond the cutoff\n");
            }
        }
        11 => {
            // White space in front that pushes the pointer over the cutoff.
            let lead = 1024usize.saturating_sub(blob.len()) + rng.below(5);
            let mut next = vec![b'\n'; lead.saturating_sub(2)];
            next.extend_from_slice(blob);
            *blob = next;
        }
        12 => {
            let at = rng.below(blob.len());
            blob[at] = blob[at].to_ascii_uppercase();
        }
        _ => {
            let at = rng.below(blob.len() + 1);
            blob.splice(at..at, rng.pick(&spaces).iter().copied());
        }
    }
}

/// The decoder is a transcription of git-lfs's: on blobs made by one to
/// three edits of a canonical pointer, `recognize` predicts what
/// `git lfs smudge` does. The seed is fixed. A case costs one git-lfs
/// process (about 0.03 s on Linux 6.12: review round 2 timed 16,000 cases
/// at 462.56 s there), and a default run takes 40 cases;
/// `HR_LFS_FUZZ_CASES` and `HR_LFS_FUZZ_SEED` explore further, and a run
/// of 300 or more must reach every outcome.
#[test]
fn recognize_predicts_git_lfs_smudge_on_edited_pointers() {
    let Some(fixture) = Fixture::new("lfs-fuzz") else { return };
    let env = |name: &str| std::env::var(name).ok().and_then(|value| value.parse::<u64>().ok());
    let cases = env("HR_LFS_FUZZ_CASES").unwrap_or(40);
    let seed = env("HR_LFS_FUZZ_SEED").unwrap_or(0x6c66_732d_6675_7a7a);
    let mut rng = XorShift(seed);
    let sha = fixture.sha256.to_string();
    let canonical = fixture.pointer().encode();
    let mut outcomes = std::collections::BTreeMap::new();
    for case in 0..cases {
        let mut blob = canonical.clone();
        for _ in 0..=rng.below(3) {
            if blob.is_empty() {
                break;
            }
            mutate(&mut rng, &mut blob, &sha);
        }
        let actual = fixture.smudge(&blob);
        let predicted = fixture.predicted(&blob);
        assert_eq!(
            predicted,
            actual,
            "seed {seed:#x}, case {case}: hr-core predicts {predicted:?}, git-lfs did {actual:?} with {:?}",
            String::from_utf8_lossy(&blob)
        );
        *outcomes.entry(format!("{actual:?}")).or_insert(0u64) += 1;
    }
    println!("git-lfs outcomes over {cases} cases: {outcomes:?}");
    // The generator must reach every outcome, or the test proves little.
    if cases >= 300 {
        for outcome in ["Object", "PassedThrough", "Empty", "Failed"] {
            assert!(outcomes.contains_key(outcome), "no case ended as {outcome}");
        }
    }
}
