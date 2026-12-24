//! Stable, reusable indices with O(1) unlink and traversal of live entries only.
//! Payload IDs prevent an old registration from unlinking a reused index. All
//! callers supply globally unique Koids and serialize mutations externally.
use alloc::vec::Vec;
use axon_abi::{Koid, Status};
use core::alloc::AllocatorClone;

#[derive(Clone, Copy)]
pub(crate) struct Key {
    pub index: usize,
    pub id: Koid,
}
enum Slot<T> {
    Free(Option<usize>),
    Used {
        id: Koid,
        value: T,
        prev: Option<usize>,
        next: Option<usize>,
    },
}
pub(crate) struct Registry<T, A: AllocatorClone> {
    slots: Vec<Slot<T>, A>,
    head: Option<usize>,
    free: Option<usize>,
    len: usize,
}
impl<T, A: AllocatorClone> Registry<T, A> {
    pub fn new_in(allocator: A) -> Self {
        Self {
            slots: Vec::new_in(allocator),
            head: None,
            free: None,
            len: 0,
        }
    }
    pub fn insert(&mut self, id: Koid, value: T) -> Result<Key, Status> {
        let index = if let Some(index) = self.free {
            let Slot::Free(next) = self.slots[index] else {
                unreachable!()
            };
            self.free = next;
            index
        } else {
            self.slots.try_reserve(1).map_err(|_| Status::NO_MEMORY)?;
            self.slots.push(Slot::Free(None));
            self.slots.len() - 1
        };
        self.slots[index] = Slot::Used {
            id,
            value,
            prev: None,
            next: self.head,
        };
        if let Some(head) = self.head {
            let Slot::Used { prev, .. } = &mut self.slots[head] else {
                unreachable!()
            };
            *prev = Some(index);
        }
        self.head = Some(index);
        self.len += 1;
        Ok(Key { index, id })
    }
    pub fn remove(&mut self, key: Key) -> Option<T> {
        if !matches!(self.slots.get(key.index), Some(Slot::Used { id, .. }) if *id == key.id) {
            return None;
        }
        let Slot::Used {
            value, prev, next, ..
        } = core::mem::replace(&mut self.slots[key.index], Slot::Free(self.free))
        else {
            unreachable!()
        };
        if let Some(prev) = prev {
            let Slot::Used { next: link, .. } = &mut self.slots[prev] else {
                unreachable!()
            };
            *link = next;
        } else {
            self.head = next;
        }
        if let Some(next) = next {
            let Slot::Used { prev: link, .. } = &mut self.slots[next] else {
                unreachable!()
            };
            *link = prev;
        }
        self.free = Some(key.index);
        self.len -= 1;
        self.trim_free_tail();
        Some(value)
    }

    fn trim_free_tail(&mut self) {
        while matches!(self.slots.last(), Some(Slot::Free(_))) {
            self.slots.pop();
        }
        self.free = None;
        for index in (0..self.slots.len()).rev() {
            if let Slot::Free(next) = &mut self.slots[index] {
                *next = self.free;
                self.free = Some(index);
            }
        }
        self.slots.shrink_to_fit();
    }
    pub fn pop(&mut self) -> Option<T> {
        let index = self.head?;
        let Slot::Used { id, .. } = self.slots[index] else {
            unreachable!()
        };
        self.remove(Key { index, id })
    }
    pub fn first(&self) -> Option<(Key, &T)> {
        let index = self.head?;
        let Slot::Used { id, value, .. } = &self.slots[index] else {
            unreachable!()
        };
        Some((Key { index, id: *id }, value))
    }
    pub fn len(&self) -> usize {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::alloc::Global;
    use proptest::prelude::*;
    #[test]
    fn stale_keys_do_not_remove_reused_slots_and_unlink_preserves_live_order() {
        let mut entries = Registry::new_in(Global);
        let id = |n| Koid::from_raw(n).unwrap();
        let first = entries.insert(id(1), 10).unwrap();
        let middle = entries.insert(id(2), 20).unwrap();
        let last = entries.insert(id(3), 30).unwrap();
        assert_eq!(entries.remove(middle), Some(20));
        let reused = entries.insert(id(4), 40).unwrap();
        assert_eq!(reused.index, middle.index);
        assert_eq!(entries.remove(middle), None);
        assert_eq!(entries.remove(first), Some(10));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries.pop(), Some(40));
        assert_eq!(entries.pop(), Some(30));
        assert_eq!(entries.remove(last), None);
        assert_eq!(entries.pop(), None);
        assert_eq!(entries.len(), 0);
    }

    #[test]
    fn empty_registry_releases_capacity() {
        let mut entries = Registry::new_in(Global);
        let id = |n| Koid::from_raw(n).unwrap();
        let key = entries.insert(id(1), 10).unwrap();
        assert!(entries.slots.capacity() > 0);
        assert_eq!(entries.remove(key), Some(10));
        assert_eq!(entries.slots.capacity(), 0);
    }
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]
        #[test]
        fn arbitrary_unlinks_reuse_and_pops_preserve_all_live_entries(
            operations in proptest::collection::vec((0u8..3, any::<u8>()), 0..300)
        ) {
            let mut registry = Registry::new_in(Global);
            let mut history: Vec<Key> = Vec::new();
            let mut live: Vec<(Key, u64)> = Vec::new();
            for (operation, choice) in operations {
                if operation == 0 || history.is_empty() {
                    let value = history.len() as u64 + 1;
                    let key = registry.insert(Koid::from_raw(value).unwrap(), value).unwrap();
                    history.push(key);
                    live.push((key, value));
                } else if operation == 1 {
                    let key = history[choice as usize % history.len()];
                    let expected = live.iter().position(|(k, _)| k.id == key.id).map(|at| live.remove(at).1);
                    prop_assert_eq!(registry.remove(key), expected);
                } else {
                    prop_assert_eq!(registry.pop(), live.pop().map(|(_, value)| value));
                }
                prop_assert_eq!(registry.len(), live.len());
                prop_assert_eq!(registry.first().map(|(_, value)| *value), live.last().map(|(_, value)| *value));
            }
            while let Some((_, value)) = live.pop() {
                prop_assert_eq!(registry.pop(), Some(value));
            }
            for key in history { prop_assert_eq!(registry.remove(key), None); }
            prop_assert_eq!(registry.len(), 0);
        }
    }
}
