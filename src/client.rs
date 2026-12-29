//! Oracle connections are checked out exclusively for the duration of a request.
//! The cache holds only idle connections. Never hold its lock across OCI calls.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use oracle::sql_type::{OracleType, ToSql};
use oracle::{ConnStatus, Connection, Row};
use serde_json::{json, Value};

use crate::dialect::{self, OracleDialect};
use crate::error::PluginError;
use crate::models::ConnectionParams;
use crate::utils::json_columns::{
    is_unsupported_json_error, json_safe_projection, parse_describe, DESCRIBE_COLUMNS_BLOCK,
};

/// A uniform result shape for the handlers.
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub affected: u64,
}

pub(crate) enum QueryFailure {
    Open(oracle::Error),
    Fetch(oracle::Error),
    Cancelled,
}

impl QueryFailure {
    fn unsupported_json(&self) -> bool {
        match self {
            Self::Open(error) | Self::Fetch(error) => is_unsupported_json_error(&error.to_string()),
            Self::Cancelled => false,
        }
    }
}

impl From<QueryFailure> for PluginError {
    fn from(failure: QueryFailure) -> Self {
        match failure {
            QueryFailure::Open(error) | QueryFailure::Fetch(error) => error.into(),
            QueryFailure::Cancelled => {
                PluginError::internal("Query interrupted between Oracle calls")
            }
        }
    }
}

const MAX_IDLE: usize = 16;
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

struct Idle {
    client: CachedConn,
    since: Instant,
}

#[derive(Default)]
struct Sessions {
    idle: Vec<Idle>,
    // A manual session must never be evicted to make room for an idle one.
    manual: HashMap<String, CachedConn>,
}

static SESSIONS: LazyLock<Mutex<Sessions>> = LazyLock::new(Default::default);

pub fn reap_idle() {
    let expired = {
        let mut sessions = SESSIONS.lock().unwrap();
        let idle = &mut sessions.idle;
        let count = idle
            .iter()
            .take_while(|entry| entry.since.elapsed() >= IDLE_TIMEOUT)
            .count();
        idle.drain(..count).collect::<Vec<_>>()
    };
    drop(expired);
}

pub(crate) fn release_session(id: &str) {
    // All operations on a tab, including release, are serialized by the dispatcher.
    let mut sessions = SESSIONS.lock().unwrap();
    let manual = sessions.manual.remove(id);
    let mut released = Vec::new();
    for index in (0..sessions.idle.len()).rev() {
        if sessions.idle[index].client.session.as_deref() == Some(id) {
            released.push(sessions.idle.remove(index));
        }
    }
    drop(sessions);
    if let Some(client) = manual {
        let _ = client.conn.rollback();
    }
    drop(released);
}

fn manual_connection(id: &str) -> Option<Arc<Connection>> {
    SESSIONS
        .lock()
        .unwrap()
        .manual
        .get(id)
        .map(|client| client.conn.clone())
}

fn forget_manual(id: &str) {
    let removed = SESSIONS.lock().unwrap().manual.remove(id);
    drop(removed);
}

pub(crate) fn session_state(id: &str) -> Result<bool, PluginError> {
    let Some(conn) = manual_connection(id) else {
        return Ok(false);
    };
    let active = transaction_state(&conn)?;
    if disconnected(&conn) {
        forget_manual(id);
    }
    Ok(active)
}

pub(crate) fn end_transaction(id: &str, commit: bool) -> Result<(), PluginError> {
    let Some(conn) = manual_connection(id) else {
        return Ok(());
    };
    let outcome = if commit {
        conn.commit()
    } else {
        conn.rollback()
    };
    if outcome.is_ok() || disconnected(&conn) {
        forget_manual(id);
    }
    Ok(outcome?)
}

fn disconnected(conn: &Connection) -> bool {
    matches!(
        conn.status(),
        Ok(ConnStatus::Closed | ConnStatus::NotConnected)
    )
}

fn transaction_state(conn: &Connection) -> Result<bool, PluginError> {
    // The default create_transaction argument is FALSE. This probe must not
    // start a transaction, even on a session that has only run SELECTs.
    let state = conn.query_row_as::<Option<String>>(
        "SELECT SYS.DBMS_TRANSACTION.LOCAL_TRANSACTION_ID FROM dual",
        &[],
    );
    match state {
        Ok(id) => Ok(id.is_some()),
        Err(_) if disconnected(conn) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

struct CachedConn {
    params: ConnectionParams,
    session: Option<String>,
    conn: Arc<Connection>,
    dialect: &'static dyn OracleDialect,
    server_major: i32,
}

pub struct Client {
    cached: Option<CachedConn>,
    pub(crate) cancelled: Option<Arc<OnceLock<&'static str>>>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let Some(client) = self.cached.take() else {
            return;
        };
        if !client.conn.autocommit() {
            if disconnected(&client.conn) {
                return;
            }
            let mut sessions = SESSIONS.lock().unwrap();
            let id = client
                .session
                .clone()
                .expect("manual connection requires a session");
            let replaced = sessions.manual.insert(id, client);
            drop(sessions);
            drop(replaced);
            return;
        }
        let mut sessions = SESSIONS.lock().unwrap();
        let idle = &mut sessions.idle;
        let evicted = (idle.len() >= MAX_IDLE).then(|| idle.remove(0));
        idle.push(Idle {
            client,
            since: Instant::now(),
        });
        drop(sessions);
        drop(evicted);
    }
}

impl Client {
    pub fn connect(params: &ConnectionParams) -> Result<Self, PluginError> {
        Self::for_session(params.clone(), None, false)
    }

    pub(crate) fn for_session(
        params: ConnectionParams,
        session: Option<String>,
        manual: bool,
    ) -> Result<Self, PluginError> {
        if manual && session.is_none() {
            return Err(PluginError::invalid_params(
                "Manual commit requires session_id",
            ));
        }
        if let Some(id) = &session {
            if manual {
                let mut sessions = SESSIONS.lock().unwrap();
                if let Some(client) = sessions.manual.get(id) {
                    if client.params != params {
                        return Err(PluginError::invalid_params(
                            "End the manual session before changing connection",
                        ));
                    }
                    return Ok(Self {
                        cached: sessions.manual.remove(id),
                        cancelled: None,
                    });
                }
            } else {
                // A tab may switch back to auto-commit after a SELECT, a DDL
                // statement or a COMMIT typed in the editor.
                if session_state(id)? {
                    return Err(PluginError::invalid_params(
                        "End the transaction before changing commit mode",
                    ));
                }
                forget_manual(id);
            }
        }
        let cached = {
            let mut sessions = SESSIONS.lock().unwrap();
            let idle = &mut sessions.idle;
            idle.iter()
                .position(|entry| entry.client.params == params && entry.client.session == session)
                .map(|index| idle.remove(index))
        };
        if let Some(entry) = cached.filter(|_| !manual) {
            if entry.since.elapsed() < IDLE_TIMEOUT && entry.client.conn.ping().is_ok() {
                return Ok(Self {
                    cached: Some(entry.client),
                    cancelled: None,
                });
            }
        }

        let username = params
            .username
            .as_deref()
            .ok_or_else(|| PluginError::invalid_params("missing username"))?;
        let password = params.password.as_deref().unwrap_or("");
        let target = connect_string(&params)?;
        let mut conn = Connection::connect(username, password, &target).map_err(|e| {
            let base: PluginError = e.into();
            PluginError {
                code: base.code,
                message: format!("cannot connect to '{target}': {}", base.message),
            }
        })?;
        let (version, _) = conn.server_version()?;
        let server_major = version.major();
        let dialect = dialect::for_version(version);
        conn.set_autocommit(!manual);
        if manual {
            // Check access to the state probe before any user SQL can change data.
            transaction_state(&conn)?;
            if disconnected(&conn) {
                return Err(PluginError::internal(
                    "Oracle connection lost before manual execution",
                ));
            }
        }
        Ok(Self {
            cancelled: None,
            cached: Some(CachedConn {
                params,
                session,
                conn: Arc::new(conn),
                dialect,
                server_major,
            }),
        })
    }

    pub(crate) fn in_transaction(&self) -> Result<bool, PluginError> {
        transaction_state(self.conn())
    }

    // A break can land between round trips. Do not start another OCI call
    // after cancellation, including pagination and JSON recovery retries.
    pub(crate) fn check_cancelled(&self) -> Result<(), QueryFailure> {
        if self
            .cancelled
            .as_ref()
            .is_some_and(|flag| flag.get().is_some())
        {
            return Err(QueryFailure::Cancelled);
        }
        Ok(())
    }

    fn cached(&self) -> &CachedConn {
        self.cached.as_ref().expect("connection already released")
    }

    pub(crate) fn dialect(&self) -> &dyn OracleDialect {
        self.cached().dialect
    }

    pub(crate) fn server_major(&self) -> i32 {
        self.cached().server_major
    }

    /// `ALTER SYSTEM CANCEL SQL` was introduced in Oracle Database 18c.
    pub(crate) fn supports_sql_cancel(&self) -> bool {
        self.server_major() >= 18
    }

    pub(crate) fn conn(&self) -> &Arc<Connection> {
        &self.cached().conn
    }

    /// Run a row-returning statement (SELECT / WITH).
    ///
    /// Statements touching native JSON columns fail at define time inside
    /// rust-oracle ("unsupported Oracle type JSON"); those are transparently
    /// retried with the JSON columns serialized to CLOB text (see
    /// `utils::json_columns`). Any other failure — including a failure of the
    /// recovery itself — surfaces the original error.
    pub fn query(&self, sql: &str, args: &[Value]) -> Result<QueryResult, PluginError> {
        self.query_window(sql, args, 0, u64::MAX)
    }

    /// Fetch one window from the original cursor when the statement cannot be
    /// wrapped for server-side pagination.
    pub(crate) fn query_window(
        &self,
        sql: &str,
        args: &[Value],
        offset: u64,
        fetch: u64,
    ) -> Result<QueryResult, PluginError> {
        Ok(self.query_with_json_recovery(sql, args, offset, fetch)?)
    }

    /// An inline view requires unambiguous column names. A failed open can
    /// fall back to the original cursor, which can return both columns.
    pub(crate) fn try_wrapped_page(&self, sql: &str) -> Result<Option<QueryResult>, PluginError> {
        match self.query_with_json_recovery(sql, &[], 0, u64::MAX) {
            Ok(result) => Ok(Some(result)),
            Err(QueryFailure::Open(error)) if error.oci_code() == Some(918) => Ok(None),
            Err(failure) => Err(failure.into()),
        }
    }

    fn query_with_json_recovery(
        &self,
        sql: &str,
        args: &[Value],
        offset: u64,
        fetch: u64,
    ) -> Result<QueryResult, QueryFailure> {
        match self.query_inner(sql, args, offset, fetch) {
            Err(err) if err.unsupported_json() => match self.json_safe_rewrite(sql) {
                Ok(Some(rewritten)) => self
                    .query_inner(&rewritten, args, offset, fetch)
                    .map_err(|_| err),
                _ => Err(err),
            },
            other => other,
        }
    }

    /// Describe `sql` server-side and, when it selects JSON columns, return
    /// the equivalent query with those columns wrapped in `JSON_SERIALIZE`.
    fn json_safe_rewrite(&self, sql: &str) -> Result<Option<String>, PluginError> {
        self.check_cancelled()?;
        let mut stmt = self.conn().statement(DESCRIBE_COLUMNS_BLOCK).build()?;
        stmt.execute(&[&sql.to_string(), &OracleType::Varchar2(32767)])?;
        let buf: String = stmt.bind_value(2)?;
        Ok(json_safe_projection(&parse_describe(&buf))
            .map(|projection| format!("SELECT {projection} FROM ({sql}\n)")))
    }

    fn query_inner(
        &self,
        sql: &str,
        args: &[Value],
        mut offset: u64,
        fetch: u64,
    ) -> Result<QueryResult, QueryFailure> {
        let binds = to_binds(args);
        let bind_refs: Vec<&dyn ToSql> = binds.iter().map(|b| b.as_ref()).collect();

        let mut stmt = self
            .conn()
            .statement(sql)
            .build()
            .map_err(QueryFailure::Open)?;
        self.check_cancelled()?;
        let mut rows = stmt.query(&bind_refs).map_err(QueryFailure::Open)?;

        let column_types: Vec<(String, OracleType)> = rows
            .column_info()
            .iter()
            .map(|c| (c.name().to_string(), c.oracle_type().clone()))
            .collect();
        let columns: Vec<String> = column_types.iter().map(|(n, _)| n.clone()).collect();

        let mut out_rows = Vec::new();
        while (out_rows.len() as u64) < fetch {
            self.check_cancelled()?;
            let Some(row) = rows.next().transpose().map_err(QueryFailure::Fetch)? else {
                break;
            };
            if offset > 0 {
                offset -= 1;
                continue;
            }
            let mut cells = Vec::with_capacity(column_types.len());
            for (i, (_, oracle_type)) in column_types.iter().enumerate() {
                cells.push(fetch_cell(&row, i, oracle_type));
            }
            out_rows.push(cells);
        }

        Ok(QueryResult {
            columns,
            rows: out_rows,
            affected: 0,
        })
    }

    /// Run a row-returning statement to completion, discarding the rows, and
    /// return how many were fetched. Used by EXPLAIN ANALYZE, which needs the
    /// cursor executed and fully fetched but not its data. Native JSON columns
    /// get the same `JSON_SERIALIZE` retry as `query`.
    pub fn drain(&self, sql: &str) -> Result<u64, PluginError> {
        match self.drain_inner(sql) {
            Err(err) if is_unsupported_json_error(&err.message) => {
                match self.json_safe_rewrite(sql) {
                    Ok(Some(rewritten)) => self.drain_inner(&rewritten).map_err(|_| err),
                    _ => Err(err),
                }
            }
            other => other,
        }
    }

    fn drain_inner(&self, sql: &str) -> Result<u64, PluginError> {
        let mut stmt = self.conn().statement(sql).build()?;
        let mut fetched = 0;
        for row in stmt.query(&[])? {
            row?;
            fetched += 1;
        }
        Ok(fetched)
    }

    /// Run a non-row statement (DML/DDL/PLSQL) and return the affected-row count.
    pub fn execute(&self, sql: &str, args: &[Value]) -> Result<u64, PluginError> {
        let binds = to_binds(args);
        let bind_refs: Vec<&dyn ToSql> = binds.iter().map(|b| b.as_ref()).collect();

        let conn = self.conn();
        let mut stmt = conn.statement(sql).build()?;
        self.check_cancelled()?;
        stmt.execute(&bind_refs)?;
        // OCI reports compilation errors as a warning after storing the invalid object.
        if let Some(warning) = self.compilation_warning() {
            return Err(PluginError::internal(format!(
                "Oracle stored the object with compilation errors ({warning}). See USER_ERRORS or ALL_ERRORS for the compilation diagnostics."
            )));
        }
        Ok(stmt.row_count()?)
    }

    pub(crate) fn compilation_warning(&self) -> Option<oracle::Error> {
        self.conn()
            .last_warning()
            .filter(|warning| warning.oci_code() == Some(24344))
    }

    /// Cheap connectivity check used by `test_connection` and `ping`.
    pub fn health_check(&self) -> Result<(), PluginError> {
        self.conn().ping()?;
        Ok(())
    }

    /// First cell of the first row, as a string.
    pub fn query_single(&self, sql: &str, args: &[Value]) -> Result<Option<String>, PluginError> {
        let r = self.query(sql, args)?;
        Ok(r.rows
            .first()
            .and_then(|row| row.first())
            .and_then(Value::as_str)
            .map(str::to_string))
    }
}

// ---------------------------------------------------------------------------
// Value conversion
// ---------------------------------------------------------------------------

fn to_binds(args: &[Value]) -> Vec<Box<dyn ToSql>> {
    args.iter().map(json_to_bind).collect()
}

fn json_to_bind(value: &Value) -> Box<dyn ToSql> {
    match value {
        Value::Null => Box::new(None::<String>),
        // Oracle SQL has no portable boolean; bind as 0/1 like NUMBER(1) columns expect.
        Value::Bool(b) => Box::new(if *b { 1i64 } else { 0i64 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Box::new(i)
            } else if let Some(f) = n.as_f64() {
                Box::new(f)
            } else {
                Box::new(n.to_string())
            }
        }
        Value::String(s) => Box::new(s.clone()),
        // Arrays/objects are bound as their JSON text representation.
        other => Box::new(other.to_string()),
    }
}

fn fetch_cell(row: &Row, i: usize, oracle_type: &OracleType) -> Value {
    match oracle_type {
        OracleType::Number(_, _)
        | OracleType::Float(_)
        | OracleType::BinaryFloat
        | OracleType::BinaryDouble
        | OracleType::Int64
        | OracleType::UInt64 => match row.get::<usize, Option<String>>(i) {
            // Fetch as text (NLS-independent) and re-parse to keep precision.
            Ok(Some(s)) => parse_number(&s),
            _ => Value::Null,
        },
        OracleType::Raw(_) | OracleType::LongRaw | OracleType::BLOB => {
            match row.get::<usize, Option<Vec<u8>>>(i) {
                Ok(Some(bytes)) => Value::String(STANDARD.encode(bytes)),
                _ => Value::Null,
            }
        }
        // Everything else (strings, dates, timestamps, intervals, CLOB, LONG,
        // ROWID, JSON, ...) renders as text. Types with no text conversion
        // (object types, BFILE, nested cursors) degrade to NULL instead of
        // failing the whole row.
        _ => match row.get::<usize, Option<String>>(i) {
            Ok(v) => v.map(Value::String).unwrap_or(Value::Null),
            Err(_) => Value::Null,
        },
    }
}

/// Parse Oracle's text rendering of a number into a JSON number, keeping
/// values exact. Integers too large for i64, and decimals with more
/// significant digits than f64 can round-trip, stay strings rather than
/// losing precision through f64.
fn parse_number(s: &str) -> Value {
    if let Ok(i) = s.parse::<i64>() {
        return json!(i);
    }
    let is_plain_integer = {
        let digits = s.strip_prefix('-').unwrap_or(s);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    };
    if is_plain_integer || significant_digits(s) > F64_EXACT_DIGITS {
        return Value::String(s.to_string());
    }
    match s.parse::<f64>() {
        Ok(f) if f.is_finite() => json!(f),
        _ => Value::String(s.to_string()),
    }
}

/// Any decimal with at most this many significant digits survives a
/// text -> f64 -> shortest-text round trip unchanged (f64's DBL_DIG).
const F64_EXACT_DIGITS: usize = 15;

/// Count the significant digits of a decimal's mantissa, ignoring the sign,
/// the decimal point, leading and trailing zeros and any exponent.
fn significant_digits(s: &str) -> usize {
    let mantissa = s.split(['e', 'E']).next().unwrap_or(s);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    digits.trim_start_matches('0').trim_end_matches('0').len()
}

// ---------------------------------------------------------------------------
// Connect-string building (pure logic, unit-tested)
// ---------------------------------------------------------------------------

/// Build the ODPI-C connect string from the connection form.
///
/// - `database` containing `(` is a full connect descriptor → used as-is.
/// - `database` starting with `//` or a `tcp(s)://` scheme is EZConnect → as-is.
/// - `host` present → EZConnect `[tcps://]host[:port]/service` where the
///   service name comes from `database`.
/// - Otherwise `database` alone is treated as a TNS alias / EZConnect string.
pub fn connect_string(params: &ConnectionParams) -> Result<String, PluginError> {
    let database = params.database.as_deref().unwrap_or("").trim();

    if database.contains('(') {
        return Ok(database.to_string());
    }
    let lower = database.to_ascii_lowercase();
    if database.starts_with("//") || lower.starts_with("tcp://") || lower.starts_with("tcps://") {
        return Ok(database.to_string());
    }

    if let Some(host) = params
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        if database.is_empty() {
            return Err(PluginError::invalid_params(
                "missing service name: put the Oracle service name (e.g. FREEPDB1 or ORCLPDB1) in the Database field",
            ));
        }
        let use_tls = matches!(
            params.ssl_mode.as_deref(),
            Some("require") | Some("verify-ca") | Some("verify-full") | Some("verify_identity")
        );
        let prefix = if use_tls { "tcps://" } else { "//" };
        let port = params.port.unwrap_or(1521);
        return Ok(format!("{prefix}{host}:{port}/{database}"));
    }

    if !database.is_empty() {
        // A bare name with no host: let the client resolve it (TNS alias,
        // LDAP, or a full EZConnect string typed straight into the field).
        return Ok(database.to_string());
    }

    Err(PluginError::invalid_params(
        "no connection target: provide host + service name, or a full EZConnect string / connect descriptor / TNS alias in the Database field",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(
        host: Option<&str>,
        port: Option<u16>,
        database: Option<&str>,
        ssl_mode: Option<&str>,
    ) -> ConnectionParams {
        ConnectionParams {
            host: host.map(String::from),
            port,
            database: database.map(String::from),
            ssl_mode: ssl_mode.map(String::from),
            ..Default::default()
        }
    }

    #[test]
    fn host_and_service_build_ezconnect() {
        let p = params(Some("db.example.com"), Some(1521), Some("FREEPDB1"), None);
        assert_eq!(
            connect_string(&p).unwrap(),
            "//db.example.com:1521/FREEPDB1"
        );
    }

    #[test]
    fn default_port_is_1521() {
        let p = params(Some("localhost"), None, Some("XEPDB1"), None);
        assert_eq!(connect_string(&p).unwrap(), "//localhost:1521/XEPDB1");
    }

    #[test]
    fn ssl_mode_require_uses_tcps() {
        let p = params(
            Some("adb.eu-1.oraclecloud.com"),
            Some(1522),
            Some("mydb_high"),
            Some("require"),
        );
        assert_eq!(
            connect_string(&p).unwrap(),
            "tcps://adb.eu-1.oraclecloud.com:1522/mydb_high",
        );
    }

    #[test]
    fn full_descriptor_passes_through() {
        let desc = "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=h)(PORT=1521))(CONNECT_DATA=(SERVICE_NAME=s)))";
        let p = params(Some("ignored"), None, Some(desc), None);
        assert_eq!(connect_string(&p).unwrap(), desc);
    }

    #[test]
    fn ezconnect_in_database_field_passes_through() {
        let p = params(None, None, Some("//h:1521/svc"), None);
        assert_eq!(connect_string(&p).unwrap(), "//h:1521/svc");
    }

    #[test]
    fn bare_database_is_tns_alias() {
        let p = params(None, None, Some("MYALIAS"), None);
        assert_eq!(connect_string(&p).unwrap(), "MYALIAS");
    }

    #[test]
    fn host_without_service_is_an_error() {
        let p = params(Some("localhost"), None, None, None);
        assert!(connect_string(&p).is_err());
    }

    #[test]
    fn empty_params_are_an_error() {
        let p = params(None, None, None, None);
        assert!(connect_string(&p).is_err());
    }

    #[test]
    fn parses_numbers_precisely() {
        assert_eq!(parse_number("42"), json!(42));
        assert_eq!(parse_number("-7"), json!(-7));
        assert_eq!(parse_number("3.25"), json!(3.25));
        // 39-digit NUMBER survives as a string instead of degrading to f64.
        let big = "123456789012345678901234567890123456789";
        assert_eq!(parse_number(big), Value::String(big.to_string()));
        assert_eq!(parse_number("1E10"), json!(1e10));
        assert_eq!(parse_number("-.01"), json!(-0.01));
        assert_eq!(parse_number("1234.5600"), json!(1234.56));
        assert_eq!(
            parse_number("0.000123456789012345"),
            json!(0.000123456789012345)
        );
        // NUMBER(38,10) values beyond f64's precision keep every digit.
        let wide = "1234567890123456789012345678.1234567891";
        assert_eq!(parse_number(wide), Value::String(wide.to_string()));
        let fraction = "0.12345678901234567";
        assert_eq!(parse_number(fraction), Value::String(fraction.to_string()));
    }
}
