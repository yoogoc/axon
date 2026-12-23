use core::{
    future::{Future, poll_fn},
    pin::pin,
    task::Poll,
};

pub enum Either<A, B> {
    First(A),
    Second(B),
}

/// Poll in source order. Both futures, including the losing registration,
/// are dropped before the caller receives the winning value.
pub async fn select<A: Future, B: Future>(a: A, b: B) -> Either<A::Output, B::Output> {
    let mut a = pin!(a);
    let mut b = pin!(b);
    poll_fn(|cx| {
        if let Poll::Ready(value) = a.as_mut().poll(cx) {
            return Poll::Ready(Either::First(value));
        }
        b.as_mut().poll(cx).map(Either::Second)
    })
    .await
}

/// Await the first ready branch, preferring earlier branches on ties.
/// Expressions are evaluated once. Handlers run after all futures are dropped.
///
/// ```
/// # async fn example() {
/// let n = axon_rt::select! {
///     n = async { 42 } => n,
///     _ = core::future::pending::<()>() => 0,
/// };
/// assert_eq!(n, 42);
/// # }
/// ```
#[macro_export]
macro_rules! select {
    (@race $last:expr) => { $last };
    (@race $first:expr, $($rest:expr),+) => {
        $crate::executor::select($first, $crate::select!(@race $($rest),+))
    };
    (@handle $value:ident; $pat:pat = $body:expr) => {{
        let $pat = $value;
        $body
    }};
    (@handle $value:ident; $pat:pat = $body:expr, $($rest:tt)+) => {
        match $value {
            $crate::executor::Either::First($pat) => $body,
            $crate::executor::Either::Second(tail) => $crate::select!(@handle tail; $($rest)+),
        }
    };
    ($($pat:pat = $future:expr => $body:expr),+ $(,)?) => {{
        let winner = $crate::select!(@race $($future),+).await;
        $crate::select!(@handle winner; $($pat = $body),+)
    }};
}

#[cfg(test)]
mod tests {
    use crate::executor::Executor;
    use core::{cell::Cell, future::pending};

    #[test]
    fn drops_losers_before_handler_and_prefers_first_ready() {
        struct Guard<'a>(&'a Cell<bool>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let dropped = Cell::new(false);
        let guard = Guard(&dropped);
        let race = async {
            crate::select! {
                _ = async move { let _guard = guard; pending::<()>().await } => 0,
                (a, b) = async { (3, 4) } => { assert!(dropped.get()); a + b },
                text = async { "last" } => text.len(),
            }
        };
        assert_eq!(Executor::new().drive(race, |_| panic!()), Ok(7));
    }
}
