/// Nanoseconds since the kernel's boot-time monotonic epoch. This is not wall
/// time; callers use a trusted kernel clock sample for expiry comparisons.
/// A deadline expires at `now >= deadline`. Absence of a deadline is represented
/// separately (Option internally), so u64::MAX remains a finite instant.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Instant(pub u64);
