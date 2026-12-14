//! An append-only file of checksummed records: the shape of the ref
//! log, of the commit table and of the lease table.
//!
//! ```text
//! 0    the 32-byte header of hr_common::durable
//! 32   records, each:
//!        len        u32le   bytes of the body
//!        body       len bytes
//!        checksum   u64le   checksum64 of len and body
//! ```
//!
//! A record is appended with one `write`. What a crash can leave is a
//! prefix of the last record, or zeros where it would have been; both
//! are dropped at the next open and the file is cut back to its last
//! whole record. A write that fails part of the way (a full disk) is
//! cut off again at once, so that no later record lands behind a torn
//! one.
//!
//! What is dropped at open is a tail that holds no whole record. Bytes
//! that do not check and have a whole record somewhere behind them are
//! damage, wherever they are and whatever their length field says, and
//! the open fails: the file is never read around a hole, and a record
//! that was synced is never cut off as if it were torn. Whether a whole
//! record stands behind a bad one is found by trying every later offset
//! ([`whole_record_after`]): a length field that is itself damaged says
//! nothing about where the next record starts.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use hr_common::durable::{self, Durability, DurableError, FileKind, HEADER_LEN};

/// Largest body of one record. A ref name is bounded by the system's
/// longest path, a refusal reason by the ingest worker (it quotes a
/// bounded part of one path); anything larger in a length field is not
/// a record.
pub(crate) const MAX_BODY: usize = 64 << 10;

/// The header of a file whose records start right after it.
pub(crate) fn header(kind: &FileKind) -> [u8; HEADER_LEN] {
    // The header is 32 bytes long: its length always fits.
    kind.header(u32::try_from(HEADER_LEN).unwrap_or(u32::MAX))
}

/// Bytes of a record around its body: the length and the checksum.
const FRAMING: usize = 4 + 8;

/// One open log.
#[derive(Debug)]
pub(crate) struct RecordLog {
    path: PathBuf,
    kind: FileKind,
    file: File,
    records: u64,
    /// Bytes of the file: where the next record starts.
    end: u64,
}

fn io(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> DurableError {
    let path = path.to_path_buf();
    move |source| DurableError::Io { op, path, source }
}

/// The bytes of one record.
fn encode(body: &[u8]) -> Result<Vec<u8>, DurableError> {
    let len = u32::try_from(body.len()).ok().filter(|_| body.len() <= MAX_BODY).ok_or(
        DurableError::Damaged { kind: "record log", what: "a record body over the size limit" },
    )?;
    let mut out = Vec::with_capacity(body.len() + FRAMING);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
    let sum = durable::checksum64(&out);
    out.extend_from_slice(&sum.to_le_bytes());
    Ok(out)
}

/// What the bytes after the header hold.
struct Parsed {
    bodies: Vec<Vec<u8>>,
    /// Offset of the first byte that is not part of a whole record.
    end: usize,
}

/// The whole record that starts `bytes`, if one does: its body and its
/// length with the framing.
fn record_at(bytes: &[u8]) -> Option<(&[u8], usize)> {
    let len = bytes.first_chunk::<4>().map(|raw| u32::from_le_bytes(*raw) as usize)?;
    if len > MAX_BODY {
        return None;
    }
    let total = len + FRAMING;
    let (record, sum) = bytes.get(..total)?.split_at(4 + len);
    let stored = sum.first_chunk::<8>().map(|raw| u64::from_le_bytes(*raw))?;
    (stored == durable::checksum64(record)).then_some((&record[4..], total))
}

/// Whether a whole record starts anywhere after the first byte of
/// `tail`. A torn append is the last thing in its file and holds none;
/// a damaged record in the middle of the file has the records that
/// were appended after it behind it. The checksum is 64 bits wide: bytes
/// that are not a record do not pass for one.
fn whole_record_after(tail: &[u8]) -> bool {
    (1..tail.len()).any(|at| record_at(&tail[at..]).is_some())
}

fn parse(kind: &FileKind, bytes: &[u8], start: usize) -> Result<Parsed, DurableError> {
    let mut bodies = Vec::new();
    let mut at = start;
    while at < bytes.len() {
        let rest = &bytes[at..];
        // Zeros to the end: space a crash left where a record would be.
        if rest.iter().all(|byte| *byte == 0) {
            break;
        }
        let Some((body, total)) = record_at(rest) else {
            // Not a whole record: a torn append when nothing whole
            // follows, damage when something does.
            if whole_record_after(rest) {
                return Err(DurableError::Damaged { kind: kind.name, what: "record checksum" });
            }
            break;
        };
        bodies.push(body.to_vec());
        at += total;
    }
    Ok(Parsed { bodies, end: at })
}

impl RecordLog {
    /// Open or create the log at `path` and return it with the bodies of
    /// its records, oldest first. A torn tail is cut off.
    pub(crate) fn open(
        path: &Path,
        kind: FileKind,
    ) -> Result<(RecordLog, Vec<Vec<u8>>), DurableError> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(io("open", path))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io("read", path))?;
        if bytes.is_empty() {
            file.write_all(&header(&kind)).map_err(io("write", path))?;
            file.sync_all().map_err(io("sync", path))?;
            sync_parent(path)?;
            let end = HEADER_LEN as u64;
            return Ok((
                RecordLog { path: path.to_path_buf(), kind, file, records: 0, end },
                Vec::new(),
            ));
        }
        let start = kind.check(&bytes)?;
        let parsed = parse(&kind, &bytes, start)?;
        if parsed.end < bytes.len() {
            file.set_len(parsed.end as u64).map_err(io("truncate", path))?;
            file.sync_all().map_err(io("sync", path))?;
        }
        file.seek(SeekFrom::End(0)).map_err(io("seek", path))?;
        let records = parsed.bodies.len() as u64;
        let end = parsed.end as u64;
        Ok((RecordLog { path: path.to_path_buf(), kind, file, records, end }, parsed.bodies))
    }

    /// Records in the file.
    pub(crate) fn records(&self) -> u64 {
        self.records
    }

    /// Put another file in the place of the log's, and return the one
    /// that was there: how a test makes the next write fail.
    #[cfg(test)]
    pub(crate) fn swap_file(&mut self, file: File) -> File {
        std::mem::replace(&mut self.file, file)
    }

    /// Append one record. With `sync` the record is on disk when the call
    /// returns.
    pub(crate) fn append(&mut self, body: &[u8], sync: bool) -> Result<(), DurableError> {
        self.append_all(&[body], sync)
    }

    /// Append several records with one write, and with `sync` one sync.
    /// A write or a sync that fails leaves the file as it was before the
    /// call: what was written of the records is cut off again, so that
    /// the next append does not land behind a torn record.
    pub(crate) fn append_all(&mut self, bodies: &[&[u8]], sync: bool) -> Result<(), DurableError> {
        let mut records = Vec::new();
        for body in bodies {
            records.extend_from_slice(&encode(body)?);
        }
        let written = self.file.write_all(&records).map_err(io("append to", &self.path));
        let written = written.and_then(|()| {
            if sync { self.file.sync_data().map_err(io("sync", &self.path)) } else { Ok(()) }
        });
        if let Err(error) = written {
            self.cut();
            return Err(error);
        }
        self.end += records.len() as u64;
        self.records += bodies.len() as u64;
        Ok(())
    }

    /// Cut the file back to its last whole record, after an append that
    /// failed. Best effort: if the cut fails too, the next open finds a
    /// torn tail, or damage, and says so.
    fn cut(&mut self) {
        let _ = self.file.set_len(self.end);
        let _ = self.file.seek(SeekFrom::Start(self.end));
    }

    /// Replace the file with one that holds exactly `bodies`, by rename,
    /// synced.
    pub(crate) fn rewrite(&mut self, bodies: &[Vec<u8>]) -> Result<(), DurableError> {
        let mut bytes = header(&self.kind).to_vec();
        for body in bodies {
            bytes.extend_from_slice(&encode(body)?);
        }
        durable::write_atomic(&self.path, &bytes, Durability::FileAndDirectory)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .map_err(io("open", &self.path))?;
        file.seek(SeekFrom::End(0)).map_err(io("seek", &self.path))?;
        self.file = file;
        self.records = bodies.len() as u64;
        self.end = bytes.len() as u64;
        Ok(())
    }
}

/// Sync the directory that holds `path`, so that a new file's name is
/// durable.
pub(crate) fn sync_parent(path: &Path) -> Result<(), DurableError> {
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
    let parent = parent.unwrap_or_else(|| Path::new("."));
    File::open(parent).and_then(|dir| dir.sync_all()).map_err(io("sync directory of", path))
}

#[cfg(test)]
mod tests {
    use hr_testkit::TempDir;

    use super::*;

    const KIND: FileKind = FileKind { magic: *b"HRTESTL\0", name: "test log", version: 1 };

    fn bodies() -> Vec<Vec<u8>> {
        vec![b"first".to_vec(), Vec::new(), vec![7u8; 300]]
    }

    fn written(dir: &TempDir) -> PathBuf {
        let path = dir.path().join("log");
        let (mut log, old) = RecordLog::open(&path, KIND).unwrap();
        assert!(old.is_empty());
        for body in bodies() {
            log.append(&body, true).unwrap();
        }
        assert_eq!(log.records(), 3);
        path
    }

    #[test]
    fn records_read_back_and_appends_continue() {
        let dir = TempDir::new("hr-server-log").unwrap();
        let path = written(&dir);
        let (mut log, read) = RecordLog::open(&path, KIND).unwrap();
        assert_eq!(read, bodies());
        log.append(b"fourth", false).unwrap();
        drop(log);
        let (_, read) = RecordLog::open(&path, KIND).unwrap();
        assert_eq!(read.len(), 4);
        assert_eq!(read[3], b"fourth");
    }

    #[test]
    fn a_tail_cut_at_any_byte_drops_only_the_last_record() {
        let dir = TempDir::new("hr-server-log").unwrap();
        let path = written(&dir);
        let whole = std::fs::read(&path).unwrap();
        let last_start = whole.len() - (300 + FRAMING);
        for cut in last_start..whole.len() {
            std::fs::write(&path, &whole[..cut]).unwrap();
            let (log, read) = RecordLog::open(&path, KIND).unwrap();
            assert_eq!(read, bodies()[..2], "cut at {cut}");
            drop(log);
            // The torn bytes are gone: the next append lands on a record
            // boundary.
            assert_eq!(std::fs::metadata(&path).unwrap().len(), last_start as u64);
        }
        // Zeros where the last record would be are a torn tail too.
        let mut zeroed = whole[..last_start].to_vec();
        zeroed.extend_from_slice(&[0u8; 64]);
        std::fs::write(&path, &zeroed).unwrap();
        assert_eq!(RecordLog::open(&path, KIND).unwrap().1, bodies()[..2]);
    }

    /// One flipped bit anywhere before the last record is refused: the
    /// records behind it were synced and are never cut off as a torn
    /// tail. In the last record a flipped bit cannot be told from a torn
    /// append, and the record is dropped.
    #[test]
    fn damage_before_the_last_record_is_refused_wherever_it_is() {
        use hr_common::error::{Classify, ErrorKind};
        let dir = TempDir::new("hr-server-log").unwrap();
        let path = written(&dir);
        let whole = std::fs::read(&path).unwrap();
        let last_start = whole.len() - (300 + FRAMING);
        for at in 0..whole.len() {
            for bit in 0..8 {
                let mut damaged = whole.clone();
                damaged[at] ^= 1 << bit;
                std::fs::write(&path, &damaged).unwrap();
                match RecordLog::open(&path, KIND) {
                    Ok((_, read)) => {
                        assert!(
                            at >= last_start,
                            "bit {bit} of byte {at}, before the last record, went unnoticed: \
                             {} of 3 records were read",
                            read.len()
                        );
                        assert_eq!(read, bodies()[..2], "bit {bit} of byte {at}");
                    }
                    Err(error) => {
                        assert!(
                            matches!(error.kind(), ErrorKind::Corrupt | ErrorKind::Unsupported),
                            "byte {at}: {error}"
                        );
                    }
                }
            }
        }
    }

    /// The length field of a record in the middle, changed so that the
    /// record seems to run past the end of the file, to end exactly at
    /// it, or to be larger than any record: none is a torn tail.
    #[test]
    fn a_damaged_length_in_the_middle_is_not_a_torn_tail() {
        let dir = TempDir::new("hr-server-log").unwrap();
        let path = written(&dir);
        let whole = std::fs::read(&path).unwrap();
        let second = HEADER_LEN + 5 + FRAMING;
        // The second record is empty; the third has 300 bytes.
        let to_the_end = u32::try_from(whole.len() - second - FRAMING).unwrap();
        for len in [1u32, 300, to_the_end, to_the_end + 1, 40_000, u32::MAX] {
            let mut damaged = whole.clone();
            damaged[second..second + 4].copy_from_slice(&len.to_le_bytes());
            std::fs::write(&path, &damaged).unwrap();
            let error = RecordLog::open(&path, KIND).map(|(_, read)| read.len());
            assert!(error.is_err(), "length {len}: opened with {error:?} record(s)");
            assert_eq!(std::fs::read(&path).unwrap(), damaged, "length {len}: the file was cut");
        }
    }

    /// A write that fails part of the way leaves no torn record for the
    /// next append to land behind.
    #[test]
    fn a_failed_append_is_cut_off_again() {
        let dir = TempDir::new("hr-server-log").unwrap();
        let path = written(&dir);
        let (mut log, _) = RecordLog::open(&path, KIND).unwrap();
        let before = std::fs::metadata(&path).unwrap().len();
        // Seven bytes of a record reached the file before the write
        // failed.
        log.file.write_all(&encode(b"lost").unwrap()[..7]).unwrap();
        log.cut();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), before);
        log.append(b"fourth", true).unwrap();
        drop(log);
        let (_, read) = RecordLog::open(&path, KIND).unwrap();
        assert_eq!(read.len(), 4);
        assert_eq!(read[3], b"fourth");
    }

    /// A device that takes no byte: the append fails, and the log does
    /// not count the record.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_append_that_cannot_be_written_is_an_error() {
        let dir = TempDir::new("hr-server-log").unwrap();
        let path = written(&dir);
        let (mut log, _) = RecordLog::open(&path, KIND).unwrap();
        let end = log.end;
        log.file = OpenOptions::new().write(true).open("/dev/full").unwrap();
        assert!(log.append(b"lost", false).is_err());
        assert!(log.append_all(&[b"lost", b"too"], true).is_err());
        assert_eq!((log.records(), log.end), (3, end));
    }

    /// Set in the child process of the test below: the path of the log.
    #[cfg(target_os = "linux")]
    const SHORT_WRITE_CHILD: &str = "HR_SERVER_TEST_SHORT_WRITE_CHILD";
    #[cfg(target_os = "linux")]
    const SHORT_WRITE_TEST: &str =
        "log::tests::an_append_that_fails_part_of_the_way_is_cut_off_again";

    /// An append of which a part reaches the file before the write
    /// fails, on a regular file: the child runs under a file size limit
    /// with its signal ignored, so a write over the limit is a short
    /// write and then an error, as on a full disk. The part is cut off
    /// again by the append itself: the file is as before, and a record
    /// that fits is appended behind the last whole one. Linux only: the
    /// limit and the signal are set through `sh`, and nobody ran this
    /// elsewhere.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_append_that_fails_part_of_the_way_is_cut_off_again() {
        if let Some(path) = std::env::var_os(SHORT_WRITE_CHILD) {
            // The child. The limit is 512 or 1,024 bytes, as `sh` counts.
            let path = PathBuf::from(path);
            let (mut log, read) = RecordLog::open(&path, KIND).unwrap();
            assert_eq!(read, bodies());
            let before = std::fs::metadata(&path).unwrap().len();
            // Two records in one write, as a grant of two leases: the
            // first fits under the limit, the second does not.
            let lost = log.append_all(&[&b"fits"[..], &[9u8; 3000][..]], true);
            let after = std::fs::metadata(&path).unwrap().len();
            println!("CHILD failed={} before={before} after={after}", lost.is_err());
            let next = log.append(b"fourth", true);
            println!("CHILD next={} records={}", next.is_ok(), log.records());
            return;
        }
        let dir = TempDir::new("hr-server-log").unwrap();
        let path = written(&dir);
        let before = std::fs::metadata(&path).unwrap().len();
        assert!(before < 500, "the log must end below the child's limit: {before}");
        let script = format!(
            "trap '' XFSZ && ulimit -f 1 && exec \"$0\" --exact {SHORT_WRITE_TEST} --nocapture"
        );
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .arg(std::env::current_exe().unwrap())
            .env(SHORT_WRITE_CHILD, &path)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{said} {}", String::from_utf8_lossy(&output.stderr));
        // The append failed, what it wrote is gone, and the next record
        // landed behind the last whole one.
        assert!(
            said.contains(&format!("CHILD failed=true before={before} after={before}")),
            "{said}"
        );
        assert!(said.contains("CHILD next=true records=4"), "{said}");
        let (_, read) = RecordLog::open(&path, KIND).unwrap();
        assert_eq!(read.len(), 4);
        assert_eq!(read[3], b"fourth");
        let fourth = (b"fourth".len() + FRAMING) as u64;
        assert_eq!(std::fs::metadata(&path).unwrap().len(), before + fourth);
    }

    #[test]
    fn a_rewrite_replaces_the_records() {
        let dir = TempDir::new("hr-server-log").unwrap();
        let path = written(&dir);
        let (mut log, _) = RecordLog::open(&path, KIND).unwrap();
        log.rewrite(&[b"only".to_vec()]).unwrap();
        log.append(b"next", true).unwrap();
        drop(log);
        let (log, read) = RecordLog::open(&path, KIND).unwrap();
        assert_eq!(read, [b"only".to_vec(), b"next".to_vec()]);
        assert_eq!(log.records(), 2);
        assert!(encode(&vec![0u8; MAX_BODY + 1]).is_err());
    }
}
