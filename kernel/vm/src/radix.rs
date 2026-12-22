//! Fallible 64-way sparse page index. Prepare missing paths before publishing
//! them; OOM preserves both contents and charged metadata. Depth is <= 11 for
//! any u64 index, and <= 9 for a byte-sized VMO's page indices.
use axon_abi::Status;
use axon_kmem::accounted::{self, BlockAllocator};
use axon_object::scope::{ScopeAllocator, ScopedBox};

const BITS: u32 = 6;
const FANOUT: usize = 1 << BITS;
type Link<T, A> = ScopedBox<Node<T, A>, A>;
enum Node<T, A: BlockAllocator> {
    Branch([Option<Link<T, A>>; FANOUT]),
    Leaf([Option<T>; FANOUT]),
}
impl<T, A: BlockAllocator> Node<T, A> {
    fn branch(&mut self) -> &mut [Option<Link<T, A>>; FANOUT] {
        match self {
            Self::Branch(children) => children,
            Self::Leaf(_) => unreachable!(),
        }
    }
    fn leaf(&mut self) -> &mut [Option<T>; FANOUT] {
        match self {
            Self::Leaf(values) => values,
            Self::Branch(_) => unreachable!(),
        }
    }
}
pub(crate) struct Radix<T, A: BlockAllocator> {
    root: Option<Link<T, A>>,
    height: u32,
    len: u64,
    allocator: ScopeAllocator<A>,
}
fn height(index: u64) -> u32 {
    (63 - index.max(1).leading_zeros()) / BITS
}
fn slot(index: u64, level: u32) -> usize {
    ((index >> (level * BITS)) & 63) as usize
}
fn node<T, A: BlockAllocator>(
    level: u32,
    allocator: &ScopeAllocator<A>,
) -> Result<Link<T, A>, Status> {
    let value = if level == 0 {
        Node::Leaf(core::array::from_fn(|_| None))
    } else {
        Node::Branch(core::array::from_fn(|_| None))
    };
    accounted::try_box(value, allocator.clone()).map_err(|_| Status::NO_MEMORY)
}
fn path<T, A: BlockAllocator>(
    index: u64,
    level: u32,
    allocator: &ScopeAllocator<A>,
) -> Result<Link<T, A>, Status> {
    let mut root = node(0, allocator)?;
    for at in 1..=level {
        let mut parent = node(at, allocator)?;
        parent.branch()[slot(index, at)] = Some(root);
        root = parent;
    }
    Ok(root)
}
impl<T, A: BlockAllocator> Radix<T, A> {
    pub fn new(allocator: ScopeAllocator<A>) -> Self {
        Self {
            root: None,
            height: 0,
            len: 0,
            allocator,
        }
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    /// Visit committed slots only, in ascending order. Traversal depth is
    /// bounded by the key width; no allocation or scan of absent indices.
    pub fn for_each<E>(&self, mut visit: impl FnMut(u64, &T) -> Result<(), E>) -> Result<(), E> {
        fn walk<T, A: BlockAllocator, E>(
            node: &Node<T, A>,
            level: u32,
            prefix: u64,
            visit: &mut impl FnMut(u64, &T) -> Result<(), E>,
        ) -> Result<(), E> {
            match node {
                Node::Branch(children) => {
                    for (slot, child) in children.iter().enumerate() {
                        if let Some(child) = child {
                            walk(
                                child,
                                level - 1,
                                prefix | ((slot as u64) << (level * BITS)),
                                visit,
                            )?;
                        }
                    }
                }
                Node::Leaf(values) => {
                    for (slot, value) in values.iter().enumerate() {
                        if let Some(value) = value {
                            visit(prefix | slot as u64, value)?;
                        }
                    }
                }
            }
            Ok(())
        }
        if let Some(root) = &self.root {
            walk(root, self.height, 0, &mut visit)?;
        }
        Ok(())
    }
    pub fn get(&self, index: u64) -> Option<&T> {
        if height(index) > self.height {
            return None;
        }
        let mut current = self.root.as_deref()?;
        for level in (1..=self.height).rev() {
            let Node::Branch(children) = current else {
                unreachable!()
            };
            current = children[slot(index, level)].as_deref()?;
        }
        let Node::Leaf(values) = current else {
            unreachable!()
        };
        values[slot(index, 0)].as_ref()
    }
    pub fn get_mut(&mut self, index: u64) -> Option<&mut T> {
        if height(index) > self.height {
            return None;
        }
        let mut current = self.root.as_deref_mut()?;
        for level in (1..=self.height).rev() {
            current = current.branch()[slot(index, level)].as_deref_mut()?;
        }
        current.leaf()[slot(index, 0)].as_mut()
    }
    pub fn first(&self) -> Option<(u64, &T)> {
        let mut current = self.root.as_deref()?;
        let mut index = 0;
        for level in (1..=self.height).rev() {
            let Node::Branch(children) = current else {
                unreachable!()
            };
            let (at, next) = children
                .iter()
                .enumerate()
                .find(|(_, child)| child.is_some())?;
            index |= (at as u64) << (level * BITS);
            current = next.as_deref().unwrap();
        }
        let Node::Leaf(values) = current else {
            unreachable!()
        };
        let (at, value) = values
            .iter()
            .enumerate()
            .find(|(_, value)| value.is_some())?;
        Some((index | at as u64, value.as_ref().unwrap()))
    }
    pub fn first_from(&self, lower: u64) -> Option<(u64, &T)> {
        fn search<T, A: BlockAllocator>(
            node: &Node<T, A>,
            level: u32,
            prefix: u64,
            lower: u64,
        ) -> Option<(u64, &T)> {
            let first = if prefix >= lower {
                0
            } else {
                slot(lower, level)
            };
            match node {
                Node::Leaf(values) => values[first..].iter().enumerate().find_map(|(at, value)| {
                    value
                        .as_ref()
                        .map(|value| (prefix | (at + first) as u64, value))
                }),
                Node::Branch(children) => {
                    for (at, child) in children[first..].iter().enumerate() {
                        if let Some(child) = child
                            && let Some(found) = search(
                                child,
                                level - 1,
                                prefix | (((at + first) as u64) << (level * BITS)),
                                lower,
                            )
                        {
                            return Some(found);
                        }
                    }
                    None
                }
            }
        }
        if height(lower) > self.height {
            return None;
        }
        search(self.root.as_deref()?, self.height, 0, lower)
    }
    /// Prune empty paths, then shrink zero-only root spines. Inserting a
    /// provisional high key and removing it restores the original metadata.
    pub fn remove(&mut self, index: u64) -> Option<T> {
        fn take<T, A: BlockAllocator>(
            root: &mut Option<Link<T, A>>,
            level: u32,
            index: u64,
        ) -> Option<T> {
            let current = root.as_deref_mut()?;
            let (value, empty) = if level == 0 {
                let values = current.leaf();
                let value = values[slot(index, 0)].take();
                (value, values.iter().all(Option::is_none))
            } else {
                let children = current.branch();
                let value = take(&mut children[slot(index, level)], level - 1, index);
                (value, children.iter().all(Option::is_none))
            };
            if empty {
                *root = None;
            }
            value
        }
        if height(index) > self.height {
            return None;
        }
        let value = take(&mut self.root, self.height, index)?;
        self.len -= 1;
        if self.root.is_none() {
            self.height = 0;
        }
        while self.height > 0 {
            let children = self.root.as_deref_mut().unwrap().branch();
            if children[1..].iter().any(Option::is_some) {
                break;
            }
            let next = children[0].take();
            self.root = next;
            self.height -= 1;
        }
        Some(value)
    }
    pub fn pop_first(&mut self) -> Option<(u64, T)> {
        let index = self.first()?.0;
        self.remove(index).map(|value| (index, value))
    }
    fn prepare(&mut self, index: u64) -> Result<&mut Option<T>, Status> {
        let needed = height(index);
        if self.root.is_none() {
            self.root = Some(path(index, needed, &self.allocator)?);
            self.height = needed;
        } else if needed > self.height {
            // Build a chain whose bottom slot zero will receive the old root.
            // The high-index branch is disjoint from that chain. Every fallible
            // allocation precedes detaching the original tree.
            let mut growth = node(self.height + 1, &self.allocator)?;
            for level in self.height + 2..=needed {
                let mut parent = node(level, &self.allocator)?;
                parent.branch()[0] = Some(growth);
                growth = parent;
            }
            let high = path(index, needed - 1, &self.allocator)?;
            growth.branch()[slot(index, needed)] = Some(high);
            let mut bottom = &mut *growth;
            for _ in self.height + 2..=needed {
                bottom = bottom.branch()[0].as_deref_mut().unwrap();
            }
            bottom.branch()[0] = self.root.take();
            self.root = Some(growth);
            self.height = needed;
        }
        let mut current = self.root.as_deref_mut().unwrap();
        for level in (1..=self.height).rev() {
            let next = &mut current.branch()[slot(index, level)];
            if next.is_none() {
                *next = Some(path(index, level - 1, &self.allocator)?);
            }
            current = next.as_deref_mut().unwrap();
        }
        Ok(&mut current.leaf()[slot(index, 0)])
    }
    pub fn insert(&mut self, index: u64, value: T) -> Result<(), (Status, T)> {
        if self.get(index).is_some() {
            return Err((Status::ALREADY_EXISTS, value));
        }
        match self.prepare(index) {
            Ok(slot) => {
                *slot = Some(value);
                self.len += 1;
                Ok(())
            }
            Err(error) => Err((error, value)),
        }
    }
}
