//! Shared file page state is indexed in source coordinates. Never acquire a
//! VMAR lock or invoke a wake callback while holding the pager lock.
use super::*;
use crate::vmo_mapping::MappingRevoke;
use axon_object::scope::ScopedWeak;

struct Alias<A: BlockAllocator> {
    offset: u64,
    target: ScopedWeak<dyn MappingRevoke, A>,
}

#[derive(Default)]
struct Dirty {
    // Zero means no unclaimed dirty generation. A new generation may coexist
    // with a previous writeback, but only one writer may flush at a time.
    generation: u64,
    attempt: u64,
    claimed: u64,
    freezing: bool,
}

pub(super) struct Shared<A: BlockAllocator> {
    aliases: Radix<Alias<A>, A>,
    dirty: Radix<Dirty, A>,
    next_alias: u64,
}
impl<A: BlockAllocator + Send + Sync + 'static> Shared<A> {
    pub(super) fn interest(&self, index: u64) -> Option<Interest> {
        match self.dirty.get(index) {
            Some(d) if d.freezing => Some(Interest::Closed),
            Some(d) if d.generation != 0 => None,
            _ => Some(Interest::Writable),
        }
    }

    pub(super) fn new(owner: &Scope<A>) -> Self {
        Self {
            aliases: Radix::new(owner.allocator()),
            dirty: Radix::new(owner.allocator()),
            next_alias: 1,
        }
    }
}

impl<A: BlockAllocator + Send + Sync + 'static, F: Frame> Pager<A, F> {
    pub fn shared(&self) -> bool {
        self.state.lock().shared.is_some()
    }

    pub fn register_alias(
        &self,
        offset: u64,
        target: ScopedWeak<dyn MappingRevoke, A>,
    ) -> Result<u64, Status> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        let shared = state.shared.as_mut().ok_or(Status::NOT_SUPPORTED)?;
        let id = shared.next_alias;
        shared.next_alias = id.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        shared
            .aliases
            .insert(id, Alias { offset, target })
            .map_err(|(e, _)| self.allocation_error(e))?;
        Ok(id)
    }

    pub fn unregister_alias(&self, id: u64) {
        let removed = self
            .state
            .lock()
            .shared
            .as_mut()
            .unwrap()
            .aliases
            .remove(id);
        drop(removed);
    }

    pub(super) fn revoke_aliases(&self) {
        loop {
            let next = self
                .state
                .lock()
                .shared
                .as_mut()
                .and_then(|s| s.aliases.pop_first());
            let Some((_, alias)) = next else { break };
            if let Some(target) = alias.target.upgrade() {
                target.revoke();
            }
        }
    }

    // Called under the address-space lock. A begin racing this check cannot
    // finish its invalidation until the PTE publication has also finished.
    pub fn writable(&self, index: u64) -> bool {
        let state = self.state.lock();
        !state.closed
            && state
                .shared
                .as_ref()
                .and_then(|s| s.dirty.get(index))
                .is_some_and(|d| d.generation != 0 && !d.freezing)
    }

    /// Serialize a direct kernel write with the freeze barrier. A write fault
    /// uses the same transition but rechecks permission before installing a PTE.
    pub fn dirty<R>(
        &self,
        index: u64,
        write: impl FnOnce() -> R,
    ) -> Result<(R, Option<Enqueued<A>>), Status> {
        let mut state = self.state.lock();
        if state.closed || self.port.port_info().closed {
            return Err(Status::PEER_CLOSED);
        }
        let State {
            shared,
            next_request,
            ..
        } = &mut *state;
        let dirty = &mut shared.as_mut().unwrap().dirty;
        let new = match dirty.get(index) {
            Some(d) if d.freezing => return Err(Status::SHOULD_WAIT),
            Some(d) if d.generation != 0 => return Ok((write(), None)),
            Some(_) => false,
            None => true,
        };
        self.budget.check_active()?;
        let generation = *next_request;
        let next = generation.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        if new {
            dirty
                .insert(index, Dirty::default())
                .map_err(|(e, _)| self.allocation_error(e))?;
        }
        let packet = PortPacket {
            key: self.key,
            kind: PacketKind::PageDirty,
            signals: 0,
            data: [
                self.vmo.as_raw(),
                index * PAGE_SIZE as u64,
                PAGE_SIZE as u64,
                generation,
            ],
        };
        let enqueued = match self.port.enqueue(packet) {
            Ok(enqueued) => enqueued,
            Err(e) => {
                if new {
                    dirty.remove(index);
                }
                return Err(e);
            }
        };
        *next_request = next;
        dirty.get_mut(index).unwrap().generation = generation;
        Ok((write(), Some(enqueued)))
    }

    pub fn begin(&self, index: u64, generation: u64) -> Result<u64, Status> {
        let (attempt, limit) = {
            let mut state = self.state.lock();
            if state.closed {
                return Err(Status::PEER_CLOSED);
            }
            let State {
                shared,
                next_request,
                ..
            } = &mut *state;
            let shared = shared.as_mut().ok_or(Status::NOT_SUPPORTED)?;
            let d = shared.dirty.get_mut(index).ok_or(Status::NOT_FOUND)?;
            if generation == 0 || d.generation != generation {
                return Err(Status::NOT_FOUND);
            }
            if d.attempt != 0 {
                return Err(Status::SHOULD_WAIT);
            }
            let attempt = *next_request;
            *next_request = attempt.checked_add(1).ok_or(Status::NO_RESOURCES)?;
            d.attempt = attempt;
            d.claimed = generation;
            d.freezing = true;
            (attempt, shared.next_alias)
        };
        // Later registrations cannot have a writable translation for this
        // generation. Bound the scan even if new aliases arrive continuously.
        let mut start = 1;
        loop {
            let next = self
                .state
                .lock()
                .shared
                .as_ref()
                .unwrap()
                .aliases
                .first_from(start)
                .map(|(id, a)| (id, a.offset, a.target.clone()));
            let Some((id, offset, target)) = next else {
                break;
            };
            if id >= limit {
                break;
            }
            start = id + 1;
            if let Some(local) = index.checked_sub(offset)
                && let Some(target) = target.upgrade()
            {
                let byte = local * PAGE_SIZE as u64;
                target.invalidate(byte..byte + PAGE_SIZE as u64);
            }
        }
        let wake = {
            let mut state = self.state.lock();
            if state.closed {
                return Err(Status::PEER_CLOSED);
            }
            let d = state.shared.as_mut().unwrap().dirty.get_mut(index).unwrap();
            d.freezing = false;
            d.generation = 0;
            self.waiters.take_all()
        };
        wake.wake();
        Ok(attempt)
    }

    pub fn end(&self, index: u64, attempt: u64, success: bool) -> Result<(), Status> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(Status::PEER_CLOSED);
        }
        let dirty = &mut state.shared.as_mut().ok_or(Status::NOT_SUPPORTED)?.dirty;
        let d = dirty.get_mut(index).ok_or(Status::NOT_FOUND)?;
        if attempt == 0 || d.attempt != attempt || d.freezing {
            return Err(Status::NOT_FOUND);
        }
        d.attempt = 0;
        if d.generation == 0 {
            if success {
                dirty.remove(index);
            } else {
                // The pager retains the original notification until success.
                d.generation = d.claimed;
                let wake = self.waiters.take_all();
                drop(state);
                wake.wake();
            }
        }
        Ok(())
    }
}
