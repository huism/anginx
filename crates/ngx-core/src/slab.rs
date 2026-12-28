//! Cookie 对象表（slab + generation）。
//!
//! 背景：io_uring 的 SQE 通过 `user_data: u64` 关联完成事件。nginx 在
//! epoll_data 中直存对象指针；Rust 下用"索引表 + 世代号"替代原始指针：
//! - cookie 低 32 位 = 槽位索引，高 32 位 = 世代号
//! - 槽位回收时世代 +1，陈旧 cookie（旧世代）自动失效，
//!   防止"索引复用后旧 CQE 误命中新对象"（对照 nginx 用事件机制规避的同类问题）
//!
//! M2 起由 ngx-event 用于在途操作（accept/read/write/timeout）→ 任务对象映射。

use std::sync::Arc;

/// cookie：低 32 位索引，高 32 位世代。
pub type Cookie = u64;

const INDEX_MASK: u64 = 0xffff_ffff;

fn make_cookie(index: u32, generation: u32) -> Cookie {
    ((generation as u64) << 32) | (index as u64)
}

fn cookie_index(cookie: Cookie) -> u32 {
    (cookie & INDEX_MASK) as u32
}

fn cookie_generation(cookie: Cookie) -> u32 {
    (cookie >> 32) as u32
}

#[derive(Debug)]
struct Entry<T> {
    value: Option<Arc<T>>,
    generation: u32,
}

/// 带世代校验的对象槽表。单线程使用（事件循环模型），无内部锁。
#[derive(Debug)]
pub struct Slab<T> {
    entries: Vec<Entry<T>>,
    /// 空闲索引栈（LRU 无关，仅复用槽位）
    free: Vec<u32>,
}

// 手动 Default：避免 derive 给 T 附加 Default 约束
impl<T> Default for Slab<T> {
    fn default() -> Self {
        Slab {
            entries: Vec::new(),
            free: Vec::new(),
        }
    }
}

impl<T> Slab<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// 存入对象，返回 cookie。
    pub fn insert(&mut self, value: T) -> Cookie {
        let index = match self.free.pop() {
            Some(i) => {
                // 复用槽位：世代 +1（u32 回绕时清空全部旧 cookie 风险见下方注释）
                let e = &mut self.entries[i as usize];
                e.generation = e.generation.wrapping_add(1);
                e.value = Some(Arc::new(value));
                i
            }
            None => {
                self.entries.push(Entry {
                    value: Some(Arc::new(value)),
                    generation: 0,
                });
                (self.entries.len() - 1) as u32
            }
        };
        make_cookie(index, self.entries[index as usize].generation)
    }

    /// 按 cookie 取对象快照（Arc clone）。
    /// 返回 None：cookie 无效（越界/已移除/世代不匹配）。
    pub fn get(&self, cookie: Cookie) -> Option<Arc<T>> {
        let idx = cookie_index(cookie) as usize;
        let entry = self.entries.get(idx)?;
        if entry.generation != cookie_generation(cookie) {
            return None;
        }
        entry.value.clone()
    }

    /// 按 cookie 移除对象。返回被移除对象（若存在且世代匹配）。
    pub fn remove(&mut self, cookie: Cookie) -> Option<Arc<T>> {
        let idx = cookie_index(cookie) as usize;
        let entry = self.entries.get_mut(idx)?;
        if entry.generation != cookie_generation(cookie) {
            return None;
        }
        let value = entry.value.take();
        self.free.push(idx as u32);
        value
    }

    /// 遍历全表移除满足谓词的对象（对照 ngx_close_idle_connections
    /// 的批量清理语义）。返回移除数。
    pub fn remove_if(&mut self, mut pred: impl FnMut(&T) -> bool) -> usize {
        let mut removed = 0;
        for (idx, e) in self.entries.iter_mut().enumerate() {
            if let Some(v) = &e.value {
                if pred(v) {
                    e.value = None;
                    self.free.push(idx as u32);
                    removed += 1;
                }
            }
        }
        removed
    }

    /// 当前存活对象数（诊断/测试）。
    pub fn len(&self) -> usize {
        self.entries.iter().filter(|e| e.value.is_some()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// 世代回绕说明：u32 世代在 2^32 次槽位复用后回绕，理论上陈旧 cookie
// 可能误命中。事件循环中 CQE 生命周期远短于 2^32 次分配，实际不可达；
// M9 性能里程碑若引入多 ring/高频分配再评估。

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_get_remove() {
        let mut slab: Slab<String> = Slab::new();
        let c1 = slab.insert("a".to_string());
        let c2 = slab.insert("b".to_string());

        assert_eq!(slab.get(c1).map(|v| v.to_string()), Some("a".to_string()));
        assert_eq!(slab.len(), 2);

        let removed = slab.remove(c1);
        assert_eq!(removed.map(|v| v.to_string()), Some("a".to_string()));
        assert_eq!(slab.len(), 1);
        assert!(slab.get(c1).is_none(), "移除后旧 cookie 失效");
        assert!(slab.get(c2).is_some());
    }

    #[test]
    fn stale_cookie_after_reuse() {
        let mut slab: Slab<i32> = Slab::new();
        let c1 = slab.insert(100);
        slab.remove(c1);

        // 槽位复用：新对象世代 +1，旧 cookie 必须失效
        let c_new = slab.insert(200);
        assert_ne!(c_new, c1, "复用槽位后 cookie 世代应不同");
        assert!(slab.get(c1).is_none(), "陈旧 cookie 不应命中新对象");
        assert_eq!(slab.get(c_new).map(|v| *v), Some(200));
    }

    #[test]
    fn invalid_cookies() {
        let mut slab: Slab<i32> = Slab::new();
        assert!(slab.get(0).is_none()); // 空表任何 cookie 都无效
        assert!(slab.remove(make_cookie(999, 0)).is_none());
    }

    #[test]
    fn out_of_bounds_index() {
        let mut slab: Slab<i32> = Slab::new();
        let c = slab.insert(1);
        // 篡改索引部分 → 越界/世代不符 → None
        let bogus = make_cookie(9999, cookie_generation(c));
        assert!(slab.get(bogus).is_none());
    }

    #[test]
    fn many_allocations_recycle() {
        let mut slab: Slab<usize> = Slab::new();
        let mut cookies = Vec::new();
        for i in 0..1000 {
            cookies.push(slab.insert(i));
        }
        assert_eq!(slab.len(), 1000);
        for (i, c) in cookies.iter().enumerate() {
            assert_eq!(slab.get(*c).map(|v| *v), Some(i));
        }
        // 全部移除后重分配，槽位复用
        for c in &cookies {
            slab.remove(*c);
        }
        assert!(slab.is_empty());
        let c_new = slab.insert(42);
        assert_eq!(slab.get(c_new).map(|v| *v), Some(42));
    }

    #[test]
    fn remove_if_filters() {
        let mut slab: Slab<i32> = Slab::new();
        let cs: Vec<_> = (0..6).map(|i| slab.insert(i)).collect();
        let n = slab.remove_if(|&v| v % 2 == 0);
        assert_eq!(n, 3);
        assert_eq!(slab.len(), 3);
        assert!(slab.get(cs[0]).is_none(), "移除的 cookie 失效");
        assert!(slab.get(cs[1]).is_some());
        // 无命中 → 0；移除后可复用槽位
        assert_eq!(slab.remove_if(|&v| v > 100), 0);
        let c_new = slab.insert(42);
        assert_ne!(c_new, cs[0]);
    }

    #[test]
    fn arc_shared_access() {
        let mut slab: Slab<String> = Slab::new();
        let c = slab.insert("shared".to_string());
        let v1 = slab.get(c).unwrap();
        let v2 = slab.get(c).unwrap();
        assert!(Arc::ptr_eq(&v1, &v2), "get 应返回同一 Arc");
    }
}
