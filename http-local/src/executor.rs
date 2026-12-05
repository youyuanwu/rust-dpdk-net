/// Hyper executor that supports `!Send` futures using Tokio local tasks.
///
/// Execution requires an active Tokio `LocalSet` or local runtime.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalExecutor;

impl<F> hyper::rt::Executor<F> for LocalExecutor
where
    F: std::future::Future + 'static,
    F::Output: 'static,
{
    fn execute(&self, future: F) {
        tokio::task::spawn_local(future);
    }
}
