use crate::writeback::{DirtyPages, WritebackWorker, drain};
use alloc::sync::Arc;
use axon_abi::{Handle, Instant, Status};
use axon_rt::executor::Runtime;
use axon_sys::OwnedHandle;
use axon_vfsd::tmpfs::FileData;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

pub const PAGES: usize = 4;
pub const PAGE: u64 = 4096;
const IDLE: u32 = 0;
const READY: u32 = 1;
const DONE: u32 = 2;
const STOP: u32 = 3;
const EXITED: u32 = 4;

#[repr(align(4096))]
struct Stack([u8; 32 * 1024]);
static mut STACK: Stack = Stack([0; 32 * 1024]);
static STARTED: AtomicBool = AtomicBool::new(false);

pub struct Batch {
    pub source: Arc<OwnedHandle>,
    pub file: FileData,
    pub len: u64,
    pub dirty: DirtyPages<PAGES>,
}

impl Batch {
    fn flush(&mut self, scratch: &mut [u8; PAGE as usize]) -> Result<(), Status> {
        let source = self.source.as_handle();
        let mut worker = WritebackWorker::new();
        worker.wake()?;
        drain(|| {
            worker.run_once(|| {
                let mut disconnected = false;
                self.dirty.flush(|index, generation| {
                    if disconnected {
                        return Err(Status::PEER_CLOSED);
                    }
                    let offset = index as u64 * PAGE;
                    let len = PAGE.min(self.len.checked_sub(offset).ok_or(Status::BAD_STATE)?);
                    let attempt =
                        unsafe { axon_sys::vmo_writeback_begin(source, offset, generation)? };
                    let result = unsafe {
                        axon_sys::vmo_read(source, offset, scratch.as_mut_ptr() as u64, len)
                    }
                    .and_then(|()| {
                        self.file
                            .overwrite(offset as usize, &scratch[..len as usize])
                            .map_err(|error| match error {
                                axon_vfsd::TmpfsError::Unavailable
                                | axon_vfsd::TmpfsError::WriteUncertain => Status::PEER_CLOSED,
                                _ => Status::BAD_STATE,
                            })
                    });
                    unsafe {
                        axon_sys::vmo_writeback_end(
                            source,
                            offset,
                            attempt,
                            u64::from(result.is_ok()),
                        )
                        .map_err(|error| {
                            if error == Status::SHOULD_WAIT {
                                Status::BAD_STATE
                            } else {
                                error
                            }
                        })?;
                    }
                    disconnected = result == Err(Status::PEER_CLOSED);
                    result
                })?;
                Ok(self.dirty.pending())
            })?;
            Ok(worker.pending())
        })?;
        worker.shutdown()
    }
}

struct Mailbox {
    batch: Option<Batch>,
    result: Result<(), Status>,
}

struct Shared {
    state: AtomicU32,
    mailbox: Mutex<Mailbox>,
    completed: AtomicU32,
}

impl Shared {
    fn new() -> Self {
        Self {
            state: AtomicU32::new(IDLE),
            mailbox: Mutex::new(Mailbox {
                batch: None,
                result: Ok(()),
            }),
            completed: AtomicU32::new(0),
        }
    }

    fn publish(&self, _guard: &mut Mailbox, state: u32) -> Result<(), Status> {
        self.state.store(state, Ordering::Release);
        unsafe { axon_sys::futex_wake(self.state.as_ptr() as u64, 1)? };
        Ok(())
    }

    fn wait(&self, state: u32, deadline: Instant) -> Result<(), Status> {
        while self.state.load(Ordering::Acquire) == state {
            match unsafe {
                axon_sys::futex_wait(self.state.as_ptr() as u64, state.into(), deadline)
            } {
                Ok(()) | Err(Status::BAD_STATE | Status::SHOULD_WAIT) => (),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn exit(&self, result: Result<(), Status>) {
        let mut mailbox = self.mailbox.lock();
        if let Err(error) = result {
            mailbox.result = Err(error);
        }
        mailbox.batch.take();
        let _ = self.publish(&mut mailbox, EXITED);
    }

    fn serve(&self) -> Result<(), Status> {
        let mut scratch = [0; PAGE as usize];
        loop {
            match self.state.load(Ordering::Acquire) {
                STOP => return Ok(()),
                READY => {
                    let mut batch = self.mailbox.lock().batch.take().ok_or(Status::NOT_FOUND)?;
                    let result = batch.flush(&mut scratch);
                    if result.is_ok() {
                        self.completed.fetch_add(1, Ordering::Relaxed);
                    }
                    let mut mailbox = self.mailbox.lock();
                    mailbox.batch = result.is_err().then_some(batch);
                    mailbox.result = result;
                    self.publish(&mut mailbox, DONE)?;
                }
                state @ (IDLE | DONE) => self.wait(state, Instant(u64::MAX))?,
                _ => return Err(Status::BAD_STATE),
            }
        }
    }
}

extern "C" fn entry(pointer: u64, _: u64) -> ! {
    let shared = unsafe { Arc::from_raw(pointer as *const Shared) };
    shared.exit(shared.serve());
    drop(shared);
    unsafe {
        let _ = axon_sys::thread_exit();
    }
    crate::fail()
}

#[derive(Clone)]
pub struct Queue(Arc<Shared>);

impl Queue {
    pub fn try_submit(&self, build: impl FnOnce() -> Batch) -> Result<bool, Status> {
        let mut mailbox = self.0.mailbox.lock();
        match self.0.state.load(Ordering::Acquire) {
            EXITED => return Err(mailbox.result.err().unwrap_or(Status::BAD_STATE)),
            READY | DONE => return Ok(false),
            IDLE => {}
            _ => return Err(Status::BAD_STATE),
        }
        mailbox.batch = Some(build());
        self.0.publish(&mut mailbox, READY)?;
        Ok(true)
    }

    pub fn finish(&self, wait: bool, dirty: &mut DirtyPages<PAGES>) -> Result<bool, Status> {
        let until = wait
            .then(crate::plugin_process::deadline)
            .transpose()?
            .map(|ipc_deadline| Instant(ipc_deadline.0.saturating_add(2_000_000_000)));
        self.finish_until(until, dirty)
    }

    fn finish_until(
        &self,
        until: Option<Instant>,
        dirty: &mut DirtyPages<PAGES>,
    ) -> Result<bool, Status> {
        if let Some(deadline) = until {
            match self.0.wait(READY, deadline) {
                Ok(()) | Err(Status::TIMED_OUT) => (),
                Err(error) => return Err(error),
            }
        }
        let mut mailbox = self.0.mailbox.lock();
        match self.0.state.load(Ordering::Acquire) {
            READY => Ok(false),
            DONE => {
                let result = mailbox.result;
                if let Some(batch) = mailbox.batch.take() {
                    dirty.restore(batch.dirty);
                }
                self.0.publish(&mut mailbox, IDLE)?;
                result.map(|_| true)
            }
            EXITED => Err(mailbox.result.err().unwrap_or(Status::BAD_STATE)),
            _ => Err(Status::BAD_STATE),
        }
    }

    pub fn completed(&self) -> u32 {
        self.0.completed.load(Ordering::Acquire)
    }
}

pub struct Thread {
    queue: Queue,
    thread: OwnedHandle,
}

impl Thread {
    pub fn start(process: Handle) -> Result<Self, Status> {
        Self::start_with(process, Arc::new(Shared::new()))
    }

    fn start_with(process: Handle, shared: Arc<Shared>) -> Result<Self, Status> {
        if STARTED.swap(true, Ordering::AcqRel) {
            return Err(Status::BAD_STATE);
        }
        let result = Self::launch(process, shared);
        if result.is_err() {
            STARTED.store(false, Ordering::Release);
        }
        result
    }

    fn launch(process: Handle, shared: Arc<Shared>) -> Result<Self, Status> {
        let name = b"tmp-writeback";
        unsafe {
            let thread = OwnedHandle::from_raw(axon_sys::thread_create(
                process,
                name.as_ptr() as u64,
                name.len() as u64,
            )?);
            let stack = core::ptr::addr_of_mut!(STACK.0).add(1) as u64;
            let pointer = Arc::into_raw(shared.clone());
            if let Err(error) = axon_sys::thread_start(
                thread.as_handle(),
                entry as *const () as u64,
                stack,
                pointer as u64,
                0,
            ) {
                drop(Arc::from_raw(pointer));
                return Err(error);
            }
            Ok(Self {
                queue: Queue(shared),
                thread,
            })
        }
    }

    pub fn queue(&self) -> Queue {
        self.queue.clone()
    }

    pub fn stop(self, runtime: &mut Runtime) -> Result<(), Status> {
        let shared = &self.queue.0;
        let deadline = crate::plugin_process::deadline()?;
        loop {
            shared.wait(READY, deadline)?;
            let mut mailbox = shared.mailbox.lock();
            match shared.state.load(Ordering::Acquire) {
                READY => continue,
                EXITED => break,
                _ => shared.publish(&mut mailbox, STOP)?,
            }
            break;
        }
        self.join(runtime, deadline)
    }

    fn join(&self, runtime: &mut Runtime, deadline: Instant) -> Result<(), Status> {
        let reactor = runtime.reactor();
        let signals = runtime.block_on(reactor.timeout(
            reactor.wait_signals(&self.thread, axon_abi::signals::TERMINATED),
            deadline,
        ))???;
        if signals & axon_abi::signals::TERMINATED == 0 {
            return Err(Status::BAD_STATE);
        }
        STARTED.store(false, Ordering::Release);
        self.queue.0.mailbox.lock().result
    }
}

pub fn test_exit(process: Handle, scope: Handle, runtime: &mut Runtime) -> Result<(), Status> {
    let worker = Thread::start(process)?;
    if worker.join(runtime, Instant(0)) != Err(Status::TIMED_OUT)
        || !matches!(Thread::start(process), Err(Status::BAD_STATE))
    {
        return Err(Status::BAD_STATE);
    }
    let queue = worker.queue();
    let shared = &queue.0;
    shared.publish(&mut shared.mailbox.lock(), READY)?;
    let mut returned = DirtyPages::new();
    if queue.finish(true, &mut returned) != Err(Status::NOT_FOUND)
        || shared.state.load(Ordering::Acquire) != EXITED
        || worker.stop(runtime) != Err(Status::NOT_FOUND)
        || queue.finish(false, &mut returned) != Err(Status::NOT_FOUND)
        || queue.completed() != 0
    {
        return Err(Status::BAD_STATE);
    }
    let mut files = axon_vfsd::tmpfs::Tmpfs::new(1);
    files.create("probe", &[0]).map_err(|_| Status::BAD_STATE)?;
    let source = Arc::new(unsafe { OwnedHandle::from_raw(axon_sys::vmo_create(scope, PAGE)?) });
    let batch = || Batch {
        source: source.clone(),
        file: files.entries()[0].data.clone(),
        len: 1,
        dirty: DirtyPages::new(),
    };
    if queue.try_submit(batch) != Err(Status::NOT_FOUND) || Arc::strong_count(&source) != 1 {
        return Err(Status::BAD_STATE);
    }
    let pending = Queue(Arc::new(Shared::new()));
    if !pending.try_submit(batch)?
        || pending.finish_until(Some(Instant(0)), &mut returned)?
        || pending.try_submit(batch)?
        || Arc::strong_count(&source) != 2
    {
        return Err(Status::BAD_STATE);
    }
    let replacement = Thread::start_with(process, pending.0.clone())?;
    if !pending.finish(true, &mut returned)? || pending.completed() != 1 {
        return Err(Status::BAD_STATE);
    }
    let first = replacement.queue();
    let second = replacement.queue();
    let mut dirty = DirtyPages::new();
    dirty.mark(1, 1);
    if !first.try_submit(batch)?
        || second.try_submit(|| Batch {
            dirty: core::mem::replace(&mut dirty, DirtyPages::new()),
            ..batch()
        })?
        || !dirty.pending()
        || !first.finish(true, &mut returned)?
        || !second.try_submit(|| Batch { dirty, ..batch() })?
        || second.finish(true, &mut returned) != Err(Status::BAD_STATE)
        || !returned.pending()
        || !first.try_submit(batch)?
        || !first.finish(true, &mut returned)?
        || first.completed() != 3
        || Arc::strong_count(&source) != 1
    {
        return Err(Status::BAD_STATE);
    }
    replacement.stop(runtime)?;
    Ok(())
}
