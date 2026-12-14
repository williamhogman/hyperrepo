//! Finding and describing the first difference between two twins.

use serde::{Deserialize, Serialize};

use crate::observe::{Observation, Record, Separator};
use crate::twin::OpOutcome;

/// The first observation that differs, with a diff a human can act on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Difference {
    /// Name of the first differing record, for example `status` or
    /// `manifest`.
    pub record: String,
    pub detail: String,
    /// The records after the first that differ as well, in order. One
    /// defect usually shows in several; the first alone can mislead.
    pub also: Vec<String>,
}

/// Printable form of arbitrary bytes: ASCII stays, everything else and the
/// backslash are escaped, so a diff never hides a control character.
#[must_use]
pub fn escape(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(char::from(b)),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out
}

fn items(data: &[u8], separator: Separator) -> Vec<&[u8]> {
    let sep = match separator {
        Separator::Nul => 0u8,
        Separator::Line => b'\n',
    };
    let mut parts: Vec<&[u8]> = data.split(|b| *b == sep).collect();
    // A trailing separator does not make an empty last item.
    if parts.last().is_some_and(|p| p.is_empty()) {
        parts.pop();
    }
    parts
}

const MAX_LISTED: usize = 20;
const MAX_BYTES: usize = 2000;

fn clip(bytes: &[u8]) -> String {
    if bytes.len() > MAX_BYTES {
        format!("{} ... ({} bytes in total)", escape(&bytes[..MAX_BYTES]), bytes.len())
    } else {
        escape(bytes)
    }
}

/// Items of `a` that have no counterpart left in `b`, as a multiset
/// difference that keeps the order of `a`.
fn only_in<'a>(a: &[&'a [u8]], b: &[&[u8]]) -> Vec<&'a [u8]> {
    let mut remaining: std::collections::BTreeMap<&[u8], usize> = std::collections::BTreeMap::new();
    for item in b {
        *remaining.entry(item).or_default() += 1;
    }
    let mut out = Vec::new();
    for item in a {
        match remaining.get_mut(item) {
            Some(n) if *n > 0 => *n -= 1,
            _ => out.push(*item),
        }
    }
    out
}

fn list(out: &mut String, title: &str, entries: &[&[u8]]) {
    if entries.is_empty() {
        return;
    }
    out.push_str(&format!("  {title} ({}):\n", entries.len()));
    for item in entries.iter().take(MAX_LISTED) {
        out.push_str(&format!("    {}\n", clip(item)));
    }
    if entries.len() > MAX_LISTED {
        out.push_str(&format!("    ... and {} more\n", entries.len() - MAX_LISTED));
    }
}

/// Describe how two byte streams differ, item by item.
#[must_use]
pub fn diff_items(reference: &[u8], subject: &[u8], separator: Separator) -> String {
    let a = items(reference, separator);
    let b = items(subject, separator);
    let mut out = String::new();
    let missing = only_in(&a, &b);
    let extra = only_in(&b, &a);
    list(&mut out, "only in reference", &missing);
    list(&mut out, "only in subject", &extra);
    if missing.is_empty() && extra.is_empty() {
        // Same items, different order.
        if let Some(i) = a.iter().zip(&b).position(|(x, y)| x != y) {
            out.push_str(&format!(
                "  same items in a different order; first difference at item {i}:\n    reference: {}\n    subject:   {}\n",
                clip(a[i]),
                clip(b[i])
            ));
        }
    }
    out
}

fn diff_stream(out: &mut String, what: &str, reference: &[u8], subject: &[u8], sep: Separator) {
    if reference != subject {
        out.push_str(&format!("{what} differs:\n"));
        out.push_str(&diff_items(reference, subject, sep));
    }
}

fn diff_record(reference: &Record, subject: &Record) -> Option<Difference> {
    if reference == subject {
        return None;
    }
    let mut detail = String::new();
    if reference.code != subject.code {
        detail.push_str(&format!(
            "exit code differs: reference {}, subject {}\n",
            reference.code, subject.code
        ));
    }
    diff_stream(&mut detail, "output", &reference.data, &subject.data, reference.separator);
    diff_stream(&mut detail, "stderr", &reference.stderr, &subject.stderr, Separator::Line);
    Some(Difference { record: reference.name.to_owned(), detail, also: Vec::new() })
}

/// Compare two observations record by record, in order.
#[must_use]
pub fn first_difference(reference: &Observation, subject: &Observation) -> Option<Difference> {
    if reference.records.len() != subject.records.len() {
        return Some(Difference {
            record: "observation".into(),
            detail: format!(
                "record count differs: reference {}, subject {}\n",
                reference.records.len(),
                subject.records.len()
            ),
            also: Vec::new(),
        });
    }
    let mut differing =
        reference.records.iter().zip(&subject.records).filter_map(|(r, s)| diff_record(r, s));
    if let Some(mut first) = differing.next() {
        first.also = differing.map(|d| d.record).collect();
        return Some(first);
    }
    // The manifest is compared as a value too, so that the verdict never
    // rests on how it happens to be rendered.
    (reference.manifest != subject.manifest).then(|| Difference {
        record: "manifest".into(),
        detail: "the working trees differ although their rendered manifests are equal\n".into(),
        also: Vec::new(),
    })
}

/// Compare what one operation did in each twin.
#[must_use]
pub fn outcome_difference(reference: &OpOutcome, subject: &OpOutcome) -> Option<Difference> {
    if reference == subject {
        return None;
    }
    let mut detail = String::new();
    if reference.code != subject.code {
        detail.push_str(&format!(
            "exit code differs: reference {}, subject {}\n",
            reference.code, subject.code
        ));
    }
    diff_stream(&mut detail, "stdout", &reference.stdout, &subject.stdout, Separator::Line);
    diff_stream(&mut detail, "stderr", &reference.stderr, &subject.stderr, Separator::Line);
    Some(Difference { record: "operation".into(), detail, also: Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::Manifest;

    fn record(name: &'static str, data: &[u8]) -> Record {
        Record { name, code: 0, data: data.to_vec(), stderr: Vec::new(), separator: Separator::Nul }
    }

    fn observation(records: Vec<Record>) -> Observation {
        Observation { records, manifest: Manifest::default() }
    }

    #[test]
    fn equal_observations_have_no_difference() {
        let a = observation(vec![record("status", b"? a\0")]);
        assert_eq!(first_difference(&a, &a.clone()), None);
    }

    #[test]
    fn first_differing_record_is_reported_with_both_sides() {
        let a = observation(vec![record("status", b"? a\0? b\0"), record("manifest", b"x\0")]);
        let b = observation(vec![record("status", b"? a\0? c\0"), record("manifest", b"y\0")]);
        let d = first_difference(&a, &b).unwrap();
        assert_eq!(d.record, "status");
        assert!(d.detail.contains("only in reference (1)"));
        assert!(d.detail.contains("? b"));
        assert!(d.detail.contains("only in subject (1)"));
        assert!(d.detail.contains("? c"));
        assert!(!d.detail.contains("? a"));
    }

    #[test]
    fn every_differing_record_is_named_and_the_manifest_counts_as_a_value() {
        let a = observation(vec![record("a", b"1"), record("b", b"1"), record("c", b"1")]);
        let b = observation(vec![record("a", b"2"), record("b", b"1"), record("c", b"2")]);
        let d = first_difference(&a, &b).unwrap();
        assert_eq!((d.record.as_str(), d.also), ("a", vec!["c".to_owned()]));

        let mut other = a.clone();
        other.manifest.entries.insert(b"x".to_vec(), crate::observe::Entry::Dir);
        let d = first_difference(&a, &other).unwrap();
        assert_eq!(d.record, "manifest");
    }

    #[test]
    fn exit_codes_and_stderr_count() {
        let a = record("write-tree", b"");
        let mut b = a.clone();
        b.code = 128;
        b.stderr = b"fatal: boom\n".to_vec();
        let d = diff_record(&a, &b).unwrap();
        assert!(d.detail.contains("reference 0, subject 128"));
        assert!(d.detail.contains("fatal: boom"));
    }

    #[test]
    fn reordering_and_duplicates_are_visible() {
        let d = diff_items(b"a\0b\0", b"b\0a\0", Separator::Nul);
        assert!(d.contains("different order"));
        let d = diff_items(b"a\0a\0", b"a\0", Separator::Nul);
        assert!(d.contains("only in reference (1)"));
    }

    #[test]
    fn escape_shows_control_bytes() {
        assert_eq!(escape(b"a\0b\n\\\xff"), "a\\x00b\\n\\\\\\xff");
    }

    #[test]
    fn outcomes_compare_code_and_streams() {
        let a = OpOutcome { code: 0, stdout: b"ok\n".to_vec(), stderr: Vec::new() };
        let b = OpOutcome { code: 1, stdout: Vec::new(), stderr: b"NotFound".to_vec() };
        assert_eq!(outcome_difference(&a, &a.clone()), None);
        let d = outcome_difference(&a, &b).unwrap();
        assert_eq!(d.record, "operation");
        assert!(d.detail.contains("NotFound"));
    }
}
