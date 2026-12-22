//! Serialized ASID/PCID allocation policy, independent of CPU registers.
//!
//! Zero is reserved. A generation rollover retains every currently installed
//! tag and completes a broadcast invalidation before recycling inactive tags.
//! A CPU that has not switched for several generations must remain reserved:
//! a flush alone cannot stop its hardware walkers refilling the TLB.
//!
//! A platform adapter must hold the pool lock, pin the calling CPU, and retain
//! the old/new page-table owners through switch/stop. The callbacks complete
//! hardware operations synchronously and must not unwind or reenter the pool.
//! This module does not activate tables, pin CPUs, or own page-table storage.
use alloc::vec::Vec;
use core::{
    alloc::Allocator,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_POOL: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidWidth,
    InvalidCpuCount,
    InvalidCpu,
    ForeignContext,
    OutOfMemory,
    IdentifiersExhausted,
}

/// A diagnostic identity, not authorization to install a root. The generation
/// is software-only; hardware receives just the nonzero low-width identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tag {
    pool: u64,
    generation: u64,
    hardware: u16,
}
impl Tag {
    pub fn hardware(self) -> u16 {
        self.hardware
    }
    pub fn generation(self) -> u64 {
        self.generation
    }
}

/// One binding per address-space owner. It cannot be cloned or reconstructed
/// from a diagnostic Tag, nor transferred between independent pools.
#[derive(Debug, Default)]
pub struct Context {
    tag: Option<Tag>,
}
impl Context {
    pub const fn new() -> Self {
        Self { tag: None }
    }
    pub fn tag(&self) -> Option<Tag> {
        self.tag
    }
}

/// Construct once with caller-owned allocation; switching and rollover never
/// allocate. Width is parameterized for ARM ASIDs and x86 PCIDs. Keep this pool
/// alive while any CPU uses its namespace, including CPUs offline to scheduling
/// whose user translations have not yet been disabled.
pub struct Pool<A: Allocator> {
    id: u64,
    width: u8,
    generation: u64,
    used: Vec<u64, A>,
    active: Vec<Option<Tag>, A>,
}
impl<A: Allocator + Clone> Pool<A> {
    pub fn try_new(width: u8, cpus: usize, allocator: A) -> Result<Self, Error> {
        if !(1..=16).contains(&width) {
            return Err(Error::InvalidWidth);
        }
        let count = 1usize << width;
        // After reserving zero and one tag per CPU, rollover must leave at
        // least one identifier for the incoming address space.
        if cpus == 0 || cpus > 64 || cpus >= count - 1 {
            return Err(Error::InvalidCpuCount);
        }
        let mut used = Vec::new_in(allocator.clone());
        let words = count.div_ceil(64);
        used.try_reserve_exact(words)
            .map_err(|_| Error::OutOfMemory)?;
        used.resize(words, 0);
        let mut active = Vec::new_in(allocator);
        active
            .try_reserve_exact(cpus)
            .map_err(|_| Error::OutOfMemory)?;
        active.resize(cpus, None);
        let id = NEXT_POOL
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Error::IdentifiersExhausted)?;
        let mut pool = Self {
            id,
            width,
            generation: 1,
            used,
            active,
        };
        pool.reserve(0);
        Ok(pool)
    }

    pub fn width(&self) -> u8 {
        self.width
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn cpu_count(&self) -> usize {
        self.active.len()
    }

    /// CPUs whose completed installations belong to this binding. Promotion
    /// updates all copies, including CPUs stalled across several rollovers.
    pub fn active_cpus(&self, context: &Context) -> Result<u64, Error> {
        self.check_context(context)?;
        Ok(self.active.iter().enumerate().fold(0, |set, (cpu, tag)| {
            if tag.is_some() && *tag == context.tag {
                set | (1 << cpu)
            } else {
                set
            }
        }))
    }

    /// Invoke install even for a current binding. flush_all must invalidate
    /// cached user translations on every participating CPU and finish before
    /// returning. install must complete on the specified pinned CPU. Neither
    /// callback may fail/unwind; all recoverable errors precede callbacks.
    pub fn switch(
        &mut self,
        cpu: usize,
        context: &mut Context,
        flush_all: impl FnOnce(),
        install: impl FnOnce(u16),
    ) -> Result<Tag, Error> {
        self.check_cpu(cpu)?;
        self.check_context(context)?;
        let old = context.tag;
        let hardware = match old {
            Some(tag) if tag.generation == self.generation => tag.hardware,
            Some(tag) if self.active.contains(&Some(tag)) => tag.hardware,
            _ => {
                let candidate = old
                    .filter(|tag| !self.is_used(tag.hardware))
                    .map(|tag| tag.hardware)
                    .or_else(|| self.available());
                if let Some(hardware) = candidate {
                    hardware
                } else {
                    let generation = self
                        .generation
                        .checked_add(1)
                        .ok_or(Error::IdentifiersExhausted)?;
                    // No old identifier is reusable until this returns. Active
                    // CPUs may refill afterwards, hence their bits stay reserved.
                    flush_all();
                    self.used.fill(0);
                    self.reserve(0);
                    for cpu in 0..self.active.len() {
                        if let Some(tag) = self.active[cpu] {
                            self.reserve(tag.hardware);
                        }
                    }
                    self.generation = generation;
                    old.filter(|tag| !self.is_used(tag.hardware))
                        .map(|tag| tag.hardware)
                        .or_else(|| self.available())
                        .expect("more user identifiers than CPUs")
                }
            }
        };
        self.reserve(hardware);
        let tag = Tag {
            pool: self.id,
            generation: self.generation,
            hardware,
        };
        install(hardware);
        if let Some(old) = old {
            for active in &mut self.active {
                if *active == Some(old) {
                    *active = Some(tag);
                }
            }
        }
        context.tag = Some(tag);
        self.active[cpu] = Some(tag);
        Ok(tag)
    }

    /// Stop translation using the outgoing root before forgetting it. This
    /// does not make its identifier reusable within the current generation;
    /// retained TLB entries are removed by the next broadcast rollover.
    pub fn deactivate(&mut self, cpu: usize, stop: impl FnOnce()) -> Result<(), Error> {
        self.check_cpu(cpu)?;
        stop();
        self.active[cpu] = None;
        Ok(())
    }

    fn check_context(&self, context: &Context) -> Result<(), Error> {
        if context.tag.is_some_and(|tag| tag.pool != self.id) {
            Err(Error::ForeignContext)
        } else {
            Ok(())
        }
    }
    fn check_cpu(&self, cpu: usize) -> Result<(), Error> {
        if cpu < self.active.len() {
            Ok(())
        } else {
            Err(Error::InvalidCpu)
        }
    }
    fn is_used(&self, hardware: u16) -> bool {
        let index = usize::from(hardware);
        self.used[index / 64] & (1 << (index % 64)) != 0
    }
    fn reserve(&mut self, hardware: u16) {
        let index = usize::from(hardware);
        self.used[index / 64] |= 1 << (index % 64);
    }
    fn available(&self) -> Option<u16> {
        for (index, word) in self.used.iter().enumerate() {
            if *word != u64::MAX {
                let hardware = index * 64 + (!word).trailing_zeros() as usize;
                if hardware < 1usize << self.width {
                    return Some(hardware as u16);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::alloc::Global;
    #[test]
    fn generation_exhaustion_changes_nothing_and_runs_no_hardware_callbacks() {
        let mut pool = Pool::try_new(2, 1, Global).unwrap();
        pool.generation = u64::MAX;
        pool.used[0] = 15;
        let mut context = Context::new();
        assert_eq!(
            pool.switch(0, &mut context, || panic!("flush"), |_| panic!("install")),
            Err(Error::IdentifiersExhausted)
        );
        assert_eq!(pool.generation(), u64::MAX);
        assert_eq!(pool.used[0], 15);
        assert_eq!(context.tag(), None);
        assert_eq!(pool.active, [None]);
    }
}
