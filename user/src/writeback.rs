use axon_abi::Status;

const RETRIES: u8 = 3;
const DRAIN_ROUNDS: usize = 8;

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
        self.generations[index] = generation;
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
