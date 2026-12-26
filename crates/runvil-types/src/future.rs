use std::future::Future;
use std::pin::Pin;

/// An asynchronous operation that produces a value of type `T` when you await
/// it.
///
/// Return `Box::pin(async move { ... })` when implementing a method such as
/// [`InferenceBroker::infer`](crate::InferenceBroker::infer). The future stays
/// pinned in its allocation and can move between threads. It can borrow data
/// for `'a`. A broker requires `'static`, so its future must not borrow
/// short-lived data.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
