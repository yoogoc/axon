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
                self.dirty.flush(|index, generation| {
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
                            .map_err(|_| Status::BAD_STATE)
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
                    result
                })?;
                Ok(self.dirty.pending())
            })?;
            Ok(worker.pending())
        })?;
        worker.shutdown()
    }
}

struct Shared {
    state: AtomicU32,
    batch: Mutex<Option<Batch>>,
    result: Mutex<Result<(), Status>>,
    failure: Mutex<Option<Status>>,
    completed: AtomicU32,
}

impl Shared {
    fn publish(&self, state: u32) -> Result<(), Status> {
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

    fn latch_failure(&self, error: Status) {
        *self.failure.lock() = Some(error);
        self.batch.lock().take();
        *self.result.lock() = Err(error);
    }

    fn exited_error(&self) -> Status {
        self.batch.lock().take();
        self.failure.lock().unwrap_or(Status::BAD_STATE)
    }

    fn serve(&self) -> Result<(), Status> {
        let mut scratch = [0; PAGE as usize];
        loop {
            match self.state.load(Ordering::Acquire) {
                STOP => return Ok(()),
                READY => {
                    let mut batch = self.batch.lock().take().ok_or(Status::BAD_STATE)?;
                    let result = batch.flush(&mut scratch);
                    if result.is_ok() {
                        self.completed.fetch_add(1, Ordering::Relaxed);
                    }
                    drop(batch);
                    *self.result.lock() = result;
                    self.publish(DONE)?;
                }
                state @ (IDLE | DONE) => self.wait(state, Instant(u64::MAX))?,
                _ => return Err(Status::BAD_STATE),
            }
        }
    }
}

extern "C" fn entry(pointer: u64, _: u64) -> ! {
    let shared = unsafe { Arc::from_raw(pointer as *const Shared) };
    if let Err(error) = shared.serve() {
        shared.latch_failure(error);
    }
    let _ = shared.publish(EXITED);
    drop(shared);
    unsafe {
        let _ = axon_sys::thread_exit();
    }
    crate::fail()
}

#[derive(Clone)]
pub struct Queue(Arc<Shared>);

impl Queue {
    pub fn submit(&self, batch: Batch) -> Result<(), Status> {
        match self.0.state.load(Ordering::Acquire) {
            EXITED => return Err(self.0.exited_error()),
            IDLE => {}
            _ => return Err(Status::BAD_STATE),
        }
        *self.0.batch.lock() = Some(batch);
        self.0.publish(READY)
    }

    pub fn finish(&self, wait: bool) -> Result<bool, Status> {
        if wait {
            self.0.wait(READY, crate::plugin_process::deadline()?)?;
        }
        match self.0.state.load(Ordering::Acquire) {
            READY => Ok(false),
            DONE => {
                let result = *self.0.result.lock();
                self.0.publish(IDLE)?;
                result.map(|_| true)
            }
            EXITED => Err(self.0.exited_error()),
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
        if STARTED.swap(true, Ordering::AcqRel) {
            return Err(Status::BAD_STATE);
        }
        let result = Self::launch(process);
        if result.is_err() {
            STARTED.store(false, Ordering::Release);
        }
        result
    }

    fn launch(process: Handle) -> Result<Self, Status> {
        let shared = Arc::new(Shared {
            state: AtomicU32::new(IDLE),
            batch: Mutex::new(None),
            result: Mutex::new(Ok(())),
            failure: Mutex::new(None),
            completed: AtomicU32::new(0),
        });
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
        shared.wait(READY, deadline)?;
        if shared.state.load(Ordering::Acquire) != EXITED {
            shared.publish(STOP)?;
        }
        let reactor = runtime.reactor();
        let wait_result = runtime.block_on(reactor.timeout(
            reactor.wait_signals(&self.thread, axon_abi::signals::TERMINATED),
            deadline,
        ));
        STARTED.store(false, Ordering::Release);
        wait_result???;
        let result = *shared.result.lock();
        result
    }
}
