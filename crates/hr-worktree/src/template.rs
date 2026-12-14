//! Index templates: build, cache, deliver.
//!
//! A template is the first index of every worktree at one commit in one
//! view: version 4, cache-tree, fsmonitor extension with every entry
//! valid, stat fields from the contract, and the untracked cache one
//! stock `git status` added (architecture, section 7.3). A gitlink is
//! never valid, so a commit with one gets no template:
//! [`TemplateCache::store`] refuses its index. Delivery is a copy and
//! two same-length overwrites.
//!
//! ## Building
//!
//! 1. [`native_index`]: the native writer emits entries, cache-tree and
//!    fsmonitor extension from the tree records. Stat words come from
//!    `hr_core::IndexStat::for_entry`. The token is the creation token of
//!    the placeholder worktree id.
//! 2. The agent mounts a template worktree at the reserved slot with
//!    that index and an empty hook answer, and runs one stock
//!    `git status`, which adds the untracked cache.
//! 3. [`TemplateCache::store`] records where the slot path and the token
//!    sit in the result and publishes the file.
//!
//! A commit without a template gets the step 1 index; the agent bakes
//! the template afterwards.
//!
//! ## File: `<node>/templates/<view>/<commit>.<env>.tpl`
//!
//! `<env>` is the template environment key as 16 hex digits: a change of
//! anything the untracked cache was baked under makes a new file, never
//! a wrong one.
//!
//! ```text
//! 0     header          32 bytes: hr_common::durable, magic "HRTMPL\0\0",
//!                       header length 4096
//! 32    commit          20 bytes
//! 52    view.contract   u32le
//! 56    view.uid        u32le
//! 60    view.gid        u32le
//! 64    env             u64le   TemplateEnv::key
//! 72    index_len       u64le
//! 80    token_offset    u64le   offset in the index of the 64-byte token
//! 88    slot_offset     u64le   offset in the index of the slot path in
//!                               the untracked cache; 0: no untracked cache
//! 96    slot_len        u32le   length of the slot path baked in
//! 100   flags           u32le   bit 0: has an untracked cache
//! 104   index_checksum  u64le   checksum64 of the index bytes
//! 112   checksum        u64le   checksum64 of bytes 32..112
//! 120   zero to 4096
//! 4096  index           index_len bytes
//! ```
//!
//! The index starts on a block boundary so that a file system with
//! reflinks can share it.
//!
//! Rules: a template is written to a temporary name, synced and renamed
//! (it is not on the creation path). It is checked against its checksums
//! once, when the cache opens it, never at delivery. A damaged template
//! is deleted and rebuilt: it is a derived artifact, built locally from
//! verified records (R-ENG-VERIFY-WHAT-YOU-FETCH). Retention: live
//! commits and the `store.templates_kept` most recently used others.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use hr_common::durable::{self, Durability, DurableError, FileKind, HEADER_LEN, checksum64};
use hr_common::{Token, View, WorktreeId};
use hr_core::{EntryKind, IndexStat, Oid, PathHash, TreeEntryRef};
use hr_index::{Checksum, Index, IndexWriter, Session, Tail, Trailer, WriteVersion, ZERO_STAT};
use hr_store::{StoreError, TreeSnapshot};

use crate::WorktreeError;

/// The file kind of a template.
pub const TEMPLATE_FILE: FileKind =
    FileKind { magic: *b"HRTMPL\0\0", name: "index template", version: 1 };

/// Length of a template's header: the offset of the index.
pub const TEMPLATE_HEADER_LEN: u32 = 4096;

/// The signature of git's untracked cache extension.
const EXT_UNTRACKED: [u8; 4] = *b"UNTR";

/// How the identity string of an untracked cache starts: git writes
/// `Location <work tree>, system <uname sysname>` and a NUL
/// (`untracked_cache_ident` in git's `dir.c`) [measured: git 2.53.0,
/// 2026-11-19, `tests/git.rs`].
const IDENT_LOCATION: &[u8] = b"Location ";

/// What follows the work tree in the identity string.
const IDENT_SYSTEM: &[u8] = b", system ";

/// Bit 0 of a template's flags: it has an untracked cache.
const FLAG_UNTRACKED: u32 = 1;

/// End of the checked part of a template's header.
const HEADER_FIELDS_END: usize = 112;

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> WorktreeError {
    let path = path.display().to_string();
    move |source| WorktreeError::Io { op, path, source }
}

fn index_error(error: impl std::fmt::Display) -> WorktreeError {
    WorktreeError::Index(error.to_string())
}

/// Everything outside the tree that a baked untracked cache depends on.
/// Two environments with different keys never share a template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateEnv {
    /// `git version` of the binary that baked the untracked cache.
    pub git_version: String,
    /// The slot root: every slot path has its length plus five bytes.
    pub slot_root: PathBuf,
    /// Content hash of the common dir's `info/exclude`.
    pub info_exclude: u64,
    /// Content hash of the file `core.excludesFile` names; 0 when unset.
    pub excludes_file: u64,
    /// `uname` fields git stores in the untracked cache ident.
    pub uname: String,
}

impl TemplateEnv {
    /// The key: `checksum64` over the fields, each length-prefixed.
    #[must_use]
    pub fn key(&self) -> u64 {
        let mut bytes = Vec::new();
        for field in [
            self.git_version.as_bytes(),
            self.slot_root.as_os_str().as_bytes(),
            self.uname.as_bytes(),
        ] {
            bytes.extend_from_slice(&(field.len() as u64).to_le_bytes());
            bytes.extend_from_slice(field);
        }
        bytes.extend_from_slice(&self.info_exclude.to_le_bytes());
        bytes.extend_from_slice(&self.excludes_file.to_le_bytes());
        checksum64(&bytes)
    }
}

/// Which template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TemplateKey {
    /// The view.
    pub view: View,
    /// The commit.
    pub commit: Oid,
    /// [`TemplateEnv::key`].
    pub env: u64,
}

impl TemplateKey {
    /// The file name below the view's template directory.
    #[must_use]
    pub fn file_name(&self) -> String {
        format!("{}.{:016x}.tpl", self.commit, self.env)
    }

    /// The key a file name below a view's directory stands for.
    fn from_file_name(view: View, name: &str) -> Option<TemplateKey> {
        let mut parts = name.split('.');
        let (commit, env, extension) = (parts.next()?, parts.next()?, parts.next()?);
        if extension != "tpl" || parts.next().is_some() || env.len() != 16 {
            return None;
        }
        Some(TemplateKey {
            view,
            commit: commit.parse().ok()?,
            env: u64::from_str_radix(env, 16).ok()?,
        })
    }
}

/// Walk one tree of a commit into an index session, depth first, in
/// git's tree order.
fn walk_tree(
    trees: &TreeSnapshot,
    session: &mut Session<'_>,
    tree: &Oid,
    dir: &PathHash,
    stat: &dyn Fn(&TreeEntryRef<'_>, &PathHash) -> IndexStat,
) -> Result<(), WorktreeError> {
    let view = trees.get(tree)?;
    for entry in view.iter() {
        let entry = entry.map_err(StoreError::from)?;
        if entry.kind() == EntryKind::Tree {
            session.enter_tree(entry.name(), entry.oid()).map_err(index_error)?;
            walk_tree(trees, session, entry.oid(), &dir.child(entry.name()), stat)?;
            session.leave_tree().map_err(index_error)?;
        } else {
            session
                .entry(entry.name(), entry.mode(), entry.oid(), &stat(&entry, dir))
                .map_err(index_error)?;
        }
    }
    Ok(())
}

/// Write the version 4 index of a root tree with the given stat words
/// and tail.
fn write_index(
    trees: &TreeSnapshot,
    root_tree: &Oid,
    stat: &dyn Fn(&TreeEntryRef<'_>, &PathHash) -> IndexStat,
    tail: &Tail<'_>,
) -> Result<Vec<u8>, WorktreeError> {
    let mut writer = IndexWriter::new();
    let mut session = writer.begin(WriteVersion::V4, root_tree);
    walk_tree(trees, &mut session, root_tree, &PathHash::ROOT, stat)?;
    Ok(session.finish(tail).map_err(index_error)?.to_vec())
}

/// Write the native index of a commit: creation step 4 without a
/// template, and step 1 of a bake. Walks the tree records depth first in
/// git's tree order and returns the index bytes, 11 to 14 ms at 100k
/// entries (store-formats summary).
///
/// Version 4, a cache-tree with every record valid, the fsmonitor
/// extension with `token` and every entry but the gitlinks valid, no
/// checksum (`index.skipHash=true`). Stat words are the contract's
/// (`hr_core::IndexStat::for_entry`) for files and symlinks and zero
/// for gitlinks, as stock git stores them.
pub fn native_index(
    trees: &TreeSnapshot,
    root_tree: &Oid,
    view: View,
    token: &Token,
) -> Result<Vec<u8>, WorktreeError> {
    let owner = view.owner();
    let token = token.encode();
    let tail = Tail {
        raw: &[],
        fsmonitor_token: Some(&token),
        end_of_index_entries: false,
        trailer: Trailer::Zero,
    };
    let stat = |entry: &TreeEntryRef<'_>, dir: &PathHash| {
        IndexStat::for_entry(entry, dir, owner).unwrap_or(ZERO_STAT)
    };
    write_index(trees, root_tree, &stat, &tail)
}

/// The index stock `git read-tree` writes for a root tree under the
/// pinned configuration: the same walk as [`native_index`] with zero
/// stat words and no fsmonitor extension. It is the first half of
/// INV-INDEX-EQUIV (the bytes equal stock git's at zero stat fields),
/// and what `hr doctor` and the tests compare with the stock binary.
pub fn read_tree_index(trees: &TreeSnapshot, root_tree: &Oid) -> Result<Vec<u8>, WorktreeError> {
    write_index(trees, root_tree, &|_, _| ZERO_STAT, &Tail::plain(Trailer::Zero))
}

/// Write index bytes as a new worktree's index file: creation step 4
/// without a template, and the index attach rebuilds. No sync.
pub fn write_index_file(dest: &Path, index: &[u8]) -> Result<(), WorktreeError> {
    std::fs::write(dest, index).map_err(io_error("write", dest))
}

/// Whether an index file is one stock git reads: present and valid from
/// its header to its trailer. Attach rebuilds an index that is not.
#[must_use]
pub fn index_intact(path: &Path) -> bool {
    std::fs::read(path).is_ok_and(|bytes| Index::parse(&bytes).is_ok())
}

/// Write the index of a fork: the source's index bytes, with the
/// token replaced by one that is never current when the replacement
/// keeps every other byte valid (an `hr1` token of the fixed length in
/// an index without a checksum). Returns whether the token was
/// replaced.
///
/// When it was not, the copy keeps the source's token, and that is
/// safe too: the agent answers for the worktree of the hook's argument
/// and honours no token of another worktree, and no token that is not
/// `hr1` (architecture, section 7.5). The replacement removes the
/// dependence on that rule alone.
pub fn write_fork_index(
    source_index: &[u8],
    dest: &Path,
    fork: WorktreeId,
) -> Result<bool, WorktreeError> {
    let index = Index::parse(source_index).map_err(index_error)?;
    let token_at = index
        .extensions()
        .find(|extension| extension.signature == hr_index::EXT_FSMONITOR)
        .map(|extension| extension.offset + hr_index::Fsmonitor::TOKEN_OFFSET);
    let patchable = index.checksum() == Checksum::Skipped
        && index.fsmonitor().is_some_and(|fsmonitor| Token::parse(fsmonitor.token).is_ok());
    let mut bytes = source_index.to_vec();
    let mut replaced = false;
    if let (true, Some(at)) = (patchable, token_at)
        && let Some(place) = bytes.get_mut(at..at + Token::LEN)
    {
        place.copy_from_slice(&Token::never_current(fork).encode());
        replaced = true;
    }
    write_index_file(dest, &bytes)?;
    Ok(replaced)
}

/// Decode one of git's variable-length integers (`decode_varint` in
/// git's `varint.c`): the value and the bytes it took.
fn decode_varint(data: &[u8]) -> Option<(usize, usize)> {
    let mut bytes = data.iter();
    let mut byte = *bytes.next()?;
    let mut value = usize::from(byte & 0x7f);
    let mut used = 1;
    while byte & 0x80 != 0 {
        byte = *bytes.next()?;
        value = value.checked_add(1)?.checked_mul(128)?.checked_add(usize::from(byte & 0x7f))?;
        used += 1;
    }
    Some((value, used))
}

/// Where the work tree path lies in an index's untracked cache: the
/// offset in the file and the path's length. `None` when the index has
/// no untracked cache.
fn untracked_location(index: &Index<'_>) -> Result<Option<(usize, usize)>, WorktreeError> {
    let mut found = index.extensions().filter(|extension| extension.signature == EXT_UNTRACKED);
    let Some(extension) = found.next() else { return Ok(None) };
    if found.next().is_some() {
        return Err(index_error("the index has two untracked caches"));
    }
    let malformed =
        || index_error("the untracked cache's identity is not `Location <path>, system <name>`");
    let (ident_len, varint_len) = decode_varint(extension.data).ok_or_else(malformed)?;
    let ident = extension.data.get(varint_len..varint_len + ident_len).ok_or_else(malformed)?;
    let rest = ident.strip_prefix(IDENT_LOCATION).ok_or_else(malformed)?;
    let system = rest
        .windows(IDENT_SYSTEM.len())
        .rposition(|window| window == IDENT_SYSTEM)
        .ok_or_else(malformed)?;
    Ok(Some((extension.offset + varint_len + IDENT_LOCATION.len(), system)))
}

/// The header of a template file.
struct Header {
    key: TemplateKey,
    index_len: u64,
    token_offset: u64,
    slot_offset: u64,
    slot_len: u32,
    flags: u32,
    index_checksum: u64,
}

impl Header {
    fn encode(&self) -> Vec<u8> {
        let mut out = vec![0u8; TEMPLATE_HEADER_LEN as usize];
        out[..HEADER_LEN].copy_from_slice(&TEMPLATE_FILE.header(TEMPLATE_HEADER_LEN));
        out[32..52].copy_from_slice(self.key.commit.as_bytes());
        out[52..56].copy_from_slice(&self.key.view.contract.to_le_bytes());
        out[56..60].copy_from_slice(&self.key.view.uid.to_le_bytes());
        out[60..64].copy_from_slice(&self.key.view.gid.to_le_bytes());
        out[64..72].copy_from_slice(&self.key.env.to_le_bytes());
        out[72..80].copy_from_slice(&self.index_len.to_le_bytes());
        out[80..88].copy_from_slice(&self.token_offset.to_le_bytes());
        out[88..96].copy_from_slice(&self.slot_offset.to_le_bytes());
        out[96..100].copy_from_slice(&self.slot_len.to_le_bytes());
        out[100..104].copy_from_slice(&self.flags.to_le_bytes());
        out[104..112].copy_from_slice(&self.index_checksum.to_le_bytes());
        let sum = checksum64(&out[HEADER_LEN..HEADER_FIELDS_END]);
        out[112..120].copy_from_slice(&sum.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<Header, DurableError> {
        let damaged = |what: &'static str| DurableError::Damaged { kind: TEMPLATE_FILE.name, what };
        let header_len = TEMPLATE_FILE.check(bytes)?;
        if header_len != TEMPLATE_HEADER_LEN as usize {
            return Err(damaged("header length"));
        }
        let u32_at = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let u64_at = |at: usize| u64::from(u32_at(at)) | (u64::from(u32_at(at + 4)) << 32);
        if u64_at(112) != checksum64(&bytes[HEADER_LEN..HEADER_FIELDS_END]) {
            return Err(damaged("header fields checksum"));
        }
        if bytes[120..header_len].iter().any(|byte| *byte != 0) {
            return Err(damaged("header padding"));
        }
        let mut commit = [0u8; 20];
        commit.copy_from_slice(&bytes[32..52]);
        let header = Header {
            key: TemplateKey {
                view: View { contract: u32_at(52), uid: u32_at(56), gid: u32_at(60) },
                commit: Oid::from_bytes(commit),
                env: u64_at(64),
            },
            index_len: u64_at(72),
            token_offset: u64_at(80),
            slot_offset: u64_at(88),
            slot_len: u32_at(96),
            flags: u32_at(100),
            index_checksum: u64_at(104),
        };
        if header.flags & !FLAG_UNTRACKED != 0 {
            return Err(damaged("unknown flag"));
        }
        let fits = |offset: u64, len: u64| {
            offset.checked_add(len).is_some_and(|end| end <= header.index_len)
        };
        if !fits(header.token_offset, Token::LEN as u64)
            || !fits(header.slot_offset, u64::from(header.slot_len))
            || (header.flags & FLAG_UNTRACKED != 0) != (header.slot_offset != 0)
        {
            return Err(damaged("patch offsets"));
        }
        Ok(header)
    }
}

/// An open template. The index bytes stay in the file, and so in the
/// page cache that every delivery reads; the process keeps only where
/// the two patches go.
#[derive(Debug)]
pub struct Template {
    key: TemplateKey,
    path: PathBuf,
    index_len: u64,
    has_untracked_cache: bool,
    token_offset: u64,
    slot_offset: u64,
    slot_len: u32,
    /// When it was last delivered or opened, on the cache's own count.
    used: AtomicU64,
}

impl Template {
    fn from_header(header: &Header, path: &Path) -> Template {
        Template {
            key: header.key,
            path: path.to_path_buf(),
            index_len: header.index_len,
            has_untracked_cache: header.flags & FLAG_UNTRACKED != 0,
            token_offset: header.token_offset,
            slot_offset: header.slot_offset,
            slot_len: header.slot_len,
            used: AtomicU64::new(0),
        }
    }

    /// Which template this is.
    #[must_use]
    pub fn key(&self) -> TemplateKey {
        self.key
    }

    /// The template file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Size of the index it delivers.
    #[must_use]
    pub fn index_len(&self) -> u64 {
        self.index_len
    }

    /// Whether it carries an untracked cache.
    #[must_use]
    pub fn has_untracked_cache(&self) -> bool {
        self.has_untracked_cache
    }

    /// Deliver the index to `dest` (a new worktree's `index` file): copy
    /// the index bytes, then overwrite the slot path in the untracked
    /// cache and the worktree id in the token. Both overwrites keep the
    /// length; a slot path of another length is an error, never a
    /// rewrite. No sync. 0.9 ms at 100k entries (git-index-contract
    /// summary). Returns the bytes written.
    pub fn deliver(
        &self,
        dest: &Path,
        slot_path: &Path,
        worktree: WorktreeId,
    ) -> Result<u64, WorktreeError> {
        let slot = slot_path.as_os_str().as_bytes();
        if self.has_untracked_cache && slot.len() != self.slot_len as usize {
            return Err(index_error(format!(
                "slot path {} has {} bytes, the template was baked at one of {}",
                slot_path.display(),
                slot.len(),
                self.slot_len
            )));
        }
        let mut source = File::open(&self.path).map_err(io_error("open", &self.path))?;
        source
            .seek(SeekFrom::Start(u64::from(TEMPLATE_HEADER_LEN)))
            .map_err(io_error("seek in", &self.path))?;
        let mut out = File::create(dest).map_err(io_error("create", dest))?;
        // On Linux this is one copy inside the kernel.
        let copied = std::io::copy(&mut (&mut source).take(self.index_len), &mut out)
            .map_err(io_error("copy the template to", dest))?;
        if copied != self.index_len {
            return Err(DurableError::Damaged {
                kind: TEMPLATE_FILE.name,
                what: "shorter than its header says",
            }
            .into());
        }
        out.write_all_at(
            &worktree.to_text(),
            self.token_offset + Token::WORKTREE_RANGE.start as u64,
        )
        .map_err(io_error("patch the token of", dest))?;
        if self.has_untracked_cache {
            out.write_all_at(slot, self.slot_offset)
                .map_err(io_error("patch the slot path of", dest))?;
        }
        Ok(copied)
    }
}

/// The templates of a node.
#[derive(Debug)]
pub struct TemplateCache {
    root: PathBuf,
    keep: u32,
    /// Templates opened and verified by this process. Last in the
    /// agent's lock order.
    open: Mutex<HashMap<TemplateKey, Arc<Template>>>,
    /// Counts uses, for the retention order.
    uses: AtomicU64,
}

impl TemplateCache {
    /// The cache below `<node>/templates`, keeping `keep` templates of
    /// commits that are not live.
    #[must_use]
    pub fn new(root: &Path, keep: u32) -> TemplateCache {
        TemplateCache {
            root: root.to_path_buf(),
            keep,
            open: Mutex::new(HashMap::new()),
            uses: AtomicU64::new(0),
        }
    }

    /// The path of a template file.
    #[must_use]
    pub fn path(&self, key: &TemplateKey) -> PathBuf {
        self.root.join(key.view.to_string()).join(key.file_name())
    }

    /// How many templates of commits that are not live are kept.
    #[must_use]
    pub fn keep(&self) -> u32 {
        self.keep
    }

    fn opened(&self) -> std::sync::MutexGuard<'_, HashMap<TemplateKey, Arc<Template>>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn touch(&self, template: &Template) {
        template.used.store(self.uses.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    /// Read and verify a template file. `Ok(None)`: absent. A damaged
    /// file is an error.
    fn load(&self, key: &TemplateKey) -> Result<Option<Template>, WorktreeError> {
        let path = self.path(key);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error("read", &path)(error)),
        };
        let damaged = |what: &'static str| DurableError::Damaged { kind: TEMPLATE_FILE.name, what };
        let header = Header::decode(&bytes)?;
        let index = &bytes[TEMPLATE_HEADER_LEN as usize..];
        if header.key != *key {
            return Err(damaged("names another commit, view or environment").into());
        }
        if index.len() as u64 != header.index_len || checksum64(index) != header.index_checksum {
            return Err(damaged("index checksum").into());
        }
        Ok(Some(Template::from_header(&header, &path)))
    }

    /// The template for a key, if present and intact. The first open of a
    /// file verifies it; later calls are a map lookup.
    ///
    /// A damaged template is deleted and reported as absent: it is a
    /// derived artifact, and the caller writes a native index and bakes
    /// again.
    pub fn get(&self, key: &TemplateKey) -> Result<Option<Arc<Template>>, WorktreeError> {
        if let Some(template) = self.opened().get(key) {
            self.touch(template);
            return Ok(Some(Arc::clone(template)));
        }
        // Read outside the lock: 8 MB at 100k entries.
        let template = match self.load(key) {
            Ok(Some(template)) => Arc::new(template),
            Ok(None) => return Ok(None),
            Err(WorktreeError::Durable(
                DurableError::Damaged { .. }
                | DurableError::Magic { .. }
                | DurableError::Version { .. },
            )) => {
                let path = self.path(key);
                std::fs::remove_file(&path).map_err(io_error("remove the damaged", &path))?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        self.touch(&template);
        let mut open = self.opened();
        Ok(Some(Arc::clone(open.entry(*key).or_insert(template))))
    }

    /// Publish a baked index as a template. `baked_slot_path` is the
    /// path the untracked cache was baked at (the template slot); the
    /// function finds it and the token in `index` and refuses an index in
    /// which either is absent or ambiguous.
    ///
    /// With `None` the index must have no untracked cache: the template
    /// then delivers a native index, and git builds the cache on the
    /// first status.
    pub fn store(
        &self,
        key: &TemplateKey,
        index: &[u8],
        baked_slot_path: Option<&Path>,
    ) -> Result<Arc<Template>, WorktreeError> {
        let parsed = Index::parse(index).map_err(index_error)?;
        let fsmonitor = parsed
            .fsmonitor()
            .ok_or_else(|| index_error("the index has no fsmonitor extension"))?;
        Token::parse(fsmonitor.token)
            .map_err(|error| index_error(format!("the index's fsmonitor token: {error}")))?;
        if !fsmonitor.all_valid() {
            return Err(index_error("the index does not vouch for every entry"));
        }
        if parsed.checksum() != Checksum::Skipped {
            return Err(index_error("the index has a checksum, which a patch would break"));
        }
        let token_offset = parsed
            .extensions()
            .find(|extension| extension.signature == hr_index::EXT_FSMONITOR)
            .map(|extension| extension.offset + hr_index::Fsmonitor::TOKEN_OFFSET)
            .ok_or_else(|| index_error("the index has no fsmonitor extension"))?;
        let (slot_offset, slot_len, flags) = match (untracked_location(&parsed)?, baked_slot_path) {
            (Some((offset, len)), Some(baked)) => {
                let baked = baked.as_os_str().as_bytes();
                if index.get(offset..offset + len) != Some(baked) {
                    return Err(index_error(format!(
                        "the untracked cache was not baked at {}",
                        String::from_utf8_lossy(baked)
                    )));
                }
                (offset, len, FLAG_UNTRACKED)
            }
            (None, None) => (0, 0, 0),
            (Some(_), None) => {
                return Err(index_error(
                    "the index has an untracked cache and no slot path was given",
                ));
            }
            (None, Some(_)) => return Err(index_error("the index has no untracked cache")),
        };
        let header = Header {
            key: *key,
            index_len: index.len() as u64,
            token_offset: token_offset as u64,
            slot_offset: slot_offset as u64,
            slot_len: u32::try_from(slot_len).map_err(index_error)?,
            flags,
            index_checksum: checksum64(index),
        };
        let path = self.path(key);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io_error("create", parent))?;
        }
        let mut bytes = header.encode();
        bytes.extend_from_slice(index);
        durable::write_atomic(&path, &bytes, Durability::FileAndDirectory)?;
        let template = Arc::new(Template::from_header(&header, &path));
        self.touch(&template);
        self.opened().insert(*key, Arc::clone(&template));
        Ok(template)
    }

    /// Delete templates beyond the retention rule. `live` are the live
    /// commits of the node. Returns the number of files deleted.
    ///
    /// Kept: every template of a live commit, and the `keep` most
    /// recently used others. "Used" is a delivery or an open by this
    /// process; a template this process never opened ranks by its file's
    /// modification time, below every one it did.
    pub fn prune(&self, live: &[Oid]) -> Result<u64, WorktreeError> {
        let views = match std::fs::read_dir(&self.root) {
            Ok(views) => views,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(io_error("list", &self.root)(error)),
        };
        // (used in this process, file time, key, path), for templates of
        // commits that are not live.
        let mut others = Vec::new();
        for view_dir in views.flatten() {
            let Some(view) = view_dir.file_name().to_str().and_then(|name| name.parse().ok())
            else {
                continue;
            };
            let Ok(files) = std::fs::read_dir(view_dir.path()) else { continue };
            for file in files.flatten() {
                let name = file.file_name();
                let Some(key) =
                    name.to_str().and_then(|name| TemplateKey::from_file_name(view, name))
                else {
                    continue;
                };
                if live.contains(&key.commit) {
                    continue;
                }
                let used = self
                    .opened()
                    .get(&key)
                    .map_or(0, |template| template.used.load(Ordering::Relaxed));
                let modified = file.metadata().and_then(|meta| meta.modified()).ok();
                others.push((used, modified, key, file.path()));
            }
        }
        others.sort_by_key(|other| std::cmp::Reverse((other.0, other.1)));
        let mut deleted = 0;
        for (_, _, key, path) in others.into_iter().skip(self.keep as usize) {
            self.opened().remove(&key);
            match std::fs::remove_file(&path) {
                Ok(()) => deleted += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error("remove", &path)(error)),
            }
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_name_files_and_follow_the_environment() {
        let env = TemplateEnv {
            git_version: "git version 2.53.0".into(),
            slot_root: "/hr/wt".into(),
            info_exclude: 1,
            excludes_file: 0,
            uname: "Linux".into(),
        };
        let other = TemplateEnv { slot_root: "/tmp/hyperrepo/wt".into(), ..env.clone() };
        assert_ne!(env.key(), other.key());
        assert_eq!(env.key(), env.clone().key());
        let key = TemplateKey {
            view: View { contract: 1, uid: 1000, gid: 1000 },
            commit: Oid::from_bytes([0xee; 20]),
            env: 0xabc,
        };
        let cache = TemplateCache::new(Path::new("/var/lib/hyperrepo/templates"), 64);
        assert_eq!(
            cache.path(&key),
            Path::new("/var/lib/hyperrepo/templates/v1-1000-1000")
                .join(format!("{}.0000000000000abc.tpl", "ee".repeat(20)))
        );
        assert_eq!(cache.keep(), 64);
    }
}
