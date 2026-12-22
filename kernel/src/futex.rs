//! One slot per scheduler context. The caller serializes compare/enqueue,
//! requeue and cancellation under one lock and wakes tasks after unlocking.
use crate::runqueue::ThreadId;
use axon_abi::Koid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key(pub Koid, pub u64);
const BUCKETS: usize = 64;
impl Key {
    fn bucket(self) -> usize {
        (self.0.as_raw() ^ (self.1 >> 2)) as usize % BUCKETS
    }
}
#[derive(Clone, Copy)]
struct Entry {
    id: ThreadId,
    key: Key,
    next: Option<usize>,
}
#[derive(Clone, Copy, Default)]
struct Bucket {
    first: Option<usize>,
    last: Option<usize>,
}
pub struct Queues<const N: usize> {
    buckets: [Bucket; BUCKETS],
    entries: [Option<Entry>; N],
}
impl<const N: usize> Queues<N> {
    pub const EMPTY: Self = Self {
        buckets: [Bucket {
            first: None,
            last: None,
        }; BUCKETS],
        entries: [None; N],
    };
    pub fn contains(&self, id: ThreadId) -> bool {
        self.entries[id.0 as usize % N].is_some_and(|e| e.id == id)
    }
    pub fn enqueue(&mut self, key: Key, id: ThreadId) {
        let i = id.0 as usize % N;
        assert!(self.entries[i].is_none());
        let bucket = &mut self.buckets[key.bucket()];
        if let Some(last) = bucket.last {
            self.entries[last].as_mut().unwrap().next = Some(i);
        } else {
            bucket.first = Some(i);
        }
        bucket.last = Some(i);
        self.entries[i] = Some(Entry {
            id,
            key,
            next: None,
        });
    }
    fn unlink(&mut self, i: usize, prev: Option<usize>) {
        let e = self.entries[i].take().unwrap();
        let bucket = &mut self.buckets[e.key.bucket()];
        if let Some(p) = prev {
            self.entries[p].as_mut().unwrap().next = e.next;
        } else {
            bucket.first = e.next;
        }
        if bucket.last == Some(i) {
            bucket.last = prev;
        }
    }
    pub fn cancel(&mut self, id: ThreadId) -> bool {
        if !self.contains(id) {
            return false;
        }
        let i = id.0 as usize % N;
        let key = self.entries[i].unwrap().key;
        let mut prev = None;
        let mut cur = self.buckets[key.bucket()].first;
        while cur != Some(i) {
            prev = cur;
            cur = self.entries[cur.unwrap()].unwrap().next;
        }
        self.unlink(i, prev);
        true
    }
    /// Detach up to `out.len()` waiters, then move up to `limit` others.
    /// Stop at the original tail even when both keys hash to the same bucket.
    pub fn requeue(
        &mut self,
        src: Key,
        out: &mut [ThreadId],
        dst: Key,
        limit: usize,
    ) -> (usize, usize) {
        let bucket = self.buckets[src.bucket()];
        let mut cur = bucket.first;
        let mut prev = None;
        let (mut woke, mut moved) = (0, 0);
        while let Some(i) = cur {
            let e = self.entries[i].unwrap();
            if e.key != src {
                prev = Some(i);
            } else if woke < out.len() {
                self.unlink(i, prev);
                out[woke] = e.id;
                woke += 1;
            } else if moved < limit && src != dst {
                self.unlink(i, prev);
                self.enqueue(dst, e.id);
                moved += 1;
            } else {
                break;
            }
            if Some(i) == bucket.last {
                break;
            }
            cur = e.next;
        }
        (woke, moved)
    }
}

#[test]
fn collisions_requeue_and_stale_cancel() {
    let mut q = Queues::<8>::EMPTY;
    let a = Key(Koid::from_raw(1).unwrap(), 0);
    let b = Key(a.0, 256);
    let c = Key(Koid::from_raw(65).unwrap(), 0);
    for (i, k) in [a, b, a, c, a, a].into_iter().enumerate() {
        q.enqueue(k, ThreadId(i as u64));
    }
    let mut out = [ThreadId(0); 8];
    assert_eq!(q.requeue(a, &mut out[..1], b, 2), (1, 2));
    assert_eq!(out[0], ThreadId(0));
    q.enqueue(a, ThreadId(8));
    assert!(!q.cancel(ThreadId(0)));
    assert!(q.cancel(ThreadId(2)));
    assert_eq!(q.requeue(b, &mut out, b, 0), (2, 0));
    assert_eq!(&out[..2], &[ThreadId(1), ThreadId(4)]);
    assert_eq!(q.requeue(a, &mut out, a, 0), (2, 0));
    assert_eq!(&out[..2], &[ThreadId(5), ThreadId(8)]);
    assert!(q.cancel(ThreadId(3)));
}
