//! # Cookie object slab (slot index + generation)
//!
//! Background: io_uring SQEs correlate completions through
//! `user_data: u64`. nginx stores raw object pointers in
//! `epoll_data`; in Rust an *index table plus generation counter*
//! replaces raw pointers:
//!
//! - cookie low 32 bits = slot index, high 32 bits = generation
//! - recycling a slot bumps its generation, so stale cookies (old
//!   generation) fail validation automatically — preventing a stale
//!   CQE from hitting a newly allocated object after index reuse
//!   (the same class of problem nginx avoids via its event machinery)
//!
//! ngx-event uses this slab to map in-flight operations
//! (accept/read/write/timeout) to task objects.
//!
//! ```
//! use ngx_core::slab::Slab;
//!
//! let mut slab = Slab::new();
//! let c1 = slab.insert(String::from("conn-1"));
//! let c2 = slab.insert(String::from("conn-2"));
//! assert_eq!(slab.get(c1).as_deref().map(String::as_str), Some("conn-1"));
//!
//! slab.remove(c1);
//! assert!(slab.get(c1).is_none(), "removed cookie is invalid");
//!
//! // Reusing the slot bumps the generation — the old cookie stays dead
//! let c3 = slab.insert(String::from("conn-3")); // reuses c1's slot
//! assert!(slab.get(c1).is_none(), "stale generation never matches");
//! assert_eq!(slab.get(c3).as_deref().map(String::as_str), Some("conn-3"));
//! let _ = c2;
//! ```

use std::sync::Arc;

/// Cookie layout: low 32 bits = slot index, high 32 bits = generation.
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

/// Object slot table with generation validation.
///
/// Single-threaded use only (event-loop model); no internal locking.
#[derive(Debug)]
pub struct Slab<T> {
    entries: Vec<Entry<T>>,
    /// Free-index stack (LRU-agnostic; slot reuse only)
    free: Vec<u32>,
}

// manual Default: avoid derive attaching a Default bound on T
impl<T> Default for Slab<T> {
    fn default() -> Self {
        Slab {
            entries: Vec::new(),
            free: Vec::new(),
        }
    }
}

impl<T> Slab<T> {
    /// Create an empty slab.
    pub fn new() -> Self {
        Self::default()
    }

    /// Store an object and return its cookie. Reusing a freed slot
    /// bumps the slot generation (see the module docs).
    pub fn insert(&mut self, value: T) -> Cookie {
        let index = match self.free.pop() {
            Some(i) => {
                // slot reuse: generation +1 (the u32 wraparound risk of invalidating all old cookies — see the note below)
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

    /// Look up an object snapshot (`Arc` clone) by cookie.
    ///
    /// Returns `None` for invalid cookies (out of range, removed, or
    /// generation mismatch).
    pub fn get(&self, cookie: Cookie) -> Option<Arc<T>> {
        let idx = cookie_index(cookie) as usize;
        let entry = self.entries.get(idx)?;
        if entry.generation != cookie_generation(cookie) {
            return None;
        }
        entry.value.clone()
    }

    /// Remove the object behind a cookie; returns it if present and
    /// the generation matches. The slot becomes reusable.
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

    /// Remove every object satisfying `pred` (bulk-cleanup semantics
    /// mirroring `ngx_close_idle_connections`). Returns the number of
    /// removals.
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

    /// Collect the cookies of the live objects matching `pred`
    /// (non-destructive — the read-only scanning sibling of
    /// [`Slab::remove_if`]; used by the periodic h2 idle sweep to find
    /// the candidate conns before closing them).
    pub fn scan_cookies_if(&self, pred: impl Fn(&T) -> bool) -> Vec<Cookie> {
        let mut out = Vec::new();
        for (idx, e) in self.entries.iter().enumerate() {
            if let Some(v) = &e.value {
                if pred(v) {
                    out.push(make_cookie(idx as u32, e.generation));
                }
            }
        }
        out
    }

    /// Count live objects satisfying `pred` (non-destructive scan —
    /// the read-only counterpart of [`Slab::remove_if`]; used by
    /// least_conn's per-peer live-connection counting).
    pub fn count_if(&self, mut pred: impl FnMut(&T) -> bool) -> usize {
        self.entries
            .iter()
            .filter(|e| match &e.value {
                Some(v) => pred(v),
                None => false,
            })
            .count()
    }

    /// Number of live objects (diagnostics/tests).
    pub fn len(&self) -> usize {
        self.entries.iter().filter(|e| e.value.is_some()).count()
    }

    /// Whether no live objects remain.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// generation wraparound note: the u32 generation wraps after 2^32 slot reuses; in theory a stale cookie
// could collide. In the event loop a CQE lives far shorter than 2^32 allocations — unreachable in practice;
// revisit if multi-ring or high-frequency allocation is ever introduced.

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

        // slot reuse: the new object's generation is +1 and the old cookie must be invalidated
        let c_new = slab.insert(200);
        assert_ne!(c_new, c1, "复用槽位后 cookie 世代应不同");
        assert!(slab.get(c1).is_none(), "陈旧 cookie 不应命中新对象");
        assert_eq!(slab.get(c_new).map(|v| *v), Some(200));
    }

    #[test]
    fn invalid_cookies() {
        let mut slab: Slab<i32> = Slab::new();
        assert!(slab.get(0).is_none()); // any cookie is invalid on an empty slab
        assert!(slab.remove(make_cookie(999, 0)).is_none());
    }

    #[test]
    fn out_of_bounds_index() {
        let mut slab: Slab<i32> = Slab::new();
        let c = slab.insert(1);
        // tampered index part → out-of-bounds/generation mismatch → None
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
        // re-allocate after removing everything — slot reuse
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
        // no hit → 0; removed slots become reusable
        assert_eq!(slab.remove_if(|&v| v > 100), 0);
        let c_new = slab.insert(42);
        assert_ne!(c_new, cs[0]);
    }

    #[test]
    fn scan_cookies_if_collects_live_matches() {
        let mut slab: Slab<i32> = Slab::new();
        let cs: Vec<_> = (0..6).map(|i| slab.insert(i)).collect();
        slab.remove(cs[0]);
        // live odd values only — removed slots are skipped
        let found = slab.scan_cookies_if(|&v| v % 2 == 1);
        assert_eq!(found, vec![cs[1], cs[3], cs[5]]);
        // scanned cookies resolve through get (generation-valid)
        for (i, &c) in found.iter().enumerate() {
            assert_eq!(slab.get(c).map(|v| *v), Some(1 + 2 * i as i32));
        }
        // no match → empty; scan is non-destructive
        assert!(slab.scan_cookies_if(|&v| v > 100).is_empty());
        assert_eq!(slab.len(), 5);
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
