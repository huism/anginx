//! # Buffers and buffer chains
//!
//! Mirrors nginx `src/core/ngx_buf.h` / `ngx_chain.h`:
//!
//! - [`Buf`] ↔ `ngx_buf_t` — one immutable byte segment
//! - [`Chain`] ↔ `ngx_chain_t` — an ordered list of [`Buf`] segments
//! - [`WritableBuf`] — a writable segment used as a `readv`/read target
//! - [`ReadChain`] — a batch of pre-allocated [`WritableBuf`] segments
//!
//! Design: data is held in [`bytes::Bytes`] (zero-copy sharing) and
//! chains are `Vec<Buf>`. The `ngx_buf_t` flag bits are deliberately
//! not replicated (they are C memory-pool implementation details).
//!
//! ```
//! use ngx_core::buf::{Buf, Chain};
//!
//! let mut chain = Chain::new();
//! chain.push_slice(b"HTTP/1.1 ");
//! chain.push(Buf::from(&b"200 OK"[..]));
//! assert_eq!(chain.total_len(), 15);
//! assert_eq!(chain.to_vec(), b"HTTP/1.1 200 OK");
//! ```

use bytes::{BufMut, Bytes};

/// One immutable byte segment — the counterpart of nginx `ngx_buf_t`.
///
/// For writable scenarios use [`WritableBuf`], then convert with
/// [`WritableBuf::into_buf`].
///
/// ```
/// use ngx_core::buf::Buf;
///
/// let b = Buf::from(&b"hello"[..]);
/// assert_eq!(b.as_slice(), b"hello");
/// assert_eq!(b.len(), 5);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Buf {
    data: Bytes,
}

impl Buf {
    /// Create from any byte source (copy vs. share is decided by
    /// [`Bytes`]). Mirrors mounting existing memory into `ngx_buf_t`.
    ///
    /// ```
    /// use ngx_core::buf::Buf;
    ///
    /// let b = Buf::new(vec![1u8, 2, 3]);
    /// assert_eq!(b.as_slice(), &[1, 2, 3]);
    /// ```
    pub fn new(data: impl Into<Bytes>) -> Buf {
        Buf { data: data.into() }
    }

    /// Read-only slice view of the segment.
    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }

    /// Shared access to the underlying bytes (zero-copy), for iovec
    /// style async write paths.
    pub fn as_bytes(&self) -> &Bytes {
        &self.data
    }

    /// Length in bytes — the counterpart of `ngx_buf_t`'s
    /// `last - pos`.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether the segment holds no bytes.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Split off the first `n` bytes into an independent [`Buf`]
    /// (mirrors ngx_buf splitting, e.g. chunked transmission).
    /// `n` is clamped to the segment length.
    ///
    /// ```
    /// use ngx_core::buf::Buf;
    ///
    /// let b = Buf::from(&b"abcdef"[..]);
    /// let (head, tail) = b.split_off(4);
    /// assert_eq!(head.as_slice(), b"abcd");
    /// assert_eq!(tail.as_slice(), b"ef");
    /// ```
    pub fn split_off(&self, n: usize) -> (Buf, Buf) {
        let n = n.min(self.len());
        let head = self.data.slice(..n);
        let tail = self.data.slice(n..);
        (Buf { data: head }, Buf { data: tail })
    }
}

impl From<&[u8]> for Buf {
    fn from(value: &[u8]) -> Self {
        Buf::new(value.to_vec())
    }
}

impl From<Vec<u8>> for Buf {
    fn from(value: Vec<u8>) -> Self {
        Buf::new(value)
    }
}

impl From<Bytes> for Buf {
    fn from(value: Bytes) -> Self {
        Buf { data: value }
    }
}

/// A writable buffer segment — mirrors `ngx_create_temp_buf` plus the
/// `pos`/`last` advance semantics.
///
/// Used as read targets (io_uring `READV`) and for building response
/// bodies. Once filled, convert with [`into_buf`](Self::into_buf) to
/// obtain a read-only [`Buf`] for a chain.
///
/// ```
/// use ngx_core::buf::WritableBuf;
///
/// let mut wb = WritableBuf::with_capacity(8);
/// assert_eq!(wb.write(b"abc"), 3);
/// assert_eq!(wb.written_slice(), b"abc");
/// let buf = wb.into_buf();
/// assert_eq!(buf.as_slice(), b"abc");
/// ```
#[derive(Debug, Default)]
pub struct WritableBuf {
    vec: Vec<u8>,
    written: usize,
}

impl WritableBuf {
    /// Allocate capacity for `cap` bytes — mirrors
    /// `ngx_create_temp_buf(cap)`.
    pub fn with_capacity(cap: usize) -> WritableBuf {
        WritableBuf {
            vec: Vec::with_capacity(cap),
            written: 0,
        }
    }

    /// Number of bytes written so far (`last - pos`).
    pub fn written(&self) -> usize {
        self.written
    }

    /// Remaining writable space (`capacity - written`).
    pub fn spare(&self) -> usize {
        self.vec.capacity() - self.written
    }

    /// Read-only view of the written data.
    pub fn written_slice(&self) -> &[u8] {
        &self.vec[..self.written]
    }

    /// Read-only view of the unwritten region (inspection/probing).
    pub fn spare_slice(&self) -> &[u8] {
        &self.vec[self.written..]
    }

    /// Append `data`, returning the number of bytes actually written
    /// (truncated when space runs out). Mirrors the return-value
    /// semantics of the `read(2)` syscall.
    ///
    /// ```
    /// use ngx_core::buf::WritableBuf;
    ///
    /// let mut wb = WritableBuf::with_capacity(4);
    /// assert_eq!(wb.write(b"abcdef"), 4); // truncated to spare space
    /// assert_eq!(wb.written_slice(), b"abcd");
    /// ```
    pub fn write(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.spare());
        self.vec.put_slice(&data[..n]);
        self.written += n;
        n
    }

    /// Convert the written data into a read-only [`Buf`] (length
    /// equals capacity — no waste).
    pub fn into_buf(self) -> Buf {
        let Self { mut vec, written } = self;
        vec.truncate(written);
        vec.shrink_to_fit();
        Buf::new(vec)
    }

    /// Reset for reuse (capacity is kept).
    ///
    /// Must clear the underlying `Vec` as well: [`write`](Self::write)
    /// appends via `put_slice` at the `Vec` length, so zeroing only
    /// `written` would place the next write after stale data and
    /// misalign [`written_slice`](Self::written_slice).
    pub fn clear(&mut self) {
        self.vec.clear();
        self.written = 0;
    }
}

/// A buffer chain — the counterpart of nginx `ngx_chain_t`.
///
/// In nginx, chains serve as `readv` target lists, `writev` source
/// lists, and filter output carriers. Here the chain is backed by a
/// `Vec<Buf>`; [`slices`](Self::slices) feeds iovec construction
/// directly.
///
/// ```
/// use ngx_core::buf::{Buf, Chain};
///
/// let chain: Chain = vec![Buf::from(&b"ab"[..]), Buf::from(&b"cd"[..])]
///     .into_iter()
///     .collect();
/// assert_eq!(chain.total_len(), 4);
/// assert_eq!(chain.slices().collect::<Vec<_>>(), vec![&b"ab"[..], &b"cd"[..]]);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chain {
    bufs: Vec<Buf>,
}

impl Chain {
    /// Create an empty chain.
    pub fn new() -> Chain {
        Chain::default()
    }

    /// Append a segment — mirrors `ngx_chain_add_copy` /
    /// `ngx_chain_add_buf`.
    pub fn push(&mut self, buf: Buf) {
        self.bufs.push(buf);
    }

    /// Append raw bytes as a new segment (convenience).
    pub fn push_slice(&mut self, data: &[u8]) {
        self.bufs.push(Buf::from(data));
    }

    /// Number of segments.
    pub fn len(&self) -> usize {
        self.bufs.len()
    }

    /// Whether the chain holds no segments.
    pub fn is_empty(&self) -> bool {
        self.bufs.is_empty()
    }

    /// Total bytes across all segments (sum of each `ngx_buf_t`'s
    /// `last - pos`).
    pub fn total_len(&self) -> usize {
        self.bufs.iter().map(|b| b.len()).sum()
    }

    /// Read-only slices of every segment — the `writev` iovec source.
    pub fn slices(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.bufs.iter().map(|b| b.as_slice())
    }

    /// Concatenate into a single byte vector (tests/simple scenarios;
    /// hot paths should use [`slices`](Self::slices) with `writev`).
    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total_len());
        for s in self.slices() {
            out.extend_from_slice(s);
        }
        out
    }

    /// Drop all segments (mirrors releasing a chain back to the pool).
    pub fn clear(&mut self) {
        self.bufs.clear();
    }

    /// Iterate over the segments.
    pub fn iter(&self) -> std::slice::Iter<'_, Buf> {
        self.bufs.iter()
    }
}

impl FromIterator<Buf> for Chain {
    fn from_iter<I: IntoIterator<Item = Buf>>(iter: I) -> Self {
        Chain {
            bufs: iter.into_iter().collect(),
        }
    }
}

/// Read-side buffer chain: a batch of pre-allocated [`WritableBuf`]
/// segments, mirroring the temp-buf array nginx prepares before a
/// read event (the `readv` targets).
///
/// Usage pattern: [`with_segments`](Self::with_segments) →
/// [`segments_mut`](Self::segments_mut) (fill via the kernel) →
/// [`commit_read`](Self::commit_read) → [`into_chain`](Self::into_chain).
///
/// ```
/// use ngx_core::buf::ReadChain;
///
/// let mut rc = ReadChain::with_segments(2, 4);
/// {
///     let mut segs = rc.segments_mut();
///     segs[0][..4].copy_from_slice(b"abcd");
///     segs[1][..2].copy_from_slice(b"ef");
/// }
/// rc.commit_read(6); // pretend 6 bytes were read
/// let chain = rc.into_chain();
/// assert_eq!(chain.to_vec(), b"abcdef");
/// ```
#[derive(Debug, Default)]
pub struct ReadChain {
    segs: Vec<WritableBuf>,
}

impl ReadChain {
    /// Pre-allocate `n` segments of `cap` writable bytes each.
    pub fn with_segments(n: usize, cap: usize) -> ReadChain {
        ReadChain {
            segs: (0..n).map(|_| WritableBuf::with_capacity(cap)).collect(),
        }
    }

    /// Writable target regions of every segment (the `readv` iovec
    /// array).
    ///
    /// # Safety contract
    ///
    /// The caller must write only within the returned spare region
    /// `[written, capacity)` and then call [`commit_read`](Self::commit_read)
    /// with the total byte count before touching the segments again.
    pub fn segments_mut(&mut self) -> Vec<&mut [u8]> {
        self.segs
            .iter_mut()
            .map(|s| {
                let cap = s.vec.capacity();
                // SAFETY: expose the spare region [written, capacity) for caller writes
                // (the readv target). Precondition: after writing, the caller must call commit_read
                // to sync the Vec len before the Vec may be safely accessed again.
                unsafe {
                    std::slice::from_raw_parts_mut(
                        s.vec.as_mut_ptr().add(s.written),
                        cap - s.written,
                    )
                }
            })
            .collect()
    }

    /// Commit the bytes reported by `readv` (mirrors updating
    /// `buf->last` after `ngx_recv`).
    ///
    /// `nread` is the total byte count; segments are filled in
    /// capacity order. Call after [`segments_mut`](Self::segments_mut)
    /// writes, before any further access.
    pub fn commit_read(&mut self, nread: usize) {
        let mut remaining = nread;
        for seg in &mut self.segs {
            if remaining == 0 {
                break;
            }
            let spare = seg.spare();
            let take = remaining.min(spare);
            // SAFETY: the caller has written data into the spare region exposed via segments_mut
            // (the memory in [written, capacity) is initialized),
            // so extending the Vec len to cover the committed region is safe.
            unsafe {
                seg.vec.set_len(seg.written + take);
            }
            seg.written += take;
            remaining -= take;
        }
    }

    /// Consume the chain, converting segments with written data into
    /// a read-only [`Chain`] (segments without writes are skipped) —
    /// mirrors hanging read temp bufs onto an `ngx_chain_t`.
    pub fn into_chain(self) -> Chain {
        let mut chain = Chain::new();
        for seg in self.segs {
            if seg.written() > 0 {
                chain.push(seg.into_buf());
            }
        }
        chain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buf_basic() {
        let b = Buf::from(&b"hello"[..]);
        assert_eq!(b.as_slice(), b"hello");
        assert_eq!(b.len(), 5);
        assert!(!b.is_empty());
        assert_eq!(Buf::default().len(), 0);
    }

    #[test]
    fn buf_split_off() {
        let b = Buf::from(&b"abcdef"[..]);
        let (head, tail) = b.split_off(4);
        assert_eq!(head.as_slice(), b"abcd");
        assert_eq!(tail.as_slice(), b"ef");
        // out-of-bounds split truncates to length
        let (head2, tail2) = b.split_off(100);
        assert_eq!(head2.as_slice(), b"abcdef");
        assert!(tail2.is_empty());
    }

    #[test]
    fn writable_buf_write_and_convert() {
        let mut wb = WritableBuf::with_capacity(8);
        assert_eq!(wb.write(b"abc"), 3);
        assert_eq!(wb.write(b"defgh"), 5); // truncated to the remaining 5
        assert_eq!(wb.written(), 8);
        assert_eq!(wb.spare(), 0);
        assert_eq!(wb.write(b"x"), 0);
        assert_eq!(wb.written_slice(), b"abcdefgh");

        let buf = wb.into_buf();
        assert_eq!(buf.as_slice(), b"abcdefgh");
    }

    #[test]
    fn chain_ops() {
        let mut c = Chain::new();
        assert!(c.is_empty());
        c.push_slice(b"foo");
        c.push(Buf::from(&b"bar"[..]));
        assert_eq!(c.len(), 2);
        assert_eq!(c.total_len(), 6);
        assert_eq!(c.to_vec(), b"foobar");
        assert_eq!(
            c.slices().collect::<Vec<_>>(),
            vec![&b"foo"[..], &b"bar"[..]]
        );
        c.clear();
        assert!(c.is_empty());
    }

    #[test]
    fn read_chain_flow() {
        // simulate a readv read: 2 segments x 4 bytes, reading 6 bytes
        let mut rc = ReadChain::with_segments(2, 4);
        {
            let mut segs = rc.segments_mut();
            segs[0][..4].copy_from_slice(b"abcd");
            segs[1][..2].copy_from_slice(b"ef");
        }
        rc.commit_read(6);
        let chain = rc.into_chain();
        assert_eq!(chain.to_vec(), b"abcdef");
        assert_eq!(chain.len(), 2);
    }

    #[test]
    fn buf_from_conversions_and_views() {
        // From<Vec<u8>> / From<Bytes> (zero-copy paths)
        let v: Buf = vec![1u8, 2, 3].into();
        assert_eq!(v.as_slice(), &[1, 2, 3]);
        let shared = bytes::Bytes::from_static(b"xyz");
        let b: Buf = shared.clone().into();
        // as_bytes shares the backing store (same pointer — zero-copy contract)
        assert_eq!(b.as_bytes().as_ptr(), shared.as_ptr());
        assert_eq!(b.as_bytes(), &shared);
    }

    #[test]
    fn writable_buf_spare_slice_and_clear() {
        let mut wb = WritableBuf::with_capacity(8);
        assert_eq!(wb.write(b"ab"), 2);
        // spare-region view = [written, capacity)
        assert_eq!(wb.spare_slice(), &[]);
        assert_eq!(wb.spare(), 6);
        // reuse after clear (written reset — capacity retained)
        wb.clear();
        assert_eq!(wb.written(), 0);
        assert_eq!(wb.written_slice(), b"");
        assert_eq!(wb.write(b"cd"), 2);
        assert_eq!(wb.into_buf().as_slice(), b"cd");
    }

    #[test]
    fn chain_iter_and_from_iterator() {
        let c: Chain = [Buf::from(&b"a"[..]), Buf::from(&b"bc"[..])]
            .into_iter()
            .collect();
        assert_eq!(c.len(), 2);
        assert_eq!(c.total_len(), 3);
        let lens: Vec<usize> = c.iter().map(|b| b.len()).collect();
        assert_eq!(lens, vec![1, 2]);
    }

    #[test]
    fn read_chain_partial_and_empty() {
        // stops after filling the first segment: the second segment is not committed (remaining==0 early exit)
        let mut rc = ReadChain::with_segments(3, 4);
        {
            let mut segs = rc.segments_mut();
            segs[0][..4].copy_from_slice(b"abcd");
        }
        rc.commit_read(4);
        let chain = rc.into_chain();
        assert_eq!(chain.len(), 1, "未写段被跳过");
        assert_eq!(chain.to_vec(), b"abcd");

        // zero-length read → empty chain (into_chain filters written==0)
        let rc2 = ReadChain::with_segments(2, 4);
        assert!(rc2.into_chain().is_empty());
    }
}
