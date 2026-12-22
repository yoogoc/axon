use super::{Runner, State, ThreadWake, memory::Memory};
use crate::sched::{self, CAPACITY};
use alloc::sync::Arc;
use axon_abi::{Instant, Status};
use axon_hal::sync::SpinLock;
use axon_kernel::{
    futex::{Key, Queues},
    runqueue::ThreadId,
};
use axon_syscall::UserMemory;

struct Table {
    epoch: u64,
    queues: Queues<CAPACITY>,
}
static TABLE: SpinLock<Table> = SpinLock::new(Table {
    epoch: 0,
    queues: Queues::EMPTY,
});

fn key(mem: &Memory<'_>, address: u64) -> Result<Key, Status> {
    if address & 3 != 0 {
        return Err(Status::INVALID_ARGS);
    }
    let info = mem.root.lookup(address)?.info;
    Ok(Key(
        info.vmo,
        info.vmo_offset + (address - info.range.start),
    ))
}
fn read(mem: &mut Memory<'_>, address: u64) -> Result<(Key, u32), Status> {
    let k = key(mem, address)?;
    let mut bytes = [0; 4];
    mem.read(address, &mut bytes)?;
    if key(mem, address)? != k {
        return Err(Status::INVALID_ADDRESS);
    }
    Ok((k, u32::from_ne_bytes(bytes)))
}

pub(super) struct Ticket(ThreadId);
impl Drop for Ticket {
    fn drop(&mut self) {
        TABLE.lock().queues.cancel(self.0);
    }
}

pub(super) fn compare(mem: &mut Memory<'_>, address: u64, expected: u64) -> Result<Ticket, Status> {
    let expected = u32::try_from(expected).map_err(|_| Status::INVALID_ARGS)?;
    let id = sched::current().0;
    // HAL user copies require no outer spinlock. Retry if a wake (including
    // one that found no waiters) linearized during the unlocked word load.
    loop {
        let epoch = TABLE.lock().epoch;
        let (k, value) = read(mem, address)?;
        if value != expected {
            return Err(Status::BAD_STATE);
        }
        let mut table = TABLE.lock();
        if table.epoch != epoch {
            continue;
        }
        table.queues.enqueue(k, id);
        return Ok(Ticket(id));
    }
}

pub(super) fn wake(
    mem: &mut Memory<'_>,
    address: u64,
    count: u64,
    target: Option<(u64, u64)>,
) -> Result<u64, Status> {
    let src = read(mem, address)?.0;
    let (dst, limit) = if let Some((addr, n)) = target {
        let dst = read(mem, addr)?.0;
        if dst == src {
            return Err(Status::INVALID_ARGS);
        }
        (dst, n)
    } else {
        (src, 0)
    };
    let mut out = [ThreadId(0); CAPACITY];
    let (n, m) = {
        let mut table = TABLE.lock();
        table.epoch = table.epoch.wrapping_add(1);
        table.queues.requeue(
            src,
            &mut out[..count.min(CAPACITY as u64) as usize],
            dst,
            limit.min(CAPACITY as u64) as usize,
        )
    };
    for &id in &out[..n] {
        sched::wake(id);
    }
    Ok((n + m) as u64)
}
impl Ticket {
    pub(super) fn wait(
        self,
        runner: &mut Runner,
        state: &mut State,
        deadline: Instant,
    ) -> Result<(), Status> {
        runner.park(*state)?;
        let timer = (deadline.0 != u64::MAX)
            .then(|| crate::time::enqueue(deadline, Arc::new(ThreadWake(self.0)).into()));
        let result = loop {
            let token = sched::prepare_wait();
            let cancel = runner.stopping() || runner.take_kick();
            let expired = crate::time::now() >= deadline;
            {
                let mut t = TABLE.lock();
                if !t.queues.contains(self.0) {
                    break Ok(());
                }
                if cancel || expired {
                    t.queues.cancel(self.0);
                    break Err(if cancel {
                        Status::CANCELED
                    } else {
                        Status::TIMED_OUT
                    });
                }
            }
            token.block();
        };
        if let Some(timer) = timer {
            crate::time::cancel(timer);
        }
        *state = runner.resume()?;
        result
    }
}
