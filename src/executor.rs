//! The sync-to-async bridge shared by every animist backend: a dedicated
//! thread running one current-thread tokio runtime, fed over a std channel.
//!
//! argosy's [`crate::index::EmbeddingProvider`] and
//! [`crate::decision::DecisionProvider`] are sync and are called from plain
//! threads or tokio's blocking pool — neither can `block_on` (the MCP runtime
//! is multi-threaded and `Handle::block_on` panics inside it), and a runtime
//! per call would drop the remote connection pool after every request.

use std::fmt;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::mpsc;

/// A boxed future run to completion on the executor thread.
pub(crate) type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// A unit of work for the executor thread: drives one future on the runtime
/// and answers through its captured reply channel.
type Task = Box<dyn FnOnce(&tokio::runtime::Runtime) + Send>;

/// An executor-level failure: the job itself never ran to completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecutorError {
    /// The executor thread stopped before or during the job.
    Stopped,
    /// The executor thread could not be started.
    Unavailable,
    /// A job panicked on the executor thread; the thread itself keeps serving.
    Panicked,
}

impl fmt::Display for ExecutorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => {
                f.write_str("the animist executor thread stopped; restart argosy and retry")
            }
            Self::Unavailable => f.write_str("the animist executor thread could not be started"),
            Self::Panicked => {
                f.write_str("the animist backend panicked while running a job; retry the operation")
            }
        }
    }
}

struct Executor {
    tasks: mpsc::Sender<Task>,
}

impl Executor {
    /// Spawns the runtime thread; the process-global executor is created
    /// once through [`executor`].
    fn spawn() -> std::io::Result<Self> {
        let (tasks, receiver) = mpsc::channel::<Task>();
        std::thread::Builder::new()
            .name("argosy-animist".into())
            .spawn(move || Self::serve(receiver))?;
        Ok(Self { tasks })
    }

    /// The thread body: drives one task at a time to completion on a
    /// current-thread runtime, so a dropped future never outlives its reply.
    fn serve(receiver: mpsc::Receiver<Task>) {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            // Nothing can run: dropping `receiver` fails every caller fast.
            return;
        };
        for task in receiver {
            task(&runtime);
        }
    }

    /// Runs `job` on the executor thread, blocking the caller until it
    /// completes; a dropped reply means the executor stopped mid-job. The
    /// job's own outcome is `T` — callers box a `Result` to fold their
    /// failure in.
    fn run<T: Send + 'static>(&self, job: BoxFuture<T>) -> Result<T, ExecutorError> {
        let (reply, replies) = mpsc::channel();
        let task: Task = Box::new(move |runtime| {
            // A panicking job must not take the executor down with it.
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(job)))
                    .map(Ok)
                    .unwrap_or_else(|_| Err(ExecutorError::Panicked));
            let _ = reply.send(outcome);
        });
        self.tasks.send(task).map_err(|_| ExecutorError::Stopped)?;
        replies.recv().map_err(|_| ExecutorError::Stopped)?
    }
}

/// The process-global executor, started on the first job.
fn executor() -> Result<&'static Executor, ExecutorError> {
    static EXECUTOR: OnceLock<std::io::Result<Executor>> = OnceLock::new();
    match EXECUTOR.get_or_init(Executor::spawn) {
        Ok(executor) => Ok(executor),
        Err(_) => Err(ExecutorError::Unavailable),
    }
}

/// Runs one job on the executor thread, blocking the caller until it
/// completes.
pub(crate) fn run<T: Send + 'static>(job: BoxFuture<T>) -> Result<T, ExecutorError> {
    match executor() {
        Ok(executor) => executor.run(job),
        Err(err) => Err(err),
    }
}

/// Non-Apple hosts run tract's CPU runtime with the multithread matmul
/// executor (animist does not set it); once per process, before the first
/// model loads. Only the embedding loader calls it; every feature that
/// compiles this module also brings `tract-linalg`.
#[cfg(feature = "default-index")]
pub(crate) fn prepare_tract_cpu() {
    // Apple Silicon runs Metal, where the CPU matmul executor is irrelevant.
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return;
    }
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);
        tract_linalg::multithread::set_default_executor(
            tract_linalg::multithread::Executor::multithread(threads),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_serves_concurrent_callers_and_survives_a_panicking_job() {
        let handles: Vec<_> = (0..8)
            .map(|n| {
                std::thread::spawn(move || {
                    // Jobs carry their own output type, like client construction does.
                    let job: BoxFuture<f32> = Box::pin(async move { n as f32 });
                    run(job).unwrap()
                })
            })
            .collect();
        for (n, handle) in handles.into_iter().enumerate() {
            assert_eq!(handle.join().unwrap(), n as f32);
        }

        // A panicking job is reported (the test's stderr shows its panic), and
        // the executor keeps serving.
        let job: BoxFuture<()> = Box::pin(async move { panic!("boom") });
        let failure = run(job).unwrap_err();
        assert!(matches!(failure, ExecutorError::Panicked), "{failure:?}");
        assert!(
            run(Box::pin(async {})).is_ok(),
            "the thread survives a panicking job"
        );
    }

    #[test]
    fn a_stopped_executor_is_refused_with_an_actionable_error() {
        let (tasks, receiver) = mpsc::channel::<Task>();
        drop(receiver);
        let stopped = Executor { tasks };
        let job: BoxFuture<()> = Box::pin(async {});
        let failure = stopped.run(job).unwrap_err();
        assert!(matches!(failure, ExecutorError::Stopped));
        assert!(
            failure.to_string().contains("executor thread stopped"),
            "{failure}"
        );
    }
}
