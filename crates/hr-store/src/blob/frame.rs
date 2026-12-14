//! The frame: one blob as stored, with a self-describing header
//! (FORMAT.md, "Frame").
//!
//! A frame is the unit of everything the blob store does: it is what a
//! segment holds, what a server sends for a batch read, and what a node
//! appends as received. The header names the id, so a frame can be checked
//! against its content address by anyone who holds it, and the checksum
//! covers header and stored bytes together, so a frame read at the wrong
//! offset never passes for another.

use std::cell::RefCell;

use hr_core::{ContentId, MAX_ENTRY_SIZE, Oid, Sha256};
use zstd_safe::{CCtx, DCtx};

use crate::error::{FrameError, ObjectId, StoreError};
use crate::hash::{ContentHasher, check_content};
use crate::table::{checksum, checksum2, u32_at, u64_at};

/// Bytes of the frame header.
pub(crate) const FRAME_HEADER_LEN: usize = 64;
/// First bytes of every frame header.
const FRAME_MAGIC: &[u8; 4] = b"HRFR";
/// Flag: the stored bytes are one zstd frame. Clear: they are the content.
pub(crate) const FLAG_ZSTD: u8 = 1;
/// Flag: the stored bytes are a chunk table followed by chunks, each a
/// zstd frame or raw bytes of its own (FORMAT.md, "Chunked frame"). Never
/// set together with [`FLAG_ZSTD`].
pub(crate) const FLAG_CHUNKED: u8 = 2;

/// Content longer than this is stored chunked, in chunks of this many
/// bytes of content. A ranged read then decodes only the chunks it
/// touches: a FUSE READ asks for at most 128 KiB (1 MiB with a raised
/// page limit), so it costs one or two chunks whatever the file's size,
/// where one frame per blob made every READ decode the whole blob.
///
/// It is also the most content a reader accepts in one piece: a frame
/// that is not chunked, or one chunk of a chunked frame. No writer makes
/// a longer piece, and a reader that took one would decode it whole on
/// every read and reserve its stated length.
pub(crate) const CHUNK_LEN: usize = 256 << 10;
/// The smallest chunk length a reader accepts. The largest is
/// [`CHUNK_LEN`]. Only tests write chunks shorter than [`CHUNK_LEN`].
const MIN_CHUNK_LEN: u64 = 4 << 10;
/// Bytes at the start of a chunk table: the chunk length and 4 reserved.
const CHUNK_TABLE_HEADER_LEN: usize = 8;
/// Bytes of one chunk table entry: end offset and checksum.
const CHUNK_ENTRY_LEN: usize = 16;
/// Bit of a chunk's end offset that says its stored bytes are a zstd
/// frame. Clear: they are the chunk's content.
const CHUNK_ZSTD: u64 = 1 << 63;
/// Id kinds.
const KIND_BLOB: u8 = 0;
const KIND_LFS: u8 = 1;

/// Offsets inside the frame header.
const AT_KIND: usize = 4;
const AT_FLAGS: usize = 5;
const AT_ID: usize = 8;
const AT_STORED_LEN: usize = 40;
const AT_REAL_LEN: usize = 48;
const AT_CHECKSUM: usize = 56;

/// The zstd level of every frame the store compresses. Level 3 is the
/// measured choice of the store-formats spike: 208 MB for the tree against
/// 194 MB at level 9, at about four times the compression speed.
const ZSTD_LEVEL: i32 = 3;

/// Content up to this many bytes is stored raw without trying: a zstd
/// frame adds at least 9 bytes of framing, and decoding it costs a call
/// that a copy does not.
const RAW_UP_TO: usize = 64;

/// Bytes of an index key: the id padded to 32 bytes, then the id kind.
pub(crate) const KEY_LEN: usize = 33;

/// The key a blob is indexed under: its id, zero-padded to 32 bytes, then
/// its kind. Sorting by these bytes spreads keys evenly over the fanout
/// whatever the kind.
pub(crate) type Key = [u8; KEY_LEN];

/// The index key of `id`.
pub(crate) fn key_of(id: &ContentId) -> Key {
    let mut key = [0u8; KEY_LEN];
    match id {
        ContentId::Blob(oid) => {
            key[..Oid::LEN].copy_from_slice(oid.as_bytes());
            key[32] = KIND_BLOB;
        }
        ContentId::Lfs(sha256) => {
            key[..Sha256::LEN].copy_from_slice(sha256.as_bytes());
            key[32] = KIND_LFS;
        }
    }
    key
}

/// The id a key encodes, or `None` for an unknown kind or a git oid whose
/// padding is not zero.
pub(crate) fn id_of(key: &Key) -> Option<ContentId> {
    match key[32] {
        KIND_BLOB if key[Oid::LEN..32] == [0; 12] => {
            Some(ContentId::Blob(Oid::from_bytes(*key.first_chunk()?)))
        }
        KIND_LFS => Some(ContentId::Lfs(Sha256::from_bytes(*key.first_chunk()?))),
        _ => None,
    }
}

/// Builds the header of a frame with `stored_len` stored bytes for
/// content of `real_len` bytes. `covered` is the part of the stored bytes
/// the frame checksum covers: all of them, or the chunk table of a
/// chunked frame.
fn encode_header(
    key: &Key,
    flags: u8,
    stored_len: usize,
    real_len: u64,
    covered: &[u8],
) -> [u8; FRAME_HEADER_LEN] {
    let mut header = [0u8; FRAME_HEADER_LEN];
    header[..4].copy_from_slice(FRAME_MAGIC);
    header[AT_KIND] = key[32];
    header[AT_FLAGS] = flags;
    header[AT_ID..AT_ID + 32].copy_from_slice(&key[..32]);
    header[AT_STORED_LEN..AT_REAL_LEN].copy_from_slice(&(stored_len as u64).to_le_bytes());
    header[AT_REAL_LEN..AT_CHECKSUM].copy_from_slice(&real_len.to_le_bytes());
    let sum = checksum2(&header[..AT_CHECKSUM], covered);
    header[AT_CHECKSUM..].copy_from_slice(&sum.to_le_bytes());
    header
}

/// One chunk of a chunked frame.
#[derive(Debug, Clone, Copy)]
struct Chunk<'a> {
    /// The chunk as stored: a zstd frame, or the content itself.
    stored: &'a [u8],
    zstd: bool,
    /// Bytes of content the chunk holds.
    content_len: usize,
    /// The checksum the table states for `stored`.
    checksum: u64,
}

/// The chunk table of a chunked frame, with its structure checked: the
/// counts fit, the chunks tile the chunk area in order, and a raw chunk
/// is as long as its content. Checksums are not part of the structure.
#[derive(Debug, Clone, Copy)]
struct Chunks<'a> {
    chunk_len: u64,
    real_len: u64,
    /// The table: its 8-byte header and the entries.
    table: &'a [u8],
    /// The chunks, back to back.
    area: &'a [u8],
}

impl<'a> Chunks<'a> {
    fn parse(stored: &'a [u8], real_len: u64) -> Result<Chunks<'a>, FrameError> {
        let chunk_len = u32_at(stored, 0).map(u64::from).ok_or(FrameError::Length)?;
        if !(MIN_CHUNK_LEN..=CHUNK_LEN as u64).contains(&chunk_len)
            || stored.get(4..CHUNK_TABLE_HEADER_LEN) != Some(&[0; 4])
            || real_len == 0
        {
            return Err(FrameError::Encoding);
        }
        let table_len = usize::try_from(real_len.div_ceil(chunk_len))
            .ok()
            .and_then(|count| count.checked_mul(CHUNK_ENTRY_LEN))
            .and_then(|entries| entries.checked_add(CHUNK_TABLE_HEADER_LEN))
            .ok_or(FrameError::Length)?;
        let (table, area) = stored.split_at_checked(table_len).ok_or(FrameError::Length)?;
        let chunks = Chunks { chunk_len, real_len, table, area };
        let mut at = 0usize;
        for index in 0..chunks.count() {
            let chunk = chunks.chunk_from(index, at).ok_or(FrameError::Encoding)?;
            at += chunk.stored.len();
        }
        if at != area.len() {
            return Err(FrameError::Encoding);
        }
        Ok(chunks)
    }

    fn count(&self) -> usize {
        (self.table.len() - CHUNK_TABLE_HEADER_LEN) / CHUNK_ENTRY_LEN
    }

    /// The end offset field of entry `index`, flag bit included.
    fn end_field(&self, index: usize) -> Option<u64> {
        u64_at(self.table, CHUNK_TABLE_HEADER_LEN + index.checked_mul(CHUNK_ENTRY_LEN)?)
    }

    /// Bytes of content chunk `index` holds: the chunk length, or what is
    /// left of the content for the last chunk.
    fn content_len(&self, index: usize) -> Option<usize> {
        let before = (index as u64).checked_mul(self.chunk_len)?;
        usize::try_from(self.real_len.checked_sub(before)?.min(self.chunk_len)).ok()
    }

    /// Chunk `index`, given where it starts in the chunk area. `None` if
    /// the entry does not describe a chunk that fits.
    fn chunk_from(&self, index: usize, start: usize) -> Option<Chunk<'a>> {
        let field = self.end_field(index)?;
        let end = usize::try_from(field & !CHUNK_ZSTD).ok()?;
        let zstd = field & CHUNK_ZSTD != 0;
        let stored = self.area.get(start..end)?;
        let content_len = self.content_len(index)?;
        // A raw chunk is its content; a zstd frame is never empty.
        if content_len == 0 || if zstd { stored.is_empty() } else { stored.len() != content_len } {
            return None;
        }
        let checksum = u64_at(self.table, CHUNK_TABLE_HEADER_LEN + index * CHUNK_ENTRY_LEN + 8)?;
        Some(Chunk { stored, zstd, content_len, checksum })
    }

    /// Chunk `index`. The structure was checked by `parse`, so a `None`
    /// here means the bytes changed since.
    fn chunk(&self, index: usize) -> Option<Chunk<'a>> {
        let start = match index.checked_sub(1) {
            Some(previous) => usize::try_from(self.end_field(previous)? & !CHUNK_ZSTD).ok()?,
            None => 0,
        };
        self.chunk_from(index, start)
    }
}

impl Chunk<'_> {
    /// Checks the chunk's stored bytes against the table's checksum.
    fn check(&self) -> Result<(), FrameError> {
        if checksum(self.stored) == self.checksum { Ok(()) } else { Err(FrameError::Checksum) }
    }

    /// Decodes the chunk into `out`, which must be exactly as long as the
    /// chunk's content. Checks the checksum first.
    fn decode(&self, decoder: &mut Decoder, out: &mut [u8]) -> Result<(), FrameError> {
        self.check()?;
        if out.len() != self.content_len {
            return Err(FrameError::Encoding);
        }
        if !self.zstd {
            out.copy_from_slice(self.stored);
            return Ok(());
        }
        // zstd must agree with the table before it writes anything.
        if !matches!(
            zstd_safe::get_frame_content_size(self.stored),
            Ok(Some(len)) if len == self.content_len as u64
        ) || zstd_safe::find_frame_compressed_size(self.stored) != Ok(self.stored.len())
        {
            return Err(FrameError::Encoding);
        }
        if decoder.ctx.decompress(out, self.stored) == Ok(self.content_len) {
            Ok(())
        } else {
            Err(FrameError::Encoding)
        }
    }
}

/// A zero-copy view of one frame: header and stored bytes.
///
/// A `Frame` has passed its checksum. It has not been decoded: whether the
/// content hashes to the id is checked by [`Frame::verify_content`], which
/// every path that takes frames from outside the store runs.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    bytes: &'a [u8],
    id: ContentId,
    flags: u8,
    real_len: u64,
    /// The chunk table of a chunked frame, parsed once when the frame was
    /// viewed. `None` for a frame that is not chunked.
    chunks: Option<Chunks<'a>>,
}

impl<'a> Frame<'a> {
    /// Views the frame at the start of `bytes` and returns it with the
    /// bytes after it. Use this to split a stream of concatenated frames.
    /// Every byte of the frame is checked against a checksum.
    pub fn split_first(bytes: &'a [u8]) -> Result<(Frame<'a>, &'a [u8]), FrameError> {
        Frame::view(bytes, true)
    }

    /// [`Frame::split_first`], with the choice of leaving the chunks of a
    /// chunked frame unchecked: a read then checks only the chunks it
    /// decodes, so its cost follows the range and not the blob. The
    /// header and the chunk table are always checked, and for a frame
    /// that is not chunked that is all of it.
    pub(crate) fn view(
        bytes: &'a [u8],
        check_chunks: bool,
    ) -> Result<(Frame<'a>, &'a [u8]), FrameError> {
        let Some(header) = bytes.first_chunk::<FRAME_HEADER_LEN>() else {
            return Err(FrameError::Length);
        };
        if header[..4] != FRAME_MAGIC[..] {
            return Err(FrameError::Magic);
        }
        let flags = header[AT_FLAGS];
        if flags & !(FLAG_ZSTD | FLAG_CHUNKED) != 0
            || flags == FLAG_ZSTD | FLAG_CHUNKED
            || header[6..8] != [0; 2]
        {
            return Err(FrameError::Header);
        }
        let mut key = [0u8; KEY_LEN];
        key[..32].copy_from_slice(&header[AT_ID..AT_ID + 32]);
        key[32] = header[AT_KIND];
        let id = id_of(&key).ok_or(FrameError::Header)?;
        let (Some(stored_len), Some(real_len)) =
            (u64_at(header, AT_STORED_LEN), u64_at(header, AT_REAL_LEN))
        else {
            return Err(FrameError::Length);
        };
        // A piece of content longer than a chunk is always chunked: a
        // longer frame in one piece is one no writer makes.
        if real_len > MAX_ENTRY_SIZE
            || (flags == 0 && stored_len != real_len)
            || (flags & FLAG_CHUNKED == 0 && real_len > CHUNK_LEN as u64)
        {
            return Err(FrameError::Encoding);
        }
        let len = usize::try_from(stored_len)
            .ok()
            .and_then(|stored| stored.checked_add(FRAME_HEADER_LEN))
            .ok_or(FrameError::Length)?;
        let Some((frame, rest)) = bytes.split_at_checked(len) else {
            return Err(FrameError::Length);
        };
        let stored = &frame[FRAME_HEADER_LEN..];
        // What the frame checksum covers: every stored byte, or for a
        // chunked frame the chunk table, which holds a checksum per chunk.
        let chunks =
            if flags & FLAG_CHUNKED == 0 { None } else { Some(Chunks::parse(stored, real_len)?) };
        let covered = chunks.map_or(stored, |chunks| chunks.table);
        if u64_at(header, AT_CHECKSUM) != Some(checksum2(&header[..AT_CHECKSUM], covered)) {
            return Err(FrameError::Checksum);
        }
        if let (Some(chunks), true) = (chunks, check_chunks) {
            for index in 0..chunks.count() {
                chunks.chunk(index).ok_or(FrameError::Encoding)?.check()?;
            }
        }
        Ok((Frame { bytes: frame, id, flags, real_len, chunks }, rest))
    }

    /// Views `bytes` as exactly one frame.
    pub fn parse(bytes: &'a [u8]) -> Result<Frame<'a>, FrameError> {
        match Frame::split_first(bytes)? {
            (frame, []) => Ok(frame),
            _ => Err(FrameError::Length),
        }
    }

    /// The id the frame claims for its content.
    #[must_use]
    pub fn id(&self) -> ContentId {
        self.id
    }

    /// Length of the content in bytes.
    #[must_use]
    pub fn real_len(&self) -> u64 {
        self.real_len
    }

    /// Length of the stored bytes: the compressed size, or the content
    /// size for a raw frame.
    pub(crate) fn stored_len(&self) -> u64 {
        self.stored().len() as u64
    }

    /// True if the stored bytes are one zstd frame.
    fn is_compressed(&self) -> bool {
        self.flags & FLAG_ZSTD != 0
    }

    /// True if the stored bytes are a chunk table and chunks: content
    /// longer than 256 KiB, which a ranged read decodes piece by piece.
    fn is_chunked(&self) -> bool {
        self.flags & FLAG_CHUNKED != 0
    }

    /// The chunk table of a chunked frame, as it was parsed and checked
    /// when the frame was viewed.
    fn chunk_table(&self) -> Result<Chunks<'a>, FrameError> {
        self.chunks.ok_or(FrameError::Encoding)
    }

    pub(crate) fn flags(&self) -> u8 {
        self.flags
    }

    /// The whole frame, header included: what a segment holds and what
    /// goes on the wire.
    #[must_use]
    pub fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The stored bytes, without the header.
    fn stored(&self) -> &'a [u8] {
        // `split_first` made `bytes` at least a header long.
        self.bytes.get(FRAME_HEADER_LEN..).unwrap_or_default()
    }

    /// True if the zstd frame header in `stored` declares exactly the
    /// content length this frame's header does.
    fn declares_real_len(&self, stored: &[u8]) -> bool {
        matches!(zstd_safe::get_frame_content_size(stored), Ok(Some(len)) if len == self.real_len)
    }

    /// Decodes the one zstd frame of a frame that is not chunked into the
    /// thread's buffer and returns the content. Such a frame holds at
    /// most 256 KiB of content, so the buffer stays that small.
    fn decode_aside<'d>(&self, decoder: &'d mut Decoder) -> Result<&'d [u8], FrameError> {
        let stored = self.stored();
        // Checked before any memory is reserved: zstd must agree with the
        // header first.
        if !self.declares_real_len(stored)
            || zstd_safe::find_frame_compressed_size(stored) != Ok(stored.len())
        {
            return Err(FrameError::Encoding);
        }
        let too_large = FrameError::TooLarge { len: self.real_len };
        let len = usize::try_from(self.real_len).map_err(|_| too_large)?;
        let Decoder { ctx, buffer } = decoder;
        buffer.clear();
        buffer.try_reserve(len).map_err(|_| too_large)?;
        if ctx.decompress(buffer, stored) != Ok(len) {
            return Err(FrameError::Encoding);
        }
        Ok(buffer)
    }

    /// Decodes the content into `out`, replacing what it held. The bytes
    /// go from the frame straight into `out`: no intermediate buffer, and
    /// no allocation when `out` already has the capacity.
    pub fn decode_into(&self, out: &mut Vec<u8>) -> Result<(), FrameError> {
        let too_large = FrameError::TooLarge { len: self.real_len };
        let len = usize::try_from(self.real_len).map_err(|_| too_large)?;
        let stored = self.stored();
        out.clear();
        if self.is_chunked() {
            // Checked before any memory is reserved: a frame from outside
            // may declare any length, and its table must agree first.
            let chunks = self.chunk_table()?;
            out.try_reserve_exact(len).map_err(|_| too_large)?;
            out.resize(len, 0);
            let filled = self.read_chunks(&chunks, 0, out);
            if filled != Ok(len) {
                out.clear();
                return Err(filled.err().unwrap_or(FrameError::Encoding));
            }
            return Ok(());
        }
        if !self.is_compressed() {
            out.try_reserve_exact(len).map_err(|_| too_large)?;
            out.extend_from_slice(stored);
            return Ok(());
        }
        // Checked before any memory is reserved: a frame from outside may
        // declare any length, and zstd must agree with the header first.
        if !self.declares_real_len(stored)
            || zstd_safe::find_frame_compressed_size(stored) != Ok(stored.len())
        {
            return Err(FrameError::Encoding);
        }
        out.try_reserve_exact(len).map_err(|_| too_large)?;
        let written = DECODER.with_borrow_mut(|decoder| decoder.ctx.decompress(out, stored));
        if written != Ok(len) {
            out.clear();
            return Err(FrameError::Encoding);
        }
        Ok(())
    }

    /// Reads content from byte `offset` on into `out` and returns how many
    /// bytes it wrote: `out.len()`, or fewer when the content ends first
    /// (0 at or past its end). Nothing is allocated.
    ///
    /// For a chunked frame only the chunks the range touches are checked
    /// and decoded, each straight into `out` when it lies inside the
    /// range. A frame that is not chunked holds at most 256 KiB of
    /// content; it is decoded whole, into `out` when the range is the
    /// whole content and into the thread's buffer otherwise.
    pub fn read_range(&self, offset: u64, out: &mut [u8]) -> Result<usize, FrameError> {
        let Some(left) = self.real_len.checked_sub(offset).filter(|&left| left > 0) else {
            return Ok(0);
        };
        let want = usize::try_from(left).map_or(out.len(), |left| left.min(out.len()));
        let out = &mut out[..want];
        let stored = self.stored();
        if self.is_chunked() {
            return self.read_chunks(&self.chunk_table()?, offset, out);
        }
        // `offset` is below the content length, which fits the stored
        // bytes of a frame that is in memory.
        let start = usize::try_from(offset).map_err(|_| FrameError::Encoding)?;
        if !self.is_compressed() {
            out.copy_from_slice(stored.get(start..start + want).ok_or(FrameError::Encoding)?);
            return Ok(want);
        }
        if !self.declares_real_len(stored)
            || zstd_safe::find_frame_compressed_size(stored) != Ok(stored.len())
        {
            return Err(FrameError::Encoding);
        }
        let too_large = FrameError::TooLarge { len: self.real_len };
        let len = usize::try_from(self.real_len).map_err(|_| too_large)?;
        DECODER.with_borrow_mut(|decoder| {
            if start == 0 && want == len {
                return match decoder.ctx.decompress(out, stored) {
                    Ok(written) if written == len => Ok(want),
                    _ => Err(FrameError::Encoding),
                };
            }
            let content = self.decode_aside(decoder)?;
            out.copy_from_slice(content.get(start..start + want).ok_or(FrameError::Encoding)?);
            Ok(want)
        })
    }

    /// Fills `out` with the content from `offset` on, chunk by chunk. The
    /// caller made `out` no longer than what the content has left.
    fn read_chunks(
        &self,
        chunks: &Chunks<'_>,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, FrameError> {
        let mut index =
            usize::try_from(offset / chunks.chunk_len).map_err(|_| FrameError::Encoding)?;
        // Where the range starts inside its first chunk.
        let mut skip =
            usize::try_from(offset % chunks.chunk_len).map_err(|_| FrameError::Encoding)?;
        let mut filled = 0usize;
        DECODER.with_borrow_mut(|decoder| {
            while filled < out.len() {
                let chunk = chunks.chunk(index).ok_or(FrameError::Encoding)?;
                let take = (chunk.content_len - skip).min(out.len() - filled);
                let target = &mut out[filled..filled + take];
                if take == chunk.content_len {
                    chunk.decode(decoder, target)?;
                } else if !chunk.zstd {
                    chunk.check()?;
                    target.copy_from_slice(&chunk.stored[skip..skip + take]);
                } else {
                    // Part of a compressed chunk: decode it aside. The
                    // buffer is taken out so that the chunk can borrow
                    // the decoder while it fills it.
                    let mut buffer = std::mem::take(&mut decoder.buffer);
                    buffer.resize(chunk.content_len, 0);
                    let decoded = chunk.decode(decoder, &mut buffer);
                    if decoded.is_ok() {
                        target.copy_from_slice(&buffer[skip..skip + take]);
                    }
                    decoder.buffer = buffer;
                    decoded?;
                }
                filled += take;
                skip = 0;
                index += 1;
            }
            Ok(filled)
        })
    }

    /// Decodes the content and checks that it hashes to the frame's id:
    /// SHA-1 of a git blob, or SHA-256 for LFS content. Decodes one piece
    /// of at most 256 KiB at a time into the thread's buffer, so content
    /// of any size is checked in that much memory.
    pub fn verify_content(&self) -> Result<(), FrameError> {
        let mut hasher = ContentHasher::new(&self.id, self.real_len);
        let stored = self.stored();
        if self.is_chunked() {
            let chunks = self.chunk_table()?;
            DECODER.with_borrow_mut(|decoder| {
                let mut buffer = std::mem::take(&mut decoder.buffer);
                let mut result = Ok(());
                for index in 0..chunks.count() {
                    let Some(chunk) = chunks.chunk(index) else {
                        result = Err(FrameError::Encoding);
                        break;
                    };
                    buffer.resize(chunk.content_len, 0);
                    result = chunk.decode(decoder, &mut buffer);
                    if result.is_err() {
                        break;
                    }
                    hasher.update(&buffer);
                }
                decoder.buffer = buffer;
                result
            })?;
        } else if self.is_compressed() {
            DECODER.with_borrow_mut(|decoder| {
                self.decode_aside(decoder).map(|content| hasher.update(content))
            })?;
        } else {
            hasher.update(stored);
        }
        let actual = hasher.finish();
        if actual == self.id { Ok(()) } else { Err(FrameError::Hash { actual: actual.into() }) }
    }
}

/// The zstd decoder of one thread, with the buffer a piece is decoded
/// into when it cannot go straight to the caller: at most 256 KiB.
struct Decoder {
    ctx: DCtx<'static>,
    buffer: Vec<u8>,
}

thread_local! {
    /// A zstd decoding context is about 100 kB and costs an allocation to
    /// make; every thread that reads blobs keeps one.
    static DECODER: RefCell<Decoder> =
        RefCell::new(Decoder { ctx: DCtx::create(), buffer: Vec::new() });
}

/// Turns content into frames. Owns the zstd context and the buffer the
/// compressed bytes land in, so a batch allocates them once.
pub(crate) struct FrameEncoder {
    ctx: CCtx<'static>,
    compressed: Vec<u8>,
    /// One compressed chunk, on its way into `compressed`.
    chunk: Vec<u8>,
    /// Content longer than this is chunked, in chunks of this length.
    chunk_len: usize,
}

impl std::fmt::Debug for FrameEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameEncoder").finish_non_exhaustive()
    }
}

impl FrameEncoder {
    pub(crate) fn new() -> FrameEncoder {
        FrameEncoder::with_chunk_len(CHUNK_LEN)
    }

    /// An encoder that chunks at another length: tests use the smallest
    /// a reader accepts, so that a few kilobytes exercise many chunks.
    pub(crate) fn with_chunk_len(chunk_len: usize) -> FrameEncoder {
        FrameEncoder { ctx: CCtx::create(), compressed: Vec::new(), chunk: Vec::new(), chunk_len }
    }

    fn compress_error(code: zstd_safe::ErrorCode) -> StoreError {
        StoreError::Zstd { op: "compress", detail: zstd_safe::get_error_name(code) }
    }

    /// The chunked form: a table, then every chunk as its own zstd frame,
    /// or raw where zstd does not make it smaller.
    fn encode_chunked<'a>(
        &'a mut self,
        key: &Key,
        content: &[u8],
    ) -> Result<([u8; FRAME_HEADER_LEN], &'a [u8]), StoreError> {
        let count = content.len().div_ceil(self.chunk_len);
        let table_len = CHUNK_TABLE_HEADER_LEN + count * CHUNK_ENTRY_LEN;
        self.compressed.clear();
        self.compressed.resize(table_len, 0);
        // The chunk length is at most 256 KiB (see `with_chunk_len` callers).
        let chunk_len = u32::try_from(self.chunk_len).unwrap_or(u32::MAX);
        self.compressed[..4].copy_from_slice(&chunk_len.to_le_bytes());
        for (index, piece) in content.chunks(self.chunk_len).enumerate() {
            self.chunk.clear();
            self.chunk.reserve(zstd_safe::compress_bound(piece.len()));
            let size = self
                .ctx
                .compress(&mut self.chunk, piece, ZSTD_LEVEL)
                .map_err(Self::compress_error)?;
            let (bytes, flag) =
                if size < piece.len() { (&self.chunk[..], CHUNK_ZSTD) } else { (piece, 0) };
            self.compressed.extend_from_slice(bytes);
            let end = (self.compressed.len() - table_len) as u64 | flag;
            let entry = CHUNK_TABLE_HEADER_LEN + index * CHUNK_ENTRY_LEN;
            self.compressed[entry..entry + 8].copy_from_slice(&end.to_le_bytes());
            self.compressed[entry + 8..entry + 16].copy_from_slice(&checksum(bytes).to_le_bytes());
        }
        let header = encode_header(
            key,
            FLAG_CHUNKED,
            self.compressed.len(),
            content.len() as u64,
            &self.compressed[..table_len],
        );
        Ok((header, &self.compressed))
    }

    /// Encodes `content` as the frame of `id`: returns the header and the
    /// bytes to store after it, which are the zstd frame if that is
    /// smaller than the content and the content itself otherwise.
    ///
    /// Does not hash: the caller has checked that `content` is `id`.
    pub(crate) fn encode<'a>(
        &'a mut self,
        id: &ContentId,
        content: &'a [u8],
    ) -> Result<([u8; FRAME_HEADER_LEN], &'a [u8]), StoreError> {
        let key = key_of(id);
        if content.len() > self.chunk_len {
            return self.encode_chunked(&key, content);
        }
        let real_len = content.len() as u64;
        let mut stored = content;
        let mut flags = 0;
        if content.len() > RAW_UP_TO {
            self.compressed.clear();
            self.compressed.reserve(zstd_safe::compress_bound(content.len()));
            let size = self
                .ctx
                .compress(&mut self.compressed, content, ZSTD_LEVEL)
                .map_err(Self::compress_error)?;
            if size < content.len() {
                stored = &self.compressed;
                flags = FLAG_ZSTD;
            }
        }
        Ok((encode_header(&key, flags, stored.len(), real_len, stored), stored))
    }
}

/// One blob as a frame, made from content that was checked against its
/// id. The only way to make one is [`BlobEncoder::encode`], so holding an
/// `EncodedBlob` is the proof that [`BlobBatch::add_encoded`] relies on to
/// store the frame without decoding and hashing it a second time.
///
/// [`BlobBatch::add_encoded`]: crate::BlobBatch::add_encoded
#[derive(Debug, Clone)]
pub struct EncodedBlob {
    id: ContentId,
    flags: u8,
    real_len: u64,
    /// Header and stored bytes: exactly what [`Frame::as_bytes`] returns.
    bytes: Vec<u8>,
}

impl EncodedBlob {
    /// The id of the content.
    #[must_use]
    pub fn id(&self) -> ContentId {
        self.id
    }

    /// Length of the content in bytes.
    #[must_use]
    pub fn real_len(&self) -> u64 {
        self.real_len
    }

    /// The frame: header and stored bytes.
    #[must_use]
    pub fn frame(&self) -> Frame<'_> {
        // The encoder wrote the table, so it parses; should it not, the
        // frame has no table and every read of it fails.
        let chunks = (self.flags & FLAG_CHUNKED != 0)
            .then(|| {
                let stored = self.bytes.get(FRAME_HEADER_LEN..).unwrap_or_default();
                Chunks::parse(stored, self.real_len).ok()
            })
            .flatten();
        Frame {
            bytes: &self.bytes,
            id: self.id,
            flags: self.flags,
            real_len: self.real_len,
            chunks,
        }
    }
}

/// Hashes and compresses blobs away from the store's single writer.
///
/// A batch insert spends nearly all its time hashing and compressing, and
/// neither needs the store. An ingest gives each of its threads one
/// encoder and hands the results to the thread that owns the batch, which
/// then only appends bytes. The encoder owns a zstd context and a buffer,
/// so a thread allocates them once.
#[derive(Debug)]
pub struct BlobEncoder {
    encoder: FrameEncoder,
}

impl Default for BlobEncoder {
    fn default() -> BlobEncoder {
        BlobEncoder::new()
    }
}

impl BlobEncoder {
    /// An encoder with its own compression context.
    #[must_use]
    pub fn new() -> BlobEncoder {
        BlobEncoder { encoder: FrameEncoder::new() }
    }

    /// Checks that `content` hashes to `id`, as a git blob for a blob id
    /// and with SHA-256 for an LFS id ([`StoreError::HashMismatch`]
    /// otherwise), and encodes it exactly as [`BlobBatch::add`] would.
    ///
    /// [`BlobBatch::add`]: crate::BlobBatch::add
    pub fn encode(&mut self, id: &ContentId, content: &[u8]) -> Result<EncodedBlob, StoreError> {
        check_content(id, content).map_err(|actual| hash_mismatch(id, actual))?;
        let (header, stored) = self.encoder.encode(id, content)?;
        let mut bytes = Vec::with_capacity(FRAME_HEADER_LEN + stored.len());
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(stored);
        Ok(EncodedBlob { id: *id, flags: header[AT_FLAGS], real_len: content.len() as u64, bytes })
    }
}

/// Maps a failed content check of offered content to the store's error.
pub(crate) fn hash_mismatch(expected: &ContentId, actual: ObjectId) -> StoreError {
    StoreError::HashMismatch { expected: (*expected).into(), actual }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::content_id_of;

    fn blob_id(content: &[u8]) -> ContentId {
        content_id_of(&ContentId::Blob(Oid::ZERO), content)
    }

    fn frame_bytes(id: &ContentId, content: &[u8]) -> Vec<u8> {
        let mut encoder = FrameEncoder::new();
        let (header, stored) = encoder.encode(id, content).unwrap();
        [&header[..], stored].concat()
    }

    fn compressible(len: usize) -> Vec<u8> {
        (0..len).map(|i| b"hyperrepo "[i % 10]).collect()
    }

    #[test]
    fn round_trips_raw_and_compressed_content() {
        let mut out = vec![1, 2, 3];
        for content in [Vec::new(), b"tiny".to_vec(), compressible(65), compressible(100_000)] {
            let id = blob_id(&content);
            let bytes = frame_bytes(&id, &content);
            let frame = Frame::parse(&bytes).unwrap();
            assert_eq!(frame.id(), id);
            assert_eq!(frame.real_len(), content.len() as u64);
            assert_eq!(frame.is_compressed(), content.len() > RAW_UP_TO);
            assert_eq!(frame.stored_len(), (bytes.len() - FRAME_HEADER_LEN) as u64);
            assert_eq!(frame.as_bytes(), &bytes[..]);
            frame.decode_into(&mut out).unwrap();
            assert_eq!(out, content);
            frame.verify_content().unwrap();
        }
    }

    #[test]
    fn incompressible_content_is_stored_raw() {
        // A fixed pseudo-random sequence: zstd cannot shrink it.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let content: Vec<u8> = (0..4096)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect();
        let bytes = frame_bytes(&blob_id(&content), &content);
        let frame = Frame::parse(&bytes).unwrap();
        assert!(!frame.is_compressed());
        assert_eq!(frame.stored(), &content[..]);
    }

    #[test]
    fn lfs_content_is_addressed_by_sha256() {
        let content = compressible(500);
        let id = content_id_of(&ContentId::Lfs(Sha256::ZERO), &content);
        let bytes = frame_bytes(&id, &content);
        let frame = Frame::parse(&bytes).unwrap();
        assert!(matches!(frame.id(), ContentId::Lfs(_)));
        frame.verify_content().unwrap();
        // The same bytes under the blob id of the same content are another
        // frame, and under a wrong id they fail the content check.
        let wrong = ContentId::Lfs(Sha256::from_bytes([1; 32]));
        let bad = frame_bytes(&wrong, &content);
        assert_eq!(
            Frame::parse(&bad).unwrap().verify_content(),
            Err(FrameError::Hash { actual: id.into() })
        );
    }

    #[test]
    fn frames_split_out_of_a_stream() {
        let a = frame_bytes(&blob_id(b"a"), b"a");
        let b = frame_bytes(&blob_id(&compressible(300)), &compressible(300));
        let stream = [&a[..], &b[..]].concat();
        let (first, rest) = Frame::split_first(&stream).unwrap();
        assert_eq!(first.as_bytes(), &a[..]);
        let (second, rest) = Frame::split_first(rest).unwrap();
        assert_eq!(second.as_bytes(), &b[..]);
        assert!(rest.is_empty());
        assert_eq!(Frame::split_first(rest).unwrap_err(), FrameError::Length);
        assert_eq!(Frame::parse(&stream).unwrap_err(), FrameError::Length);
    }

    #[test]
    fn every_single_bit_flip_and_truncation_is_detected() {
        for content in [b"raw content".to_vec(), compressible(400)] {
            let good = frame_bytes(&blob_id(&content), &content);
            for at in 0..good.len() {
                for bit in 0..8 {
                    let mut bad = good.clone();
                    bad[at] ^= 1 << bit;
                    assert!(Frame::parse(&bad).is_err(), "flip at byte {at} bit {bit}");
                }
            }
            for len in 0..good.len() {
                assert!(Frame::parse(&good[..len]).is_err(), "truncated to {len}");
            }
        }
    }

    #[test]
    fn a_frame_that_lies_about_its_content_is_refused_by_the_content_check() {
        // A well-formed frame (valid checksum) whose zstd payload decodes
        // to other bytes than the id names, to another length than the
        // header declares, or not at all.
        let content = compressible(1000);
        let id = blob_id(&content);
        let mut encoder = FrameEncoder::new();
        let (_, stored) = encoder.encode(&id, &content).unwrap();
        let stored = stored.to_vec();
        let key = key_of(&id);
        let forge = |stored: &[u8], real_len: u64| {
            [&encode_header(&key, FLAG_ZSTD, stored.len(), real_len, stored)[..], stored].concat()
        };

        let other = encoder.encode(&id, &compressible(1001)).unwrap().1.to_vec();
        let wrong_content = forge(&other, 1001);
        assert!(matches!(
            Frame::parse(&wrong_content).unwrap().verify_content(),
            Err(FrameError::Hash { .. })
        ));

        // A frame in one piece that declares more than a chunk holds is
        // refused when it is viewed, before anything is reserved for it
        // (before the repair of 2026-11-22 it was viewed, and refused only
        // by the decode).
        for real_len in [CHUNK_LEN as u64 + 1, 1 << 40] {
            assert_eq!(
                Frame::parse(&forge(&stored, real_len)).unwrap_err(),
                FrameError::Encoding,
                "declares {real_len} bytes in one piece"
            );
        }

        let mut out = Vec::new();
        for (bytes, what) in [
            (forge(&stored, 999), "declares less than it holds"),
            (forge(&stored, 2000), "declares more than it holds"),
            (forge(&stored[..stored.len() - 1], 1000), "truncated payload"),
            (forge(&[&stored[..], &stored[..]].concat(), 1000), "two zstd frames"),
            (forge(b"not zstd at all, not zstd at all", 1000), "not zstd"),
        ] {
            let frame = Frame::parse(&bytes).unwrap();
            assert_eq!(frame.verify_content(), Err(FrameError::Encoding), "{what}");
            assert_eq!(frame.decode_into(&mut out), Err(FrameError::Encoding), "{what}");
            assert!(out.is_empty());
        }
    }

    /// The pieces no writer makes are refused when the frame is viewed:
    /// more than 256 KiB of content in a frame that is not chunked, raw or
    /// zstd, and a chunk length above 256 KiB. Before the repair of
    /// 2026-11-22 all three were taken, and a read of any part of them
    /// decoded the whole piece.
    #[test]
    fn a_piece_longer_than_a_chunk_is_refused() {
        let content = compressible(CHUNK_LEN + 1);
        let id = blob_id(&content);
        let key = key_of(&id);
        let real_len = content.len() as u64;
        let raw =
            [&encode_header(&key, 0, content.len(), real_len, &content)[..], &content[..]].concat();
        assert_eq!(Frame::parse(&raw).unwrap_err(), FrameError::Encoding);

        let mut ctx = CCtx::create();
        let mut packed = Vec::with_capacity(zstd_safe::compress_bound(content.len()));
        ctx.compress(&mut packed, &content, ZSTD_LEVEL).unwrap();
        let zstd =
            [&encode_header(&key, FLAG_ZSTD, packed.len(), real_len, &packed)[..], &packed[..]]
                .concat();
        assert_eq!(Frame::parse(&zstd).unwrap_err(), FrameError::Encoding);
        assert_eq!(Frame::view(&zstd, false).unwrap_err(), FrameError::Encoding);

        // A chunked frame whose chunks hold twice what a chunk may.
        let long = compressible(2 * CHUNK_LEN + 1);
        let long_id = blob_id(&long);
        let mut encoder = FrameEncoder::with_chunk_len(2 * CHUNK_LEN);
        let (header, stored) = encoder.encode(&long_id, &long).unwrap();
        let wide = [&header[..], stored].concat();
        assert_eq!(Frame::parse(&wide).unwrap_err(), FrameError::Encoding);
        assert_eq!(Frame::view(&wide, false).unwrap_err(), FrameError::Encoding);

        // What the writer makes of the same content is a frame.
        Frame::parse(&frame_bytes(&long_id, &long)).unwrap().verify_content().unwrap();
        Frame::parse(&frame_bytes(&id, &content)).unwrap().verify_content().unwrap();
    }

    #[test]
    fn keys_round_trip_and_reject_bad_padding() {
        let blob = ContentId::Blob(Oid::from_bytes([9; 20]));
        let lfs = ContentId::Lfs(Sha256::from_bytes([9; 32]));
        assert_eq!(id_of(&key_of(&blob)), Some(blob));
        assert_eq!(id_of(&key_of(&lfs)), Some(lfs));
        assert_ne!(key_of(&blob), key_of(&lfs));
        let mut padded = key_of(&blob);
        padded[25] = 1;
        assert_eq!(id_of(&padded), None);
        let mut unknown = key_of(&blob);
        unknown[32] = 2;
        assert_eq!(id_of(&unknown), None);
    }

    /// Content that zstd cannot shrink: a xorshift stream.
    fn incompressible(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect()
    }

    /// The smallest chunk length a reader accepts, so that a few
    /// kilobytes of content make several chunks.
    const TEST_CHUNK: usize = 4096;

    fn chunked_frame_bytes(id: &ContentId, content: &[u8]) -> Vec<u8> {
        let mut encoder = FrameEncoder::with_chunk_len(TEST_CHUNK);
        let (header, stored) = encoder.encode(id, content).unwrap();
        [&header[..], stored].concat()
    }

    /// Compressible, incompressible and mixed content, at lengths around
    /// the chunk boundaries.
    fn chunked_cases() -> Vec<Vec<u8>> {
        let mut mixed = compressible(TEST_CHUNK);
        mixed.extend(incompressible(TEST_CHUNK, 7));
        mixed.extend(compressible(100));
        vec![
            compressible(TEST_CHUNK + 1),
            compressible(3 * TEST_CHUNK),
            compressible(3 * TEST_CHUNK + 17),
            incompressible(2 * TEST_CHUNK + 1, 3),
            mixed,
        ]
    }

    #[test]
    fn long_content_is_stored_in_chunks_and_round_trips() {
        // The default encoder chunks above 256 KiB and not at it.
        let at_limit = compressible(CHUNK_LEN);
        let over = compressible(CHUNK_LEN + 1);
        assert!(!Frame::parse(&frame_bytes(&blob_id(&at_limit), &at_limit)).unwrap().is_chunked());
        let bytes = frame_bytes(&blob_id(&over), &over);
        let frame = Frame::parse(&bytes).unwrap();
        assert!(frame.is_chunked() && !frame.is_compressed());
        let mut out = Vec::new();
        frame.decode_into(&mut out).unwrap();
        assert!(out == over);
        frame.verify_content().unwrap();

        for content in chunked_cases() {
            let id = blob_id(&content);
            let bytes = chunked_frame_bytes(&id, &content);
            let frame = Frame::parse(&bytes).unwrap();
            assert!(frame.is_chunked());
            assert_eq!(frame.id(), id);
            assert_eq!(frame.real_len(), content.len() as u64);
            assert_eq!(frame.stored_len(), (bytes.len() - FRAME_HEADER_LEN) as u64);
            let chunks = frame.chunk_table().unwrap();
            assert_eq!(chunks.count(), content.len().div_ceil(TEST_CHUNK));
            frame.decode_into(&mut out).unwrap();
            assert!(out == content);
            frame.verify_content().unwrap();
            // A frame viewed for a read is the same frame.
            let (lazy, rest) = Frame::view(&bytes, false).unwrap();
            assert!(rest.is_empty());
            lazy.decode_into(&mut out).unwrap();
            assert!(out == content);
        }
    }

    #[test]
    fn incompressible_chunks_are_stored_raw() {
        let content = incompressible(2 * TEST_CHUNK + 1, 11);
        let bytes = chunked_frame_bytes(&blob_id(&content), &content);
        let frame = Frame::parse(&bytes).unwrap();
        let chunks = frame.chunk_table().unwrap();
        for index in 0..chunks.count() {
            let chunk = chunks.chunk(index).unwrap();
            assert!(!chunk.zstd);
            assert_eq!(chunk.stored, &content[index * TEST_CHUNK..][..chunk.content_len]);
        }
        // Stored length: the table and the content, nothing else.
        assert_eq!(frame.stored_len(), (8 + 3 * 16 + content.len()) as u64);
    }

    /// Every range of every kind of frame reads exactly the bytes of the
    /// content, and nothing past its end.
    #[test]
    fn ranges_read_exactly_the_content() {
        let mut cases: Vec<(Vec<u8>, Vec<u8>)> = chunked_cases()
            .into_iter()
            .map(|content| (chunked_frame_bytes(&blob_id(&content), &content), content))
            .collect();
        for content in [Vec::new(), b"tiny".to_vec(), compressible(65), compressible(3000)] {
            cases.push((frame_bytes(&blob_id(&content), &content), content));
        }
        let mut state = 0x1234_5678_9abc_def1u64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % (bound as u64 + 1)).unwrap()
        };
        for (bytes, content) in &cases {
            let (frame, _) = Frame::view(bytes, false).unwrap();
            let len = content.len();
            let mut ranges = vec![(0, len), (0, len + 10), (len, 5), (len + 1, 5), (0, 0)];
            for at in [TEST_CHUNK - 1, TEST_CHUNK, TEST_CHUNK + 1, 2 * TEST_CHUNK] {
                ranges.extend([(at, 1), (at, TEST_CHUNK), (at.saturating_sub(7), 14)]);
            }
            for _ in 0..200 {
                ranges.push((next(len + 3), next(len + 3)));
            }
            for (offset, want) in ranges {
                // A canary after the range shows a write past it.
                let mut out = vec![0xa5u8; want + 1];
                let read = frame.read_range(offset as u64, &mut out[..want]).unwrap();
                let expected =
                    content.get(offset..).map_or(&[][..], |rest| &rest[..rest.len().min(want)]);
                assert_eq!(read, expected.len(), "offset {offset}, want {want}, content {len}");
                assert!(out[..read] == *expected, "offset {offset}, want {want}, content {len}");
                assert_eq!(out[want], 0xa5);
            }
            assert_eq!(frame.read_range(u64::MAX, &mut [0u8; 4]), Ok(0));
        }
    }

    #[test]
    fn every_bit_flip_and_truncation_of_a_chunked_frame_is_detected() {
        let mut mixed = compressible(TEST_CHUNK);
        mixed.extend(incompressible(TEST_CHUNK / 2, 5));
        let good = chunked_frame_bytes(&blob_id(&mixed), &mixed);
        for at in 0..good.len() {
            for bit in 0..8 {
                let mut bad = good.clone();
                bad[at] ^= 1 << bit;
                assert!(Frame::parse(&bad).is_err(), "flip at byte {at} bit {bit}");
            }
        }
        for len in 0..good.len() {
            assert!(Frame::parse(&good[..len]).is_err(), "truncated to {len}");
        }
    }

    /// A read checks what it decodes. Damage in a chunk fails every read
    /// that touches the chunk and no other; damage in the header or the
    /// chunk table fails every read.
    #[test]
    fn a_read_checks_the_chunks_it_touches() {
        let content = compressible(3 * TEST_CHUNK + 100);
        let good = chunked_frame_bytes(&blob_id(&content), &content);
        let (frame, _) = Frame::view(&good, false).unwrap();
        let chunks = frame.chunk_table().unwrap();
        // Where chunk 1's stored bytes are in the frame.
        let table_len = 8 + 16 * chunks.count();
        let first_len = chunks.chunk(0).unwrap().stored.len();
        let in_second = FRAME_HEADER_LEN + table_len + first_len + 2;
        let mut bad = good.clone();
        bad[in_second] ^= 0x40;
        assert_eq!(Frame::parse(&bad).unwrap_err(), FrameError::Checksum);
        let (frame, _) = Frame::view(&bad, false).unwrap();
        let mut out = vec![0u8; TEST_CHUNK];
        // Chunks 0, 2 and 3 read; chunk 1 does not.
        assert_eq!(frame.read_range(0, &mut out), Ok(TEST_CHUNK));
        assert!(out == content[..TEST_CHUNK]);
        assert_eq!(frame.read_range(2 * TEST_CHUNK as u64, &mut out), Ok(TEST_CHUNK));
        assert!(out == content[2 * TEST_CHUNK..3 * TEST_CHUNK]);
        assert_eq!(frame.read_range(3 * TEST_CHUNK as u64, &mut out), Ok(100));
        for offset in [TEST_CHUNK, TEST_CHUNK + 5, 2 * TEST_CHUNK - 1, 10] {
            let result = frame.read_range(offset as u64, &mut out);
            if offset == 10 {
                // The range starts in chunk 0 and runs into chunk 1.
                assert_eq!(result, Err(FrameError::Checksum));
            } else {
                assert_eq!(result, Err(FrameError::Checksum), "offset {offset}");
            }
        }
        let mut whole = Vec::new();
        assert_eq!(frame.decode_into(&mut whole), Err(FrameError::Checksum));
        assert!(whole.is_empty());
        assert!(frame.verify_content().is_err());

        // Damage in the table: no view at all.
        let mut bad = good.clone();
        bad[FRAME_HEADER_LEN + 8 + 3] ^= 0x01;
        assert!(Frame::view(&bad, false).is_err());
    }

    /// Tables that are well formed as bytes and wrong as tables, with the
    /// frame checksum recomputed so that only the structure check stands
    /// between them and a reader.
    #[test]
    fn forged_chunk_tables_are_refused() {
        let content = compressible(2 * TEST_CHUNK + 900);
        let id = blob_id(&content);
        let key = key_of(&id);
        let good = chunked_frame_bytes(&id, &content);
        let stored = &good[FRAME_HEADER_LEN..];
        let table_len = 8 + 16 * 3;
        let reforge = |stored: &[u8], real_len: u64, table_len: usize| {
            let table = &stored[..table_len.min(stored.len())];
            [&encode_header(&key, FLAG_CHUNKED, stored.len(), real_len, table)[..], stored].concat()
        };
        assert!(Frame::parse(&reforge(stored, content.len() as u64, table_len)).is_ok());
        let edit = |at: usize, value: &[u8]| {
            let mut bytes = stored.to_vec();
            bytes[at..at + value.len()].copy_from_slice(value);
            bytes
        };
        let end_of = |index: usize| u64_at(stored, 8 + index * 16).unwrap();
        let cases: Vec<(&str, Vec<u8>, u64, usize)> = vec![
            ("chunk length zero", edit(0, &0u32.to_le_bytes()), content.len() as u64, 8),
            (
                "chunk length below the minimum",
                edit(0, &1024u32.to_le_bytes()),
                content.len() as u64,
                8,
            ),
            ("reserved bytes set", edit(4, &[1]), content.len() as u64, table_len),
            ("content length zero", stored.to_vec(), 0, 8),
            ("more content than chunks", stored.to_vec(), 5 * TEST_CHUNK as u64, table_len),
            (
                "first chunk ends after the second",
                edit(8, &end_of(1).to_le_bytes()),
                content.len() as u64,
                table_len,
            ),
            (
                "last chunk ends before the area does",
                edit(8 + 32, &(end_of(2) - 1).to_le_bytes()),
                content.len() as u64,
                table_len,
            ),
            (
                "a chunk flagged raw with a compressed length",
                edit(8, &(end_of(0) & !CHUNK_ZSTD).to_le_bytes()),
                content.len() as u64,
                table_len,
            ),
            (
                "a truncated chunk area",
                stored[..stored.len() - 1].to_vec(),
                content.len() as u64,
                table_len,
            ),
        ];
        for (what, forged, real_len, covered) in cases {
            let bytes = reforge(&forged, real_len, covered);
            assert!(Frame::parse(&bytes).is_err(), "{what}");
            assert!(Frame::view(&bytes, false).is_err(), "{what}");
        }
        // Both encoding flags at once name no encoding.
        let both = [
            &encode_header(
                &key,
                FLAG_ZSTD | FLAG_CHUNKED,
                stored.len(),
                content.len() as u64,
                stored,
            )[..],
            stored,
        ]
        .concat();
        assert_eq!(Frame::parse(&both).unwrap_err(), FrameError::Header);
        // A chunk whose zstd frame decodes to another length than its
        // share of the content passes the structure and fails the decode.
        let mut encoder = FrameEncoder::with_chunk_len(TEST_CHUNK);
        let shorter = compressible(2 * TEST_CHUNK + 899);
        let (_, other) = encoder.encode(&id, &shorter).unwrap();
        let lying = reforge(other, content.len() as u64, table_len);
        let frame = Frame::parse(&lying).unwrap();
        let mut out = Vec::new();
        assert_eq!(frame.decode_into(&mut out), Err(FrameError::Encoding));
        assert_eq!(frame.verify_content(), Err(FrameError::Encoding));
        let mut tail = [0u8; 16];
        assert_eq!(frame.read_range(2 * TEST_CHUNK as u64, &mut tail), Err(FrameError::Encoding));
    }
}
