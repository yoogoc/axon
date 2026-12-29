use axon_abi::Status;

const RETRIES: u8 = 3;
const DRAIN_ROUNDS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    Running,
    Draining,
    Stopped,
    Failed(Status),
}

pub struct LifecycleController {
    state: Lifecycle,
}

pub struct WritebackWorker {
    lifecycle: LifecycleController,
    pending: bool,
    running: bool,
}

impl WritebackWorker {
    pub const fn new() -> Self {
        Self {
            lifecycle: LifecycleController::new(),
            pending: false,
            running: false,
        }
    }

    pub fn state(&self) -> Lifecycle {
        self.lifecycle.state()
    }

    pub fn pending(&self) -> bool {
        self.pending
    }

    pub fn running(&self) -> bool {
        self.running
    }

    pub fn wake(&mut self) -> Result<(), Status> {
        self.lifecycle.ensure_running()?;
        self.pending = true;
        Ok(())
    }

    pub fn begin(&mut self) -> Result<bool, Status> {
        if self.state() != Lifecycle::Draining {
            self.lifecycle.ensure_running()?;
        }
        if self.running || !self.pending {
            return Ok(false);
        }
        self.pending = false;
        self.running = true;
        Ok(true)
    }

    pub fn finish(&mut self, result: Result<bool, Status>) -> Result<(), Status> {
        if !self.running {
            return Err(Status::BAD_STATE);
        }
        self.running = false;
        match result {
            Ok(dirty) => {
                if dirty {
                    self.pending = true;
                }
                Ok(())
            }
            Err(error) => Err(self.lifecycle.fail(error)),
        }
    }

    pub fn run_once(
        &mut self,
        operation: impl FnOnce() -> Result<bool, Status>,
    ) -> Result<bool, Status> {
        if !self.begin()? {
            return Ok(false);
        }
        let result = operation();
        self.finish(result)?;
        Ok(true)
    }

    pub fn shutdown(&mut self) -> Result<(), Status> {
        self.lifecycle.begin_shutdown()?;
        if self.running() || self.pending() {
            return Err(Status::SHOULD_WAIT);
        }
        self.lifecycle.complete()
    }
}

impl LifecycleController {
    pub const fn new() -> Self {
        Self {
            state: Lifecycle::Running,
        }
    }

    pub fn state(&self) -> Lifecycle {
        self.state
    }

    pub fn begin_shutdown(&mut self) -> Result<(), Status> {
        match self.state {
            Lifecycle::Running => {
                self.state = Lifecycle::Draining;
                Ok(())
            }
            Lifecycle::Draining | Lifecycle::Stopped => Ok(()),
            Lifecycle::Failed(error) => Err(error),
        }
    }

    pub fn complete(&mut self) -> Result<(), Status> {
        match self.state {
            Lifecycle::Draining => {
                self.state = Lifecycle::Stopped;
                Ok(())
            }
            Lifecycle::Stopped => Ok(()),
            Lifecycle::Running => Err(Status::BAD_STATE),
            Lifecycle::Failed(error) => Err(error),
        }
    }

    pub fn fail(&mut self, error: Status) -> Status {
        self.state = Lifecycle::Failed(error);
        error
    }

    pub fn ensure_running(&self) -> Result<(), Status> {
        match self.state {
            Lifecycle::Running => Ok(()),
            Lifecycle::Draining | Lifecycle::Stopped => Err(Status::BAD_STATE),
            Lifecycle::Failed(error) => Err(error),
        }
    }
}

pub struct DirtyPages<const COUNT: usize> {
    generations: [u64; COUNT],
    failures: [u8; COUNT],
}

impl<const COUNT: usize> DirtyPages<COUNT> {
    pub fn new() -> Self {
        Self {
            generations: [0; COUNT],
            failures: [0; COUNT],
        }
    }

    pub fn mark(&mut self, index: usize, generation: u64) {
        if self.generations[index] != generation {
            self.generations[index] = generation;
            self.failures[index] = 0;
        }
    }

    pub fn restore(&mut self, failed: Self) {
        for (index, generation) in failed.generations.into_iter().enumerate() {
            if self.generations[index] == 0 {
                self.generations[index] = generation;
                self.failures[index] = failed.failures[index];
            }
        }
    }

    pub fn flush(
        &mut self,
        mut attempt: impl FnMut(usize, u64) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let mut failure = None;
        for (index, generation) in self.generations.iter_mut().enumerate() {
            if *generation == 0 {
                continue;
            }
            match attempt(index, *generation) {
                Ok(()) => {
                    *generation = 0;
                    self.failures[index] = 0;
                }
                Err(error @ (Status::SHOULD_WAIT | Status::NO_MEMORY | Status::TIMED_OUT)) => {
                    self.failures[index] = self.failures[index].saturating_add(1);
                    if self.failures[index] > RETRIES {
                        failure.get_or_insert(error);
                    }
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub fn pending(&self) -> bool {
        self.generations.iter().any(|generation| *generation != 0)
    }
}

pub fn drain(mut round: impl FnMut() -> Result<bool, Status>) -> Result<(), Status> {
    for _ in 0..DRAIN_ROUNDS {
        if !round()? {
            return Ok(());
        }
    }
    Err(Status::SHOULD_WAIT)
}
