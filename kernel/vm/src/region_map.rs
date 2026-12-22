//! Fallible ordered interval storage for VMAR entries. The AVL tree replaces
//! infallible std BTreeMap allocation: every node is prepared before mutation,
//! and rotations/removal never allocate. Callers serialize access and release
//! returned payloads outside their address-space locks.
use axon_abi::Status;
use axon_hal::frame::PAGE_SIZE;
use axon_kmem::accounted::{self, BlockAllocator};
use axon_object::scope::{Scope, ScopeAllocator, ScopeBudget, ScopedBox};
use core::ops::Range;

type Link<T, A> = Option<ScopedBox<Node<T, A>, A>>;
type Removed<T> = Option<(Range<u64>, T)>;
struct Node<T, A: BlockAllocator> {
    range: Range<u64>,
    value: Option<T>,
    left: Link<T, A>,
    right: Link<T, A>,
    height: u8,
}
fn height<T, A: BlockAllocator>(root: &Link<T, A>) -> u8 {
    root.as_ref().map_or(0, |node| node.height)
}
fn refresh<T, A: BlockAllocator>(node: &mut Node<T, A>) {
    node.height = 1 + height(&node.left).max(height(&node.right));
}
fn rotate_left<T, A: BlockAllocator>(
    mut root: ScopedBox<Node<T, A>, A>,
) -> ScopedBox<Node<T, A>, A> {
    let mut next = root.right.take().unwrap();
    root.right = next.left.take();
    refresh(&mut root);
    next.left = Some(root);
    refresh(&mut next);
    next
}
fn rotate_right<T, A: BlockAllocator>(
    mut root: ScopedBox<Node<T, A>, A>,
) -> ScopedBox<Node<T, A>, A> {
    let mut next = root.left.take().unwrap();
    root.left = next.right.take();
    refresh(&mut root);
    next.right = Some(root);
    refresh(&mut next);
    next
}
fn balance<T, A: BlockAllocator>(mut root: ScopedBox<Node<T, A>, A>) -> ScopedBox<Node<T, A>, A> {
    refresh(&mut root);
    if height(&root.left) > height(&root.right) + 1 {
        let left = root.left.as_ref().unwrap();
        if height(&left.right) > height(&left.left) {
            root.left = Some(rotate_left(root.left.take().unwrap()));
        }
        rotate_right(root)
    } else if height(&root.right) > height(&root.left) + 1 {
        let right = root.right.as_ref().unwrap();
        if height(&right.left) > height(&right.right) {
            root.right = Some(rotate_right(root.right.take().unwrap()));
        }
        rotate_left(root)
    } else {
        root
    }
}
fn insert<T, A: BlockAllocator>(
    root: Link<T, A>,
    entry: ScopedBox<Node<T, A>, A>,
) -> ScopedBox<Node<T, A>, A> {
    let Some(mut root) = root else { return entry };
    if entry.range.start < root.range.start {
        root.left = Some(insert(root.left.take(), entry));
    } else {
        root.right = Some(insert(root.right.take(), entry));
    }
    balance(root)
}
fn take_min<T, A: BlockAllocator>(
    mut root: ScopedBox<Node<T, A>, A>,
) -> (Link<T, A>, ScopedBox<Node<T, A>, A>) {
    if let Some(left) = root.left.take() {
        let (remaining, min) = take_min(left);
        root.left = remaining;
        (Some(balance(root)), min)
    } else {
        (root.right.take(), root)
    }
}
fn remove<T, A: BlockAllocator>(root: Link<T, A>, start: u64) -> (Link<T, A>, Removed<T>) {
    let Some(mut root) = root else {
        return (None, None);
    };
    let removed;
    if start < root.range.start {
        (root.left, removed) = remove(root.left.take(), start);
    } else if start > root.range.start {
        (root.right, removed) = remove(root.right.take(), start);
    } else {
        let removed = Some((root.range.clone(), root.value.take().unwrap()));
        let remaining = if let Some(right) = root.right.take() {
            let (right, mut replacement) = take_min(right);
            replacement.left = root.left.take();
            replacement.right = right;
            Some(balance(replacement))
        } else {
            root.left.take()
        };
        return (remaining, removed);
    }
    (Some(balance(root)), removed)
}
fn walk<T, A: BlockAllocator, E>(
    root: &Link<T, A>,
    visit: &mut impl FnMut(Range<u64>, &T) -> Result<(), E>,
) -> Result<(), E> {
    if let Some(root) = root {
        walk(&root.left, visit)?;
        visit(root.range.clone(), root.value.as_ref().unwrap())?;
        walk(&root.right, visit)?;
    }
    Ok(())
}

/// An unpublished node. Dropping it releases its metadata and payload;
/// use into_value when a failed transaction needs to retain the payload.
pub struct PreparedRegion<T, A: BlockAllocator> {
    node: ScopedBox<Node<T, A>, A>,
    budget: ScopeBudget<A>,
}
impl<T, A: BlockAllocator> PreparedRegion<T, A> {
    pub fn range(&self) -> Range<u64> {
        self.node.range.clone()
    }
    pub fn into_value(mut self) -> T {
        self.node.value.take().unwrap()
    }
}

pub struct RegionMap<T, A: BlockAllocator> {
    bounds: Range<u64>,
    root: Link<T, A>,
    len: usize,
    allocator: ScopeAllocator<A>,
    budget: ScopeBudget<A>,
}
impl<T, A: BlockAllocator> RegionMap<T, A> {
    pub fn new(owner: &Scope<A>, bounds: Range<u64>) -> Result<Self, Status> {
        aligned_nonempty(&bounds)?;
        owner.budget().check_active()?;
        Ok(Self {
            bounds,
            root: None,
            len: 0,
            allocator: owner.allocator(),
            budget: owner.budget(),
        })
    }
    pub fn bounds(&self) -> Range<u64> {
        self.bounds.clone()
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn first(&self) -> Option<(Range<u64>, &T)> {
        let mut node = self.root.as_deref()?;
        while let Some(left) = node.left.as_deref() {
            node = left;
        }
        Some((node.range.clone(), node.value.as_ref().unwrap()))
    }
    /// Tree depth for VM diagnostics; an empty tree has height zero.
    pub fn height(&self) -> u8 {
        height(&self.root)
    }
    fn validate(&self, range: &Range<u64>) -> Result<(), Status> {
        aligned_nonempty(range)?;
        if range.start < self.bounds.start || range.end > self.bounds.end {
            Err(Status::INVALID_ADDRESS)
        } else {
            Ok(())
        }
    }
    fn overlaps(&self, range: &Range<u64>) -> bool {
        let mut node = self.root.as_deref();
        while let Some(current) = node {
            if range.end <= current.range.start {
                node = current.left.as_deref();
            } else if range.start >= current.range.end {
                node = current.right.as_deref();
            } else {
                return true;
            }
        }
        false
    }
    /// Preparation permits overlap, for transactional split/replacement: the
    /// caller can prepare every replacement before removing an existing entry.
    /// Publication validates bounds, overlap and the destination Scope again.
    pub fn prepare(
        &self,
        range: Range<u64>,
        value: T,
    ) -> Result<PreparedRegion<T, A>, (Status, T)> {
        if let Err(error) = self.validate(&range) {
            return Err((error, value));
        }
        let empty = Node {
            range,
            value: None,
            left: None,
            right: None,
            height: 1,
        };
        match accounted::try_box(empty, self.allocator.clone()) {
            Ok(mut node) => {
                node.value = Some(value);
                Ok(PreparedRegion {
                    node,
                    budget: self.budget.clone(),
                })
            }
            Err(_) => Err((
                self.budget
                    .check_active()
                    .err()
                    .unwrap_or(Status::NO_MEMORY),
                value,
            )),
        }
    }
    pub fn insert_prepared(
        &mut self,
        entry: PreparedRegion<T, A>,
    ) -> Result<(), (Status, PreparedRegion<T, A>)> {
        let valid = self
            .validate(&entry.node.range)
            .and_then(|_| self.budget.check_active())
            .and_then(|_| entry.budget.check_active())
            .and_then(|_| {
                if self.overlaps(&entry.node.range) {
                    Err(Status::ALREADY_EXISTS)
                } else {
                    Ok(())
                }
            });
        if let Err(error) = valid {
            return Err((error, entry));
        }
        self.install_prepared(entry);
        Ok(())
    }
    /// Address-space transactions validate all participating lifetimes before
    /// their commit point, then remove old entries and install replacements
    /// without fallible checks. A concurrent Scope close is serialized by the
    /// space lock and removes the committed replacement through its owner.
    pub(crate) fn install_prepared(&mut self, entry: PreparedRegion<T, A>) {
        assert!(self.validate(&entry.node.range).is_ok());
        assert!(!self.overlaps(&entry.node.range));
        self.root = Some(insert(self.root.take(), entry.node));
        self.len += 1;
    }
    pub fn insert(&mut self, range: Range<u64>, value: T) -> Result<(), (Status, T)> {
        if let Err(error) = self.validate(&range) {
            return Err((error, value));
        }
        if self.overlaps(&range) {
            return Err((Status::ALREADY_EXISTS, value));
        }
        let prepared = self.prepare(range, value)?;
        self.insert_prepared(prepared)
            .map_err(|(error, entry)| (error, entry.into_value()))
    }
    pub fn find(&self, address: u64) -> Option<(Range<u64>, &T)> {
        let mut node = self.root.as_deref();
        while let Some(current) = node {
            if address < current.range.start {
                node = current.left.as_deref();
            } else if address >= current.range.end {
                node = current.right.as_deref();
            } else {
                return Some((current.range.clone(), current.value.as_ref().unwrap()));
            }
        }
        None
    }
    /// The entry containing address, or the first entry after it. This also
    /// skips holes without walking every unmapped page in a sparse VMAR.
    pub fn at_or_after(&self, address: u64) -> Option<(Range<u64>, &T)> {
        let mut node = self.root.as_deref();
        let mut candidate = None;
        while let Some(current) = node {
            if address >= current.range.end {
                node = current.right.as_deref();
            } else {
                candidate = Some(current);
                node = current.left.as_deref();
            }
        }
        candidate.map(|entry| (entry.range.clone(), entry.value.as_ref().unwrap()))
    }
    pub fn remove(&mut self, start: u64) -> Option<(Range<u64>, T)> {
        let (root, removed) = remove(self.root.take(), start);
        self.root = root;
        if removed.is_some() {
            self.len -= 1;
        }
        removed
    }
    pub fn pop_first(&mut self) -> Option<(Range<u64>, T)> {
        let (root, mut first) = take_min(self.root.take()?);
        self.root = root;
        self.len -= 1;
        Some((first.range.clone(), first.value.take().unwrap()))
    }
    pub fn for_each<E>(
        &self,
        mut visit: impl FnMut(Range<u64>, &T) -> Result<(), E>,
    ) -> Result<(), E> {
        walk(&self.root, &mut visit)
    }
    fn gaps<E>(&self, mut visit: impl FnMut(Range<u64>) -> Result<(), E>) -> Result<(), E> {
        let mut start = self.bounds.start;
        self.for_each(|range, _| {
            if start < range.start {
                visit(start..range.start)?;
            }
            start = range.end;
            Ok(())
        })?;
        if start < self.bounds.end {
            visit(start..self.bounds.end)?;
        }
        Ok(())
    }
    /// Number of aligned, non-overlapping placement choices, weighted by each
    /// gap's actual capacity rather than treating a tiny/large gap equally.
    pub fn available_slots(&self, len: u64, alignment: u64) -> Result<u64, Status> {
        validate_placement(len, alignment)?;
        let mut count = 0u64;
        self.gaps(|gap| {
            count = count
                .checked_add(slots(gap, len, alignment).1)
                .ok_or(Status::NO_RESOURCES)?;
            Ok(())
        })?;
        Ok(count)
    }
    pub fn select_slot(&self, len: u64, alignment: u64, mut rank: u64) -> Result<u64, Status> {
        validate_placement(len, alignment)?;
        let result = self.gaps(|gap| {
            let (first, count) = slots(gap, len, alignment);
            if rank < count {
                return Err(first + rank * alignment);
            }
            rank -= count;
            Ok(())
        });
        match result {
            Err(address) => Ok(address),
            Ok(()) => Err(Status::INVALID_ARGS),
        }
    }
    /// Kernel-supplied entropy selects an unbiased slot. Entropy acquisition
    /// must be nonblocking; propagate source failure and bound rejection to
    /// eight draws so a broken source cannot spin forever with IRQs masked.
    /// Selection does not reserve the slot; callers serialize select+insert.
    pub fn random_slot(
        &self,
        len: u64,
        alignment: u64,
        mut entropy: impl FnMut() -> Result<u64, Status>,
    ) -> Result<u64, Status> {
        let count = self.available_slots(len, alignment)?;
        if count == 0 {
            return Err(Status::NO_MEMORY);
        }
        let threshold = count.wrapping_neg() % count;
        for _ in 0..8 {
            let sample = entropy()?;
            if sample >= threshold {
                return self.select_slot(len, alignment, sample % count);
            }
        }
        Err(Status::SHOULD_WAIT)
    }
}
fn aligned_nonempty(range: &Range<u64>) -> Result<(), Status> {
    if range.start >= range.end || (range.start | range.end) & (PAGE_SIZE as u64 - 1) != 0 {
        Err(Status::INVALID_ARGS)
    } else {
        Ok(())
    }
}
fn validate_placement(len: u64, alignment: u64) -> Result<(), Status> {
    if len == 0
        || len & (PAGE_SIZE as u64 - 1) != 0
        || alignment < PAGE_SIZE as u64
        || !alignment.is_power_of_two()
    {
        Err(Status::INVALID_ARGS)
    } else {
        Ok(())
    }
}
fn slots(gap: Range<u64>, len: u64, alignment: u64) -> (u64, u64) {
    let Some(first) = gap
        .start
        .checked_add(alignment - 1)
        .map(|sum| sum & !(alignment - 1))
    else {
        return (0, 0);
    };
    if len > gap.end - gap.start {
        return (0, 0);
    }
    let last = gap.end - len;
    if first > last {
        (0, 0)
    } else {
        (first, (last - first) / alignment + 1)
    }
}
