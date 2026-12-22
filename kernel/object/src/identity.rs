use axon_abi::{Koid, Status};
use core::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(1);

fn take(counter: &AtomicU64) -> Result<Koid, Status> {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(1)
        })
        .map(|id| Koid::from_raw(id).expect("zero object ID"))
        .map_err(|_| Status::NO_RESOURCES)
}
pub(crate) fn next() -> Result<Koid, Status> {
    take(&NEXT)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exhaustion_never_wraps_or_reuses_an_identity() {
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(take(&counter).unwrap().as_raw(), u64::MAX - 1);
        assert_eq!(take(&counter), Err(Status::NO_RESOURCES));
        assert_eq!(take(&counter), Err(Status::NO_RESOURCES));
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
    }
}
