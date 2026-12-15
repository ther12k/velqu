//! Production [`QueryExecutor`] over a pooled tokio-postgres client
//! (BETA-004-C).
//!
//! Every statement runs through the extended protocol with bound
//! parameters (no string interpolation). The placeholder scan is a
//! conservative deterministic `$N` scan: it over-counts if a statement
//! embeds `$<digit>` inside a literal, which fails the query typed
//! instead of binding fewer parameters — parameterized texts keep
//! positional placeholders outside literals.
//!
//! #1425 result retrieval is PAGE-WISE portal execution (see `query`):
//! tokio-postgres delivers a request's backend messages only at
//! ReadyForQuery (verified with a trace-instrumented probe against
//! PostgreSQL 17 — `query_raw` resolved only after the whole portal had
//! executed), so a single Execute buffers the ENTIRE wire result inside
//! the connection no matter how lazily the executor consumes it. Each
//! portal fetch is its own request, so fetching in bounded pages is what
//! actually bounds client-side buffering.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio_postgres::types::{ToSql, Type};

use crate::query::{
    validate_deadline, validate_query, QueryError, QueryExecutor, ResultBudget, SqlParam, SqlRow,
    RESULT_JSON_OVERHEAD_BYTES,
};
use crate::{Connector, PooledConnection};

/// Shared lease-poison flag (Packet 3A Dot88): set BEFORE any I/O
/// is sent, cleared only after positively-clean completion back at
/// `Idle`. Abandon/cancel/drop at any other point leaves it set, so
/// the bound lease discards instead of parking a dirty connection.
pub type LeasePoison = Arc<AtomicBool>;

fn poison(flag: &Option<LeasePoison>) {
    if let Some(f) = flag {
        f.store(true, Ordering::SeqCst);
    }
}

fn clear_if_idle(flag: &Option<LeasePoison>, unknown: &Option<LeasePoison>, state: TxState) {
    // sticky unknown (Dot89): a later success on the same lease
    // can never clear an interrupted control operation
    if unknown.as_ref().is_some_and(|u| u.load(Ordering::SeqCst)) {
        poison(flag);
        return;
    }
    if state == TxState::Idle {
        if let Some(f) = flag {
            f.store(false, Ordering::SeqCst);
        }
    }
}

fn is_unknown(unknown: &Option<LeasePoison>) -> bool {
    unknown.as_ref().is_some_and(|u| u.load(Ordering::SeqCst))
}

/// In-flight typed-control guard (Dot89): created synchronously
/// with the control future and moved into it. Dropping the future
/// at ANY point — before first poll, mid-I/O cancellation, or an
/// error return — drops the armed guard, which sticks the lease
/// unknown+poisoned forever. Only a positively-acknowledged
/// control success disarms it.
struct ControlGuard {
    unknown: Option<LeasePoison>,
    poison: Option<LeasePoison>,
    armed: bool,
}

impl ControlGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ControlGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Some(u) = &self.unknown {
                u.store(true, Ordering::SeqCst);
            }
            poison(&self.poison);
        }
    }
}

/// #1425 (measured basis): rows fetched per portal Execute. Each fetch is
/// one request whose backend messages are delivered only at its
/// ReadyForQuery, so this — not the byte budget — is the bound on
/// client-side buffering per round trip: PAGE_ROWS × the largest row's
/// wire frame (a single row's frame is bounded only by the server's own
/// field limits and the deadline — disclosed transport caveat). 256 keeps
/// a page at a few MB for typical rows while a 10k-row result costs ~40
/// loopback-trivial round trips.
const FETCH_PAGE_ROWS: i32 = 256;

/// Binds our closed parameter set through tokio-postgres's ToSql.
impl ToSql for SqlParam {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self {
            SqlParam::Null => None::<i32>.to_sql(ty, out),
            SqlParam::Bool(b) => b.to_sql(ty, out),
            // width matches the declared column type in binary format
            SqlParam::Int(i) => match *ty {
                Type::INT2 => (*i as i16).to_sql(ty, out),
                Type::INT4 => (*i as i32).to_sql(ty, out),
                _ => i.to_sql(ty, out),
            },
            SqlParam::Float(f) => match *ty {
                Type::FLOAT4 => (*f as f32).to_sql(ty, out),
                _ => f.to_sql(ty, out),
            },
            SqlParam::Text(s) => s.to_sql(ty, out),
        }
    }

    fn accepts(_ty: &Type) -> bool {
        // the backend coerces untyped text-format parameters
        true
    }

    fn to_sql_checked(
        &self,
        ty: &Type,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        self.to_sql(ty, out)
    }
}

fn map_pg_error(e: &tokio_postgres::Error) -> String {
    // server-side errors carry their SQLSTATE + message; anything else
    // is rendered with URL fragments stripped (defense in depth)
    match e.as_db_error() {
        Some(db) => format!("{} (sqlstate {})", db.message(), db.code().code()),
        None => {
            let msg = e.to_string();
            match msg.find("postgres://") {
                Some(idx) => format!("{}<redacted-url>", &msg[..idx]),
                None => msg,
            }
        }
    }
}

/// Validates and materializes owned parameter bindings (they move into
/// the returned future, so no borrowed-local lifetime games).
fn bind_boxed(
    text: &str,
    params: &[SqlParam],
) -> Result<Vec<Box<dyn ToSql + Sync + Send>>, QueryError> {
    let placeholders = validate_query(text, params)?;
    Ok(params
        .iter()
        .take(placeholders)
        .map(|p| Box::new(p.clone()) as Box<dyn ToSql + Sync + Send>)
        .collect())
}

/// Transaction state owned by ONE [`ClientExecutor`] (Packet 3A).
/// The executor is the single outer owner, moved ONLY by the typed
/// transaction API (`begin_transaction`/`commit_transaction`/
/// `rollback_transaction` via the transaction handle) — never by
/// raw SQL text. A portal `query` NEVER commits or rolls back an
/// outer transaction it does not own — inside `Outer` it runs under
/// a savepoint instead.
/// `Failed` is fail-closed after a control-statement error: the
/// backend transaction state is unknown, so every further operation
/// is a typed error and the caller must discard the lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxState {
    Idle,
    Outer,
    Failed,
}

/// Transaction-control statements recognized ONLY to reject them at
/// the raw-SQL boundary. Ownership is never derived from statement
/// text: raw `BEGIN`/`COMMIT`/`ROLLBACK`/savepoint SQL through
/// `execute`/`query` is unsupported, full stop — callers use the
/// typed transaction handle API. `COMMIT PREPARED` /
/// `ROLLBACK PREPARED` (2PC) do not touch the session transaction
/// and pass through untracked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Begin,
    Commit,
    Rollback,
    ManualSavepoint,
}

/// Skips leading whitespace, parentheses, and SQL comments
/// (`-- line` and nested `/* block */`) so comment-prefixed control
/// statements cannot slip past the rejection boundary.
fn strip_leading_noise(mut text: &str) -> &str {
    loop {
        text = text.trim_start().trim_start_matches('(').trim_start();
        if let Some(rest) = text.strip_prefix("--") {
            text = rest.split_once('\n').map(|(_, tail)| tail).unwrap_or("");
        } else if let Some(rest) = text.strip_prefix("/*") {
            let mut depth = 1usize;
            let bytes = rest.as_bytes();
            let mut i = 0;
            while i + 1 < bytes.len() && depth > 0 {
                if &bytes[i..i + 2] == b"/*" {
                    depth += 1;
                    i += 2;
                } else if &bytes[i..i + 2] == b"*/" {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            text = if depth == 0 { &rest[i..] } else { "" };
        } else {
            return text;
        }
    }
}

fn classify_control(text: &str) -> Option<Control> {
    let mut words = strip_leading_noise(text)
        .split(|c: char| c.is_whitespace() || c == ';' || c == '(')
        .filter(|w| !w.is_empty());
    let first = words.next()?.to_ascii_uppercase();
    let second = words.next().map(|w| w.to_ascii_uppercase());
    match (first.as_str(), second.as_deref()) {
        ("BEGIN", _) | ("START", Some("TRANSACTION")) => Some(Control::Begin),
        ("COMMIT", Some("PREPARED")) | ("ROLLBACK", Some("PREPARED")) => None,
        ("COMMIT", _) | ("END", _) => Some(Control::Commit),
        ("ROLLBACK", Some("TO")) => Some(Control::ManualSavepoint),
        ("ROLLBACK", _) | ("ABORT", _) => Some(Control::Rollback),
        ("SAVEPOINT", _) | ("RELEASE", _) => Some(Control::ManualSavepoint),
        ("SET", Some("TRANSACTION")) => Some(Control::ManualSavepoint),
        _ => None,
    }
}

/// Executor bound to one leased connection. Holds the connection
/// mutably because #1425's page-wise portal execution drives
/// transaction-scoped protocol (bind / bounded fetches) through
/// `Client::transaction`, which requires `&mut`. Cheap to construct;
/// all I/O happens per call under ONE absolute caller deadline and
/// the #1425 result budget (rows + estimated serialized bytes,
/// enforced per page — see `query`).
///
/// Transaction ownership (Packet 3A): this executor is the single
/// outer owner, moved only by the typed transaction API. Raw SQL
/// transaction control through `execute`/`query` is rejected typed
/// before anything is sent; nested typed BEGIN and typed
/// COMMIT/ROLLBACK while idle likewise. A portal `query` while
/// idle opens and commits its OWN
/// transaction; a portal `query` inside the outer transaction runs
/// under an executor savepoint (RELEASE on success, ROLLBACK TO on
/// any error) and can never commit or roll back the caller's work.
pub struct ClientExecutor<'c> {
    client: &'c mut tokio_postgres::Client,
    budget: ResultBudget,
    tx_state: TxState,
    savepoint_seq: u64,
    lease_poison: Option<LeasePoison>,
    lease_unknown: Option<LeasePoison>,
}

impl<'c> ClientExecutor<'c> {
    pub fn new(client: &'c mut tokio_postgres::Client) -> Self {
        ClientExecutor {
            client,
            budget: ResultBudget::default(),
            tx_state: TxState::Idle,
            savepoint_seq: 0,
            lease_poison: None,
            lease_unknown: None,
        }
    }

    /// Executor with an explicit per-query result budget (#1425).
    pub fn with_budget(client: &'c mut tokio_postgres::Client, budget: ResultBudget) -> Self {
        ClientExecutor {
            client,
            budget,
            tx_state: TxState::Idle,
            savepoint_seq: 0,
            lease_poison: None,
            lease_unknown: None,
        }
    }

    /// Driver-owned scope bound to a lease's return (Dot88): the
    /// executor shares the lease poison flag, so abandon/cancel/
    /// drop mid-transaction (or mid-statement) discards the lease;
    /// only positively-clean idle completion clears it for reuse.
    pub fn leased<F: Connector<Conn = tokio_postgres::Client>>(
        lease: &'c mut PooledConnection<F>,
    ) -> Self {
        let flag = lease.poison_flag();
        let unknown = lease.unknown_flag();
        let mut exec = ClientExecutor::new(lease.get_mut());
        exec.lease_poison = Some(flag);
        // rebinding cannot reset sticky unknown (Dot89)
        if unknown.load(Ordering::SeqCst) {
            exec.tx_state = TxState::Failed;
        }
        exec.lease_unknown = Some(unknown);
        exec
    }

    pub fn leased_with_budget<F: Connector<Conn = tokio_postgres::Client>>(
        lease: &'c mut PooledConnection<F>,
        budget: ResultBudget,
    ) -> Self {
        let flag = lease.poison_flag();
        let unknown = lease.unknown_flag();
        let mut exec = ClientExecutor::with_budget(lease.get_mut(), budget);
        exec.lease_poison = Some(flag);
        if unknown.load(Ordering::SeqCst) {
            exec.tx_state = TxState::Failed;
        }
        exec.lease_unknown = Some(unknown);
        exec
    }

    /// Abandon any open/unknown transaction scope: fail-closed,
    /// lease poisoned for discard. Called by handle drop.
    pub fn abandon(&mut self) {
        // Abandoned begun/failed tx (Dot89 round 2): backend may
        // still hold the open transaction, so stick unknown —
        // discard-only. Rebinding a fresh executor or a later
        // success on this lease can never clear it for reuse.
        if self.tx_state != TxState::Idle {
            self.tx_state = TxState::Failed;
            if let Some(u) = &self.lease_unknown {
                u.store(true, Ordering::SeqCst);
            }
        }
        poison(&self.lease_poison);
    }

    /// True while an outer transaction opened through this executor
    /// is still open.
    pub fn in_transaction(&self) -> bool {
        self.tx_state == TxState::Outer
    }

    /// `execute` against an ABSOLUTE deadline instant (Packet 3A):
    /// the caller (dialer) fixes one instant at admission and pool
    /// wait + execution share it exactly — no millisecond rounding
    /// between stages. `deadline_ms` is carried only for the typed
    /// error message.
    pub fn execute_until(
        &mut self,
        text: &str,
        params: &[SqlParam],
        abs_deadline: Instant,
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<u64, QueryError>> + Send + '_>> {
        if is_unknown(&self.lease_unknown) {
            poison(&self.lease_poison);
            return Box::pin(async move {
                Err(QueryError::TransactionState(
                    "lease state unknown after interrupted transaction control; discard the lease",
                ))
            });
        }
        let bound = match bind_boxed(text, params) {
            Ok(b) => b,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        // poison BEFORE the future exists: interruption at any
        // point (even before first poll) leaves lease discarded.
        // Pure rejections (raw control / Failed) send nothing and
        // do not newly poison a clean idle lease.
        if self.tx_state != TxState::Failed && classify_control(text).is_none() {
            poison(&self.lease_poison);
        }
        let flag = self.lease_poison.clone();
        let unknown = self.lease_unknown.clone();
        let client = &mut *self.client;
        let state = &mut self.tx_state;
        let owned_text = text.to_string();
        let has_params = !params.is_empty();
        Box::pin(async move {
            execute_core(
                client,
                state,
                &flag,
                &unknown,
                owned_text,
                bound,
                has_params,
                CallDeadline {
                    abs: abs_deadline,
                    ms: deadline_ms,
                },
            )
            .await
        })
    }

    /// `query` against an ABSOLUTE deadline instant; see
    /// [`ClientExecutor::execute_until`].
    pub fn query_until(
        &mut self,
        text: &str,
        params: &[SqlParam],
        abs_deadline: Instant,
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SqlRow>, QueryError>> + Send + '_>> {
        if is_unknown(&self.lease_unknown) {
            poison(&self.lease_poison);
            return Box::pin(async move {
                Err(QueryError::TransactionState(
                    "lease state unknown after interrupted transaction control; discard the lease",
                ))
            });
        }
        let bound = match bind_boxed(text, params) {
            Ok(b) => b,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        if self.tx_state != TxState::Failed
            && classify_control(text).is_none()
            && self.budget.max_bytes >= RESULT_JSON_OVERHEAD_BYTES
        {
            poison(&self.lease_poison);
        }
        let flag = self.lease_poison.clone();
        let unknown = self.lease_unknown.clone();
        let client = &mut *self.client;
        let state = &mut self.tx_state;
        let seq = &mut self.savepoint_seq;
        let budget = self.budget;
        let owned_text = text.to_string();
        Box::pin(async move {
            query_core(
                client,
                state,
                &flag,
                &unknown,
                seq,
                budget,
                owned_text,
                bound,
                CallDeadline {
                    abs: abs_deadline,
                    ms: deadline_ms,
                },
            )
            .await
        })
    }

    fn control_until(
        &mut self,
        control: Control,
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), QueryError>> + Send + '_>> {
        // Sticky unknown rejects typed control BEFORE any I/O
        // (Dot89 round 2): after an interrupted/abandoned scope
        // the local state may read Idle while the backend state
        // is unknown — never send BEGIN/COMMIT/ROLLBACK into it.
        if is_unknown(&self.lease_unknown) {
            poison(&self.lease_poison);
            return Box::pin(async move {
                Err(QueryError::TransactionState(
                    "lease state unknown after interrupted transaction control; discard the lease",
                ))
            });
        }
        match validate_deadline(deadline_ms) {
            Ok(ms) => {
                // Typed begin/commit/rollback interruption = unknown
                // backend state: poison synchronously before sending
                // (valid combos only; misuse rejects send nothing).
                let valid = matches!(
                    (self.tx_state, control),
                    (TxState::Idle, Control::Begin)
                        | (TxState::Outer, Control::Commit)
                        | (TxState::Outer, Control::Rollback)
                );
                if valid {
                    poison(&self.lease_poison);
                }
                let flag = self.lease_poison.clone();
                let unknown = self.lease_unknown.clone();
                // guard created NOW, moved into the future: dropping
                // the future unpolled or mid-I/O sticks unknown
                let mut guard = ControlGuard {
                    unknown: unknown.clone(),
                    poison: flag.clone(),
                    armed: valid,
                };
                let client = &mut *self.client;
                let state = &mut self.tx_state;
                Box::pin(async move {
                    let result = control_core(
                        client,
                        state,
                        &flag,
                        &unknown,
                        control,
                        CallDeadline {
                            abs: Instant::now() + Duration::from_millis(ms),
                            ms,
                        },
                    )
                    .await;
                    if result.is_ok() {
                        guard.disarm();
                    }
                    result
                })
            }
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }
}

/// #1425 (review hardening): upper-bound estimate of a row's serialized
/// JSON size taken from the row's BORROWED wire data — text-family
/// columns estimate from `&str` borrows (`String::accepts` delegates to
/// `&str::accepts` in tokio-postgres, so accept/reject matches the owned
/// conversion exactly), and a budget-rejected row is never copied into
/// owned strings. The per-value formula is identical to
/// `estimate_row_bytes` (6 bytes/char worst case under JSON escaping),
/// so the estimate always upper-bounds the serialized output. Columns
/// whose type cannot convert estimate 0: `from_pg_row` rejects them with
/// the typed ColumnConversion error before anything is collected.
fn estimate_pg_row_bytes(row: &tokio_postgres::Row) -> u64 {
    let mut total: u64 = 2; // { } — structural overhead exact, as estimate_row_bytes
    for (idx, column) in row.columns().iter().enumerate() {
        if idx > 0 {
            total += 1; // member separator ,
        }
        total += (column.name().len() as u64) * 6 + 3; // "name":
        total += match *column.type_() {
            Type::BOOL => 5,
            Type::INT2 | Type::INT4 | Type::INT8 => 20,
            Type::FLOAT4 | Type::FLOAT8 => 24,
            _ => match row.try_get::<_, Option<&str>>(idx) {
                Ok(Some(s)) => (s.len() as u64) * 6 + 2,
                Ok(None) => 4,
                // mirrors from_pg_row's catch-all: an unsupported type is a
                // typed conversion failure, not a size question
                Err(_) => 0,
            },
        };
    }
    total
}

/// One absolute deadline instant + its original millisecond budget
/// (carried only for typed-error messages).
#[derive(Clone, Copy)]
struct CallDeadline {
    abs: Instant,
    ms: u64,
}

/// Bounds one protocol stage (begin/bind/fetch/commit) by the query's
/// REMAINING absolute deadline — every stage together can never exceed
/// deadline_ms. Stage errors map to the typed backend error.
async fn stage_timeout<T>(
    deadline: CallDeadline,
    fut: impl Future<Output = Result<T, tokio_postgres::Error>>,
) -> Result<T, QueryError> {
    let left = deadline.abs.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(QueryError::DeadlineExceeded { ms: deadline.ms });
    }
    tokio::time::timeout(left, fut)
        .await
        .map_err(|_| QueryError::DeadlineExceeded { ms: deadline.ms })?
        .map_err(|e| QueryError::Backend(map_pg_error(&e)))
}

/// `execute` core: ordinary statements only. Raw SQL transaction
/// control is rejected typed before anything is sent — ownership
/// moves only through the typed API (`control_core`). An ordinary
/// statement error leaves the state untouched — inside an outer
/// transaction PostgreSQL then rejects further commands until
/// rollback, which is exactly the backend's own semantics.
#[allow(clippy::too_many_arguments)] // driver scope params, internal
async fn execute_core(
    client: &mut tokio_postgres::Client,
    state: &mut TxState,
    flag: &Option<LeasePoison>,
    unknown: &Option<LeasePoison>,
    text: String,
    bound: Vec<Box<dyn ToSql + Sync + Send>>,
    _has_params: bool,
    deadline: CallDeadline,
) -> Result<u64, QueryError> {
    if *state == TxState::Failed {
        return Err(QueryError::TransactionState(
            "executor failed after a transaction-control error; discard the lease",
        ));
    }
    if classify_control(&text).is_some() {
        return Err(QueryError::TransactionState(
            "raw SQL transaction control is unsupported; use the typed transaction handle API",
        ));
    }
    let refs: Vec<&(dyn ToSql + Sync)> =
        bound.iter().map(|p| &**p as &(dyn ToSql + Sync)).collect();
    let result = stage_timeout(deadline, client.execute(text.as_str(), &refs)).await;
    if result.is_ok() {
        clear_if_idle(flag, unknown, *state);
    }
    result
}

/// Typed transaction control core: the ONLY path that moves the
/// executor-owned state machine. Misuse is rejected typed before
/// anything is sent; a backend error leaves the state unknown →
/// `Failed` (fail-closed, discard lease).
async fn control_core(
    client: &mut tokio_postgres::Client,
    state: &mut TxState,
    flag: &Option<LeasePoison>,
    unknown: &Option<LeasePoison>,
    control: Control,
    deadline: CallDeadline,
) -> Result<(), QueryError> {
    let sql = match (*state, control) {
        (TxState::Failed, _) => {
            return Err(QueryError::TransactionState(
                "executor failed after a transaction-control error; discard the lease",
            ))
        }
        (TxState::Outer, Control::Begin) => {
            return Err(QueryError::TransactionState(
                "nested BEGIN: an outer transaction is already open on this executor",
            ))
        }
        (TxState::Idle, Control::Commit) => {
            return Err(QueryError::TransactionState(
                "COMMIT with no outer transaction open",
            ))
        }
        (TxState::Idle, Control::Rollback) => {
            return Err(QueryError::TransactionState(
                "ROLLBACK with no outer transaction open",
            ))
        }
        (_, Control::ManualSavepoint) => {
            return Err(QueryError::TransactionState(
                "savepoints are executor-managed; manual savepoint control is not supported",
            ))
        }
        (TxState::Idle, Control::Begin) => "BEGIN",
        (TxState::Outer, Control::Commit) => "COMMIT",
        (TxState::Outer, Control::Rollback) => "ROLLBACK",
    };
    let result = stage_timeout(deadline, client.execute(sql, &[])).await;
    match (&result, control) {
        (Ok(_), Control::Begin) => *state = TxState::Outer,
        (Ok(_), Control::Commit | Control::Rollback) => *state = TxState::Idle,
        (Err(_), _) => *state = TxState::Failed,
        _ => {}
    }
    if result.is_ok() {
        // BEGIN success stays poisoned (Outer); COMMIT/ROLLBACK
        // success back at Idle is positively clean.
        clear_if_idle(flag, unknown, *state);
    }
    result.map(|_| ())
}

/// Fetches every page of a bound portal under the row/byte budget.
/// Byte accounting is exact-structural: the array brackets are
/// charged up front and one separator comma before each later row,
/// matching `estimate_result_bytes` on the collected rows.
async fn fetch_pages(
    tx: &tokio_postgres::Transaction<'_>,
    portal: &tokio_postgres::Portal,
    budget: ResultBudget,
    deadline: CallDeadline,
) -> Result<Vec<SqlRow>, QueryError> {
    let mut out: Vec<SqlRow> = Vec::new();
    let mut total_bytes: u64 = RESULT_JSON_OVERHEAD_BYTES;
    loop {
        let mut stream =
            Box::pin(stage_timeout(deadline, tx.query_portal_raw(portal, FETCH_PAGE_ROWS)).await?);
        let mut fetched = 0usize;
        loop {
            let next = {
                let left = deadline.abs.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(QueryError::DeadlineExceeded { ms: deadline.ms });
                }
                let mut stream = std::pin::pin!(stream.as_mut());
                tokio::time::timeout(left, stream.next()).await
            };
            match next {
                Err(_) => return Err(QueryError::DeadlineExceeded { ms: deadline.ms }),
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(QueryError::Backend(map_pg_error(&e))),
                Ok(Some(Ok(row))) => {
                    fetched += 1;
                    if (out.len() as u64) >= budget.max_rows {
                        return Err(QueryError::ResultRowsExceeded {
                            rows: out.len() as u64 + 1,
                            max: budget.max_rows,
                        });
                    }
                    let separator = if out.is_empty() { 0 } else { 1 };
                    let row_bytes = estimate_pg_row_bytes(&row) + separator;
                    if total_bytes + row_bytes > budget.max_bytes {
                        return Err(QueryError::ResultBytesExceeded {
                            bytes: total_bytes + row_bytes,
                            max: budget.max_bytes,
                        });
                    }
                    total_bytes += row_bytes;
                    out.push(SqlRow::from_pg_row(row)?);
                }
            }
        }
        // A short fetch means the portal is exhausted; an exact
        // page costs one final empty fetch to confirm the end.
        if fetched < FETCH_PAGE_ROWS as usize {
            break;
        }
    }
    Ok(out)
}

/// `query` core: page-wise portal execution (see module docs for the
/// measured basis) under ONE absolute deadline, transaction-aware:
///
/// - Idle: the query opens its OWN transaction and commits it; any
///   error drops it (implicit rollback) and the caller discards the
///   lease.
/// - Outer (caller transaction open through this executor): the
///   query runs under an executor savepoint — RELEASE on success,
///   ROLLBACK TO on any error (budget breach, backend error,
///   deadline) — so the outer transaction stays usable and is never
///   committed or rolled back by a query. If the savepoint cleanup
///   itself fails, the state is `Failed` and the lease must be
///   discarded.
#[allow(clippy::too_many_arguments)] // driver scope params, internal
async fn query_core(
    client: &mut tokio_postgres::Client,
    state: &mut TxState,
    flag: &Option<LeasePoison>,
    unknown: &Option<LeasePoison>,
    savepoint_seq: &mut u64,
    budget: ResultBudget,
    text: String,
    bound: Vec<Box<dyn ToSql + Sync + Send>>,
    deadline: CallDeadline,
) -> Result<Vec<SqlRow>, QueryError> {
    if *state == TxState::Failed {
        return Err(QueryError::TransactionState(
            "executor failed after a transaction-control error; discard the lease",
        ));
    }
    if classify_control(&text).is_some() {
        return Err(QueryError::TransactionState(
            "raw SQL transaction control is unsupported; use the typed transaction handle API",
        ));
    }
    // Even an empty result serializes to `[]`: a byte budget below
    // the exact array overhead can never succeed — fail before I/O.
    if budget.max_bytes < RESULT_JSON_OVERHEAD_BYTES {
        return Err(QueryError::ResultBytesExceeded {
            bytes: RESULT_JSON_OVERHEAD_BYTES,
            max: budget.max_bytes,
        });
    }
    let refs: Vec<&(dyn ToSql + Sync)> =
        bound.iter().map(|p| &**p as &(dyn ToSql + Sync)).collect();
    match *state {
        TxState::Idle => {
            let tx = stage_timeout(deadline, client.transaction()).await?;
            let portal = stage_timeout(deadline, tx.bind_raw(text.as_str(), refs)).await?;
            let rows = fetch_pages(&tx, &portal, budget, deadline).await?;
            stage_timeout(deadline, tx.commit()).await?;
            clear_if_idle(flag, unknown, *state);
            Ok(rows)
        }
        TxState::Outer => {
            *savepoint_seq += 1;
            let name = format!("velqu_portal_{}", *savepoint_seq);
            // tokio-postgres exposes portal bind/fetch only on its
            // Transaction type, whose constructor issues BEGIN. Inside
            // an already-open outer transaction that BEGIN is a
            // server-side no-op (warning only); the wrapper is a pure
            // borrow token — the real outer transaction is owned by
            // this executor's state machine. `ManuallyDrop` prevents
            // the wrapper's drop-rollback from touching it; the inner
            // savepoint transaction does the real RELEASE /
            // ROLLBACK TO.
            let mut outer =
                std::mem::ManuallyDrop::new(stage_timeout(deadline, client.transaction()).await?);
            let savepoint = stage_timeout(deadline, outer.savepoint(name)).await;
            let inner = match savepoint {
                Ok(inner) => inner,
                Err(e) => {
                    *state = TxState::Failed;
                    return Err(e);
                }
            };
            let outcome = async {
                let portal = stage_timeout(deadline, inner.bind_raw(text.as_str(), refs)).await?;
                fetch_pages(&inner, &portal, budget, deadline).await
            }
            .await;
            let cleanup = match &outcome {
                Ok(_) => stage_timeout(deadline, inner.commit()).await,
                Err(_) => stage_timeout(deadline, inner.rollback()).await,
            };
            if let Err(cleanup_err) = cleanup {
                *state = TxState::Failed;
                // surface the query error if there was one; a failed
                // RELEASE on an otherwise-good query is its own error
                return Err(outcome.err().unwrap_or(cleanup_err));
            }
            outcome
        }
        TxState::Failed => unreachable!("checked above"),
    }
}

impl<'c> Drop for ClientExecutor<'c> {
    fn drop(&mut self) {
        // Scope dropped with an open/failed transaction: lease
        // must discard, never park (flag already set at BEGIN;
        // this is belt-and-braces for every abandon path).
        if self.tx_state != TxState::Idle {
            // discard-only, same sticky unknown as abandon()
            if let Some(u) = &self.lease_unknown {
                u.store(true, Ordering::SeqCst);
            }
            poison(&self.lease_poison);
        }
    }
}

impl<'c> QueryExecutor for ClientExecutor<'c> {
    fn abandon_transaction(&mut self) {
        self.abandon();
    }

    fn execute(
        &mut self,
        text: &str,
        params: &[SqlParam],
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<u64, QueryError>> + Send + '_>> {
        match validate_deadline(deadline_ms) {
            Ok(ms) => {
                self.execute_until(text, params, Instant::now() + Duration::from_millis(ms), ms)
            }
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }

    fn query(
        &mut self,
        text: &str,
        params: &[SqlParam],
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SqlRow>, QueryError>> + Send + '_>> {
        match validate_deadline(deadline_ms) {
            Ok(ms) => {
                self.query_until(text, params, Instant::now() + Duration::from_millis(ms), ms)
            }
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }

    fn begin_transaction(
        &mut self,
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), QueryError>> + Send + '_>> {
        self.control_until(Control::Begin, deadline_ms)
    }

    fn commit_transaction(
        &mut self,
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), QueryError>> + Send + '_>> {
        self.control_until(Control::Commit, deadline_ms)
    }

    fn rollback_transaction(
        &mut self,
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), QueryError>> + Send + '_>> {
        self.control_until(Control::Rollback, deadline_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_control_guard_sticks_unknown_and_clear_cannot_reset() {
        // Dot89: cancellation during typed BEGIN/control I/O drops
        // the armed guard; unknown sticks, later clear_if_idle and
        // any rebinding view of the same flags cannot reset it.
        let poison_flag: LeasePoison = Arc::new(AtomicBool::new(true));
        let unknown: LeasePoison = Arc::new(AtomicBool::new(false));
        let guard = ControlGuard {
            unknown: Some(unknown.clone()),
            poison: Some(poison_flag.clone()),
            armed: true,
        };
        drop(guard); // interrupted control future
        assert!(unknown.load(Ordering::SeqCst));
        assert!(poison_flag.load(Ordering::SeqCst));
        // attempted reuse: a later idle success must not clear
        clear_if_idle(
            &Some(poison_flag.clone()),
            &Some(unknown.clone()),
            TxState::Idle,
        );
        assert!(poison_flag.load(Ordering::SeqCst), "sticky: discard only");
        assert!(unknown.load(Ordering::SeqCst));
        // disarmed guard (acknowledged success) sticks nothing
        let unknown2: LeasePoison = Arc::new(AtomicBool::new(false));
        let mut guard = ControlGuard {
            unknown: Some(unknown2.clone()),
            poison: None,
            armed: true,
        };
        guard.disarm();
        drop(guard);
        assert!(!unknown2.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn in_flight_control_cancellation_before_ack_sticks_unknown() {
        // P3 ack boundary: guard armed inside a pending control
        // future; cancelling before acknowledgement sticks
        // unknown, cancelling after disarm (ack) sticks nothing.
        let unknown: LeasePoison = Arc::new(AtomicBool::new(false));
        let u = unknown.clone();
        let fut = async move {
            let _guard = ControlGuard {
                unknown: Some(u),
                poison: None,
                armed: true,
            };
            std::future::pending::<()>().await;
        };
        assert!(tokio::time::timeout(Duration::from_millis(10), fut)
            .await
            .is_err());
        assert!(
            unknown.load(Ordering::SeqCst),
            "pre-ack cancel: discard only"
        );

        let unknown2: LeasePoison = Arc::new(AtomicBool::new(false));
        let u2 = unknown2.clone();
        let fut = async move {
            let mut guard = ControlGuard {
                unknown: Some(u2),
                poison: None,
                armed: true,
            };
            guard.disarm(); // acknowledged success
            std::future::pending::<()>().await;
        };
        assert!(tokio::time::timeout(Duration::from_millis(10), fut)
            .await
            .is_err());
        assert!(!unknown2.load(Ordering::SeqCst), "post-ack cancel: clean");
    }

    #[test]
    fn classify_control_rejects_leading_control_verbs_even_comment_prefixed() {
        assert_eq!(classify_control("BEGIN"), Some(Control::Begin));
        assert_eq!(
            classify_control("  begin isolation level serializable;"),
            Some(Control::Begin)
        );
        assert_eq!(classify_control("START TRANSACTION"), Some(Control::Begin));
        assert_eq!(classify_control("COMMIT"), Some(Control::Commit));
        assert_eq!(classify_control("end"), Some(Control::Commit));
        assert_eq!(classify_control("ROLLBACK"), Some(Control::Rollback));
        assert_eq!(classify_control("abort"), Some(Control::Rollback));
        assert_eq!(
            classify_control("SAVEPOINT foo"),
            Some(Control::ManualSavepoint)
        );
        assert_eq!(
            classify_control("RELEASE foo"),
            Some(Control::ManualSavepoint)
        );
        assert_eq!(
            classify_control("ROLLBACK TO foo"),
            Some(Control::ManualSavepoint)
        );
        // comment/whitespace prefixes cannot smuggle control past
        assert_eq!(classify_control("/*x*/ COMMIT"), Some(Control::Commit));
        assert_eq!(
            classify_control("-- note\nROLLBACK"),
            Some(Control::Rollback)
        );
        assert_eq!(
            classify_control("/* a /* b */ c */ BEGIN"),
            Some(Control::Begin)
        );
        assert_eq!(
            classify_control("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
            Some(Control::ManualSavepoint)
        );
        // 2PC and ordinary statements are not session-tx control
        assert_eq!(classify_control("COMMIT PREPARED 'x'"), None);
        assert_eq!(classify_control("SELECT 'BEGIN'"), None);
        assert_eq!(classify_control("INSERT INTO t VALUES (1)"), None);
        assert_eq!(classify_control(""), None);
    }
}
