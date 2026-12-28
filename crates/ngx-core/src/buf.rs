//! 缓冲区与缓冲链。
//!
//! 对照 nginx：
//! - `Buf` ↔ `ngx_buf_t`（src/core/ngx_buf.h）
//! - `Chain` ↔ `ngx_chain_t`（src/core/ngx_chain.h）及 `ngx_chain_add_copy` 等操作
//!
//! 设计决策（见 docs/architecture.md）：数据用 `bytes::Bytes`（零拷贝共享），
//! 链用 `Vec<Buf>`；不复刻 ngx_buf_t 的标志位（C 内存池实现细节）。

use bytes::{BufMut, Bytes};

/// 单段缓冲区，对照 `ngx_buf_t`。
///
/// 不可变字节视图；可写场景使用 [`WritableBuf`]，写完转为 `Buf`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Buf {
    data: Bytes,
}

impl Buf {
    /// 从任意字节源创建（拷贝/共享由 Bytes 决定），
    /// 对照 `ngx_buf_t` 直接挂载已有内存的用法。
    pub fn new(data: impl Into<Bytes>) -> Buf {
        Buf { data: data.into() }
    }

    /// 只读切片视图。
    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }

    /// 共享底层字节（零拷贝），供异步写出的 iovec 场景。
    pub fn as_bytes(&self) -> &Bytes {
        &self.data
    }

    /// 长度，对照 `ngx_buf_t` 的 `last - pos`。
    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// 前 `n` 字节切成独立 Buf，对照 ngx_buf 拆分语义（如分块发送）。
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

/// 可写缓冲段，对照 `ngx_create_temp_buf` + `pos`/`last` 移动语义。
///
/// 用于：读入连接（io_uring READV 的 target）、构造响应体。
/// 写满后 [`into_buf`](WritableBuf::into_buf) 转为只读 [`Buf`] 进入 chain。
#[derive(Debug, Default)]
pub struct WritableBuf {
    vec: Vec<u8>,
    written: usize,
}

impl WritableBuf {
    /// 分配容量 `cap` 字节，对照 `ngx_create_temp_buf(cap)`。
    pub fn with_capacity(cap: usize) -> WritableBuf {
        WritableBuf {
            vec: Vec::with_capacity(cap),
            written: 0,
        }
    }

    /// 已写字节数（`last - pos`）。
    pub fn written(&self) -> usize {
        self.written
    }

    /// 剩余可写空间（`last - pos` 的反面）。
    pub fn spare(&self) -> usize {
        self.vec.capacity() - self.written
    }

    /// 已写数据的只读视图。
    pub fn written_slice(&self) -> &[u8] {
        &self.vec[..self.written]
    }

    /// 未写区域的只读视图（校验/探测用）。
    pub fn spare_slice(&self) -> &[u8] {
        &self.vec[self.written..]
    }

    /// 追加写入，返回实际写入字节数（空间不足时截断），
    /// 对照 read 系统调用返回值语义。
    pub fn write(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.spare());
        self.vec.put_slice(&data[..n]);
        self.written += n;
        n
    }

    /// 已写数据转只读 Buf（容量即长度，无浪费）。
    pub fn into_buf(self) -> Buf {
        let Self { mut vec, written } = self;
        vec.truncate(written);
        vec.shrink_to_fit();
        Buf::new(vec)
    }

    /// 清空重写（对照 buffer 复用；容量保留）。
    /// 须同时清 Vec——write 经 put_slice 追加至 len，仅归零 written
    /// 会让下次写入落在旧数据之后且 written_slice 错位。
    pub fn clear(&mut self) {
        self.vec.clear();
        self.written = 0;
    }
}

/// 缓冲链，对照 `ngx_chain_t` 链表。
///
/// nginx 中 chain 用于：readv 目标段列表、writev 源段列表、filter 输出传递。
/// 本实现用 `Vec<Buf>` 承载，[`slices`](Chain::slices) 可直接构造 iovec。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chain {
    bufs: Vec<Buf>,
}

impl Chain {
    pub fn new() -> Chain {
        Chain::default()
    }

    /// 追加一段，对照 `ngx_chain_add_copy` / `ngx_chain_add_buf`。
    pub fn push(&mut self, buf: Buf) {
        self.bufs.push(buf);
    }

    /// 追加原始字节段（便捷方法）。
    pub fn push_slice(&mut self, data: &[u8]) {
        self.bufs.push(Buf::from(data));
    }

    pub fn len(&self) -> usize {
        self.bufs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bufs.is_empty()
    }

    /// 总字节数（对照累加各 `ngx_buf_t` 的 `last - pos`）。
    pub fn total_len(&self) -> usize {
        self.bufs.iter().map(|b| b.len()).sum()
    }

    /// 各段只读切片，对照 writev 的 iovec 源。
    pub fn slices(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.bufs.iter().map(|b| b.as_slice())
    }

    /// 拼接为单一字节串（测试/简单场景；热路径应直接用 slices 做 writev）。
    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total_len());
        for s in self.slices() {
            out.extend_from_slice(s);
        }
        out
    }

    /// 清空（对照 chain 释放回缓冲池）。
    pub fn clear(&mut self) {
        self.bufs.clear();
    }

    /// 迭代各段。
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

/// 读入用缓冲链：预分配若干 [`WritableBuf`] 段，
/// 对照 nginx 读事件前准备的 temp buf 数组（readv 目标）。
#[derive(Debug, Default)]
pub struct ReadChain {
    segs: Vec<WritableBuf>,
}

impl ReadChain {
    /// 预分配 `n` 段、每段 `cap` 字节的可写缓冲。
    pub fn with_segments(n: usize, cap: usize) -> ReadChain {
        ReadChain {
            segs: (0..n).map(|_| WritableBuf::with_capacity(cap)).collect(),
        }
    }

    /// 各段的可写目标区（对照 readv 的 iovec 数组）。
    pub fn segments_mut(&mut self) -> Vec<&mut [u8]> {
        self.segs
            .iter_mut()
            .map(|s| {
                let cap = s.vec.capacity();
                // SAFETY: 暴露 [written, capacity) 的 spare 区域供调用方写入
                //（readv 目标）。前提：调用方写入后必须调用 commit_read
                // 同步 Vec 的 len，之后才允许再次安全访问该 Vec。
                unsafe {
                    std::slice::from_raw_parts_mut(
                        s.vec.as_mut_ptr().add(s.written),
                        cap - s.written,
                    )
                }
            })
            .collect()
    }

    /// readv 返回后，同步各段已写长度（对照 `ngx_recv` 后更新 buf->last）。
    ///
    /// `nread` 为总读取字节数，按段容量顺序填充。
    pub fn commit_read(&mut self, nread: usize) {
        let mut remaining = nread;
        for seg in &mut self.segs {
            if remaining == 0 {
                break;
            }
            let spare = seg.spare();
            let take = remaining.min(spare);
            // SAFETY: 调用方已通过 segments_mut 暴露的 spare 区域写入数据
            // （范围 [written, capacity) 内的内存已初始化），
            // 将 Vec 的 len 扩展到覆盖已提交区域是安全的。
            unsafe {
                seg.vec.set_len(seg.written + take);
            }
            seg.written += take;
            remaining -= take;
        }
    }

    /// 已完成读取的段转为只读 Buf 链（跳过未写满的段），
    /// 对照 nginx 将读入的 temp buf 挂入 `ngx_chain_t`。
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
        // 越界拆分截断到长度
        let (head2, tail2) = b.split_off(100);
        assert_eq!(head2.as_slice(), b"abcdef");
        assert!(tail2.is_empty());
    }

    #[test]
    fn writable_buf_write_and_convert() {
        let mut wb = WritableBuf::with_capacity(8);
        assert_eq!(wb.write(b"abc"), 3);
        assert_eq!(wb.write(b"defgh"), 5); // 截断到剩余 5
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
        // 模拟 readv 读入：2 段 x 4 字节，读入 6 字节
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
        // From<Vec<u8>> / From<Bytes>（零拷贝路径）
        let v: Buf = vec![1u8, 2, 3].into();
        assert_eq!(v.as_slice(), &[1, 2, 3]);
        let shared = bytes::Bytes::from_static(b"xyz");
        let b: Buf = shared.clone().into();
        // as_bytes 共享底层（同指针——零拷贝契约）
        assert_eq!(b.as_bytes().as_ptr(), shared.as_ptr());
        assert_eq!(b.as_bytes(), &shared);
    }

    #[test]
    fn writable_buf_spare_slice_and_clear() {
        let mut wb = WritableBuf::with_capacity(8);
        assert_eq!(wb.write(b"ab"), 2);
        // spare 区域视图 = [written, capacity)
        assert_eq!(wb.spare_slice(), &[]);
        assert_eq!(wb.spare(), 6);
        // clear 后复用（written 归零——容量保留）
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
        // 读满第一段即止：第二段不提交（remaining==0 提前退出）
        let mut rc = ReadChain::with_segments(3, 4);
        {
            let mut segs = rc.segments_mut();
            segs[0][..4].copy_from_slice(b"abcd");
        }
        rc.commit_read(4);
        let chain = rc.into_chain();
        assert_eq!(chain.len(), 1, "未写段被跳过");
        assert_eq!(chain.to_vec(), b"abcd");

        // 零读入 → 空链（into_chain 过滤 written==0）
        let rc2 = ReadChain::with_segments(2, 4);
        assert!(rc2.into_chain().is_empty());
    }
}
