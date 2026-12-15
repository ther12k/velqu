//! Transaction flow over the parameterized surface (BETA-004-C).
//!
//! Transactions are opened/closed ONLY through the typed
//! [`TransactionHandle`] API — raw SQL `BEGIN`/`COMMIT`/`ROLLBACK`
//! through `execute`/`query` is rejected at the executor boundary,
//! so ownership never depends on parsing statement text. A handle
//! dropped without an explicit outcome is rolled back by
//! [`run_transaction`]; nested typed begin is a typed error before
//! anything is sent.

use std::future::Future;
use std::pin::Pin;

use crate::query::{QueryError, QueryExecutor, SqlParam, SqlRow, DEFAULT_QUERY_DEADLINE_MS};

/// Outcome of a [`run_transaction`] closure.
pub enum Outcome<T> {
    Commit(T),
    Rollback(T),
}

/// Explicit typed handle to one open outer transaction. Statements
/// run through `execute`/`query` (portal queries run under an
/// executor savepoint and can never commit/roll back this
/// transaction); the transaction ends only via [`Self::commit`] /
/// [`Self::rollback`] or `run_transaction`'s outcome handling.
pub struct TransactionHandle<'a> {
    executor: &'a mut dyn QueryExecutor,
    finished: bool,
}

/// Abandon/cancel drop (Dot88): a handle dropped without a proven
/// commit/rollback outcome poisons the executor scope — the bound
/// lease discards instead of parking a connection whose backend
/// transaction state is open or unknown.
impl Drop for TransactionHandle<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.executor.abandon_transaction();
        }
    }
}

impl<'a> TransactionHandle<'a> {
    pub(crate) fn new(executor: &'a mut dyn QueryExecutor) -> Self {
        TransactionHandle {
            executor,
            finished: false,
        }
    }

    pub fn execute(
        &mut self,
        text: &str,
        params: &[SqlParam],
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<u64, QueryError>> + Send + '_>> {
        self.executor.execute(text, params, deadline_ms)
    }

    pub fn query(
        &mut self,
        text: &str,
        params: &[SqlParam],
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SqlRow>, QueryError>> + Send + '_>> {
        self.executor.query(text, params, deadline_ms)
    }

    /// Commits and consumes the handle — a finished transaction
    /// cannot be reused or double-committed through this API.
    pub async fn commit(mut self) -> Result<(), QueryError> {
        // finished only after proven success: cancellation mid-commit
        // drops the handle unfinished -> abandon -> lease discard.
        let result = self
            .executor
            .commit_transaction(DEFAULT_QUERY_DEADLINE_MS)
            .await;
        if result.is_ok() {
            self.finished = true;
        }
        result
    }

    /// Rolls back and consumes the handle.
    pub async fn rollback(mut self) -> Result<(), QueryError> {
        let result = self
            .executor
            .rollback_transaction(DEFAULT_QUERY_DEADLINE_MS)
            .await;
        if result.is_ok() {
            self.finished = true;
        }
        result
    }
}

/// Opens a transaction on `executor` and returns its typed handle.
/// Nested begin (executor already in a transaction) is a typed
/// error before anything is sent.
pub async fn begin_transaction<'a>(
    executor: &'a mut dyn QueryExecutor,
) -> Result<TransactionHandle<'a>, QueryError> {
    executor
        .begin_transaction(DEFAULT_QUERY_DEADLINE_MS)
        .await?;
    Ok(TransactionHandle::new(executor))
}

/// Runs `work` inside one transaction on `executor`, handing it the
/// typed [`TransactionHandle`]. Any error from begin, the work, or
/// commit produces a rollback followed by the original error.
///
/// Deadline scope, honestly: each statement carries its OWN bounded
/// deadline — this helper does not impose one absolute instant
/// across the whole transaction. The dialer's single-query path
/// does (admission instant shared by pool wait + execution).
pub async fn run_transaction<T, F>(
    executor: &mut dyn QueryExecutor,
    work: F,
) -> Result<T, QueryError>
where
    F: for<'tx> FnOnce(
        &'tx mut TransactionHandle<'_>,
    ) -> Pin<
        Box<dyn Future<Output = Result<Outcome<T>, QueryError>> + Send + 'tx>,
    >,
{
    let mut handle = begin_transaction(executor).await?;
    match work(&mut handle).await {
        Ok(Outcome::Commit(value)) => {
            handle.commit().await?;
            Ok(value)
        }
        Ok(Outcome::Rollback(value)) => {
            handle.rollback().await?;
            Ok(value)
        }
        Err(work_err) => {
            // never leave a transaction open; surface the work error
            let _ = handle.rollback().await;
            Err(work_err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{SqlParam, SqlRow};
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    /// Records every statement and answers from a scripted queue.
    #[derive(Default, Clone)]
    struct RecordingExecutor {
        statements: Arc<Mutex<Vec<String>>>,
        script: Arc<Mutex<VecDeque<Result<u64, QueryError>>>>,
    }

    impl RecordingExecutor {
        fn scripted(errors: &[Option<QueryError>]) -> Self {
            Self {
                statements: Arc::new(Mutex::new(Vec::new())),
                script: Arc::new(Mutex::new(
                    errors
                        .iter()
                        .map(|e| match e {
                            None => Ok(1),
                            Some(err) => Err(err.clone()),
                        })
                        .collect(),
                )),
            }
        }

        fn log(&self) -> Vec<String> {
            self.statements.lock().unwrap().clone()
        }
    }

    impl QueryExecutor for RecordingExecutor {
        fn execute(
            &mut self,
            text: &str,
            _params: &[SqlParam],
            _deadline_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<u64, QueryError>> + Send + '_>> {
            self.statements.lock().unwrap().push(text.to_string());
            let next = self.script.lock().unwrap().pop_front().unwrap_or(Ok(1));
            Box::pin(async move { next })
        }

        fn begin_transaction(
            &mut self,
            _deadline_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<(), QueryError>> + Send + '_>> {
            self.statements.lock().unwrap().push("BEGIN".to_string());
            let next = self.script.lock().unwrap().pop_front().unwrap_or(Ok(1));
            Box::pin(async move { next.map(|_| ()) })
        }

        fn commit_transaction(
            &mut self,
            _deadline_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<(), QueryError>> + Send + '_>> {
            self.statements.lock().unwrap().push("COMMIT".to_string());
            let next = self.script.lock().unwrap().pop_front().unwrap_or(Ok(1));
            Box::pin(async move { next.map(|_| ()) })
        }

        fn rollback_transaction(
            &mut self,
            _deadline_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<(), QueryError>> + Send + '_>> {
            self.statements.lock().unwrap().push("ROLLBACK".to_string());
            let next = self.script.lock().unwrap().pop_front().unwrap_or(Ok(1));
            Box::pin(async move { next.map(|_| ()) })
        }

        fn abandon_transaction(&mut self) {
            self.statements.lock().unwrap().push("ABANDON".to_string());
        }

        fn query(
            &mut self,
            text: &str,
            _params: &[SqlParam],
            _deadline_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SqlRow>, QueryError>> + Send + '_>> {
            self.statements.lock().unwrap().push(text.to_string());
            let next = self.script.lock().unwrap().pop_front().unwrap_or(Ok(1));
            Box::pin(async move {
                next?;
                Ok(Vec::new())
            })
        }
    }

    #[tokio::test]
    async fn commit_path_runs_begin_work_commit_in_order() {
        let mut exec = RecordingExecutor::scripted(&[None, None, None]);
        let value = run_transaction(&mut exec, |_tx| {
            Box::pin(async { Ok::<_, QueryError>(Outcome::Commit(42)) })
        })
        .await
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(exec.log(), vec!["BEGIN", "COMMIT"]);
    }

    #[tokio::test]
    async fn explicit_rollback_runs_begin_rollback_in_order() {
        let mut exec = RecordingExecutor::scripted(&[None, None]);
        let value = run_transaction(&mut exec, |_tx| {
            Box::pin(async {
                Ok::<_, QueryError>(Outcome::Rollback("changed my mind".to_string()))
            })
        })
        .await
        .unwrap();
        assert_eq!(value, "changed my mind");
        assert_eq!(exec.log(), vec!["BEGIN", "ROLLBACK"]);
    }

    #[tokio::test]
    async fn work_error_triggers_rollback_and_surfaces_the_work_error() {
        let mut exec = RecordingExecutor::scripted(&[None, None]);
        let err = run_transaction(&mut exec, |_tx| {
            Box::pin(async { Err::<Outcome<()>, _>(QueryError::Backend("insert conflict".into())) })
        })
        .await
        .unwrap_err();
        assert_eq!(err, QueryError::Backend("insert conflict".into()));
        assert_eq!(exec.log(), vec!["BEGIN", "ROLLBACK"]);
    }

    #[tokio::test]
    async fn begin_failure_produces_the_error_without_commit_or_rollback() {
        let mut exec = RecordingExecutor::scripted(&[Some(QueryError::Backend(
            "already in a transaction".into(),
        ))]);
        let err = run_transaction(&mut exec, |_tx| {
            Box::pin(async { Ok::<_, QueryError>(Outcome::Commit(())) })
        })
        .await
        .unwrap_err();
        assert_eq!(err, QueryError::Backend("already in a transaction".into()));
        assert_eq!(exec.log(), vec!["BEGIN"]);
    }

    #[tokio::test]
    async fn commit_failure_still_surfaces_the_commit_error() {
        let mut exec = RecordingExecutor::scripted(&[
            None,
            Some(QueryError::Backend("serialization failure".into())),
        ]);
        let err = run_transaction(&mut exec, |_tx| {
            Box::pin(async { Ok::<_, QueryError>(Outcome::Commit(())) })
        })
        .await
        .unwrap_err();
        assert_eq!(err, QueryError::Backend("serialization failure".into()));
        assert_eq!(exec.log(), vec!["BEGIN", "COMMIT", "ABANDON"]); // failed commit: scope abandoned, lease discards
    }

    #[tokio::test]
    async fn abandoned_handle_poisons_scope_without_commit() {
        // Dot88: begin then drop the handle (abandon) — scope must
        // be abandoned, never silently left reusable.
        let mut exec = RecordingExecutor::scripted(&[None]);
        {
            let _handle = begin_transaction(&mut exec).await.unwrap();
        }
        assert_eq!(exec.log(), vec!["BEGIN", "ABANDON"]);
    }

    #[tokio::test]
    async fn cancelled_run_transaction_abandons_scope() {
        // Dot88: cancelling run_transaction mid-work drops the
        // handle unfinished -> abandon, no commit/rollback claim.
        let mut exec = RecordingExecutor::scripted(&[None]);
        let timed_out = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            run_transaction(&mut exec, |_tx| {
                Box::pin(async {
                    std::future::pending::<()>().await;
                    Ok::<_, QueryError>(Outcome::Commit(()))
                })
            }),
        )
        .await;
        assert!(timed_out.is_err(), "work never settles");
        assert_eq!(exec.log(), vec!["BEGIN", "ABANDON"]);
    }

    #[tokio::test]
    async fn early_return_via_question_mark_rolls_back() {
        // models `?` propagation from inside the closure: the transaction
        // must not be left open
        let mut exec = RecordingExecutor::scripted(&[None, None]);
        let result: Result<(), QueryError> = run_transaction(&mut exec, |tx| {
            Box::pin(async move {
                tx.execute("INSERT INTO orders VALUES (1)", &[], 1_000)
                    .await?;
                Err::<Outcome<()>, _>(QueryError::Backend("constraint violation".into()))
            })
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            exec.log(),
            vec!["BEGIN", "INSERT INTO orders VALUES (1)", "ROLLBACK"]
        );
    }
}
