//! Failure boundaries for code the mobile apps reach.
//!
//! UniFFI already runs every exported call, and every poll of an exported
//! future, inside `catch_unwind`: a panic there reaches Kotlin as
//! `InternalException` and Swift as an internal `rustPanic` error, as long as
//! the library unwinds (`scripts/check_panic_unwind.py`). These helpers cover the rest:
//! work on other threads, joins of spawned tasks, native callbacks and poisoned
//! locks. They turn each failure into a typed error with a readable message,
//! and log it.
//!
//! Nothing here can stop an `abort()`, a panic while already panicking (a
//! panicking `Drop` of a panic payload or of a value dropped while unwinding
//! included), a segfault or an out-of-memory kill: those end the process before
//! Rust code can react.

use std::any::Any;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, MutexGuard};

use once_cell::sync::OnceCell;
use tokio::runtime::Runtime;
use tokio::task::JoinError;

static RUNTIME: OnceCell<Runtime> = OnceCell::new();

/// The shared Tokio runtime, created on first use.
pub(crate) fn runtime() -> Result<&'static Runtime, String> {
    init_runtime(&RUNTIME, Runtime::new)
}

/// Creates the runtime in `cell` with `build`. Tokio panics instead of
/// returning an error when the OS refuses its first worker thread, so a panic
/// is an error here too. A failed attempt leaves `cell` empty for the next call.
fn init_runtime(
    cell: &OnceCell<Runtime>,
    build: impl FnOnce() -> std::io::Result<Runtime>,
) -> Result<&Runtime, String> {
    cell.get_or_try_init(|| match catch_unwind(AssertUnwindSafe(build)) {
        Ok(built) => built.map_err(|e| e.to_string()),
        Err(payload) => Err(format!("panicked: {}", panic_message(payload.as_ref()))),
    })
    .map_err(|e| format!("Runtime error: failed to create the Tokio runtime: {e}"))
}

/// The text of a panic payload, for `panic!("...")` and `panic!("{x}")` alike.
pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Describes why a spawned task produced no result.
pub(crate) fn join_error_message(error: JoinError) -> String {
    if error.is_cancelled() {
        "Runtime error: task was cancelled".to_string()
    } else if error.is_panic() {
        format!(
            "Runtime error: task panicked: {}",
            panic_message(error.into_panic().as_ref())
        )
    } else {
        format!("Runtime error: {error}")
    }
}

/// Maps the outcome of awaiting a `JoinHandle` whose task returns a `Result`.
pub(crate) trait JoinOutcome<T, E> {
    /// Keeps the task's own result; a panic or cancellation becomes the error
    /// `on_failure` builds from a message.
    fn or_task_error(self, on_failure: impl FnOnce(String) -> E) -> Result<T, E>;
}

impl<T, E> JoinOutcome<T, E> for Result<Result<T, E>, JoinError> {
    fn or_task_error(self, on_failure: impl FnOnce(String) -> E) -> Result<T, E> {
        match self {
            Ok(result) => result,
            Err(error) => {
                let message = join_error_message(error);
                log::error!("{message}");
                Err(on_failure(message))
            }
        }
    }
}

/// Maps the outcome of awaiting a `JoinHandle` whose task returns a plain value.
pub(crate) trait JoinValue<T> {
    /// Keeps the task's value; a panic or cancellation is logged and yields
    /// `fallback`.
    fn or_logged(self, fallback: T) -> T;
}

impl<T> JoinValue<T> for Result<T, JoinError> {
    fn or_logged(self, fallback: T) -> T {
        self.unwrap_or_else(|error| {
            log::error!("{}", join_error_message(error));
            fallback
        })
    }
}

/// Runs `future` on the shared runtime and waits for it. A panic in the task,
/// its cancellation or a runtime that cannot start becomes `on_failure(message)`.
pub(crate) async fn run_on_runtime<F, T, E>(
    future: F,
    on_failure: impl FnOnce(String) -> E,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
{
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(message) => {
            log::error!("{message}");
            return Err(on_failure(message));
        }
    };
    runtime.spawn(future).await.or_task_error(on_failure)
}

/// Runs `future` on the shared runtime for a call that returns a plain value.
/// A failure is logged and yields `fallback`.
pub(crate) async fn run_on_runtime_or<F, T>(future: F, fallback: T) -> T
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    match runtime() {
        Ok(runtime) => runtime.spawn(future).await.or_logged(fallback),
        Err(message) => {
            log::error!("{message}");
            fallback
        }
    }
}

/// Runs `task` on Tokio's blocking pool and waits for it. The task's own result
/// is returned untouched. A panic in the task becomes
/// `on_failure("<task_name> task panicked: <message>")`, and a task the runtime
/// dropped before it ran becomes `on_failure("<task_name> task was cancelled")`.
///
/// The panic is caught inside the task, so it never reaches the pool's thread.
/// Must be called from within a Tokio runtime, like `spawn_blocking` itself.
pub(crate) async fn run_blocking<T, E, F>(
    task_name: &str,
    task: F,
    on_failure: impl FnOnce(String) -> E,
) -> Result<T, E>
where
    F: FnOnce() -> Result<T, E> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
{
    let joined = tokio::task::spawn_blocking(move || {
        catch_unwind(AssertUnwindSafe(task)).map_err(|payload| panic_message(payload.as_ref()))
    })
    .await;

    let message = match joined {
        Ok(Ok(result)) => return result,
        Ok(Err(panic)) => format!("{task_name} task panicked: {panic}"),
        Err(error) if error.is_cancelled() => format!("{task_name} task was cancelled"),
        Err(error) if error.is_panic() => format!(
            "{task_name} task panicked: {}",
            panic_message(error.into_panic().as_ref())
        ),
        Err(error) => format!("{task_name} task failed: {error}"),
    };
    log::error!("{message}");
    Err(on_failure(message))
}

/// Runs `task` and turns a panic in it into `on_panic(message)`.
pub(crate) fn catch_panic<T, E>(
    task: impl FnOnce() -> Result<T, E>,
    on_panic: impl FnOnce(String) -> E,
) -> Result<T, E> {
    catch_unwind(AssertUnwindSafe(task)).unwrap_or_else(|payload| {
        let message = format!("panicked: {}", panic_message(payload.as_ref()));
        log::error!("{message}");
        Err(on_panic(message))
    })
}

/// Locks `mutex`, taking it over when an earlier holder panicked. Use it only
/// where the guarded data stays valid after an interrupted update, for example
/// a SQLite connection, which rolls back an unfinished transaction.
pub(crate) fn lock_or_recover<'a, T>(mutex: &'a Mutex<T>, name: &str) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        log::warn!("{name} lock was poisoned by a panic; recovering it");
        mutex.clear_poison();
        poisoned.into_inner()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Debug, PartialEq)]
    struct Failure(String);

    #[test]
    fn init_runtime_turns_a_startup_panic_into_an_error_and_retries() {
        let cell = OnceCell::new();

        let panicked = init_runtime(&cell, || panic!("OS can't spawn worker thread"));
        assert_eq!(
            panicked.err().as_deref(),
            Some("Runtime error: failed to create the Tokio runtime: panicked: OS can't spawn worker thread")
        );
        assert!(cell.get().is_none());

        let failed = init_runtime(&cell, || Err(std::io::Error::other("no threads")));
        assert_eq!(
            failed.err().as_deref(),
            Some("Runtime error: failed to create the Tokio runtime: no threads")
        );
        assert!(cell.get().is_none());

        assert!(
            init_runtime(&cell, || tokio::runtime::Builder::new_current_thread()
                .build())
            .is_ok()
        );
        assert!(cell.get().is_some());
    }

    #[test]
    fn panic_message_reads_str_and_string_payloads() {
        let payload = catch_unwind(|| panic!("plain")).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "plain");

        let value = 7;
        let payload = catch_unwind(|| panic!("formatted {value}")).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "formatted 7");

        let payload = catch_unwind(|| std::panic::panic_any(42_u8)).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "unknown panic payload");
    }

    #[tokio::test]
    async fn run_on_runtime_keeps_the_task_result() {
        let ok: Result<u8, Failure> = run_on_runtime(async { Ok(5) }, Failure).await;
        assert_eq!(ok, Ok(5));

        let err: Result<u8, Failure> =
            run_on_runtime(async { Err(Failure("own".into())) }, Failure).await;
        assert_eq!(err, Err(Failure("own".into())));
    }

    #[tokio::test]
    async fn run_on_runtime_turns_a_panic_into_an_error() {
        let result: Result<u8, Failure> =
            run_on_runtime(async { panic!("task blew up") }, Failure).await;
        assert_eq!(
            result,
            Err(Failure("Runtime error: task panicked: task blew up".into()))
        );
    }

    #[tokio::test]
    async fn or_task_error_reports_a_cancelled_task() {
        let handle = runtime()
            .unwrap()
            .spawn(async { std::future::pending::<Result<u8, Failure>>().await });
        handle.abort();
        let result = handle.await.or_task_error(Failure);
        assert_eq!(
            result,
            Err(Failure("Runtime error: task was cancelled".into()))
        );
    }

    #[tokio::test]
    async fn run_on_runtime_or_returns_the_fallback_after_a_panic() {
        assert!(run_on_runtime_or(async { true }, false).await);
        assert!(!run_on_runtime_or(async { panic!("boom") }, false).await);
        let none: Option<u8> = run_on_runtime_or(async { panic!("boom") }, None).await;
        assert_eq!(none, None);
    }

    #[tokio::test]
    async fn run_blocking_keeps_the_task_result() {
        let ok: Result<u8, Failure> = run_blocking("probe", || Ok(5), Failure).await;
        assert_eq!(ok, Ok(5));

        let err: Result<u8, Failure> =
            run_blocking("probe", || Err(Failure("own".into())), Failure).await;
        assert_eq!(err, Err(Failure("own".into())));
    }

    #[tokio::test]
    async fn run_blocking_turns_a_panic_into_an_error() {
        let result: Result<u8, Failure> =
            run_blocking("probe", || panic!("blocking blew up"), Failure).await;
        assert_eq!(
            result,
            Err(Failure("probe task panicked: blocking blew up".into()))
        );

        let value = 3;
        let result: Result<u8, Failure> =
            run_blocking("probe", move || panic!("formatted {value}"), Failure).await;
        assert_eq!(
            result,
            Err(Failure("probe task panicked: formatted 3".into()))
        );
    }

    #[test]
    fn catch_panic_turns_a_panic_into_an_error() {
        let ok: Result<u8, Failure> = catch_panic(|| Ok(1), Failure);
        assert_eq!(ok, Ok(1));
        let err: Result<u8, Failure> = catch_panic(|| panic!("inside"), Failure);
        assert_eq!(err, Err(Failure("panicked: inside".into())));
    }

    #[test]
    fn lock_or_recover_takes_over_a_poisoned_lock() {
        let mutex = Arc::new(Mutex::new(1));
        let holder = Arc::clone(&mutex);
        let _ = std::thread::spawn(move || {
            let _guard = holder.lock().unwrap();
            panic!("poison it");
        })
        .join();
        assert!(mutex.is_poisoned());

        *lock_or_recover(&mutex, "test") += 1;
        assert!(!mutex.is_poisoned());
        assert_eq!(*mutex.lock().unwrap(), 2);
    }
}
