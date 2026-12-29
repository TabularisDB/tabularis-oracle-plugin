//! Connection checks and arbitrary query execution.
//!
//! `execute_query` results match the host's `QueryResult` model:
//! `{ columns, rows, affected_rows, truncated, pagination }`. Pagination
//! follows the native drivers' pattern: fetch `limit + 1` rows, report
//! `has_more` and truncate, leave `total_rows` unset (no COUNT round-trip).

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use oracle::{sql_type::OracleType, Connection};
use serde_json::{json, Value};

use crate::client::Client;
use crate::error::PluginError;
use crate::handlers::{connect, opt_str, req_str, respond};
use crate::models::{inner_params, ConnectionParams};
use crate::utils::pagination::offset_for;
use crate::utils::sql::{is_wrappable, prepare_statement, returns_rows};

pub fn test_connection(id: Value, params: &Value) -> Value {
    respond(id, {
        connect(params).and_then(|client| {
            client.health_check()?;
            Ok(json!({ "success": true }))
        })
    })
}

pub fn ping(id: Value, params: &Value) -> Value {
    // Lightweight liveness probe: a failed OCI ping tells the host the
    // connection is dead so it can disconnect.
    respond(id, {
        connect(params).and_then(|client| {
            client.health_check()?;
            Ok(Value::Null)
        })
    })
}

/// Only the owning request can interrupt this connection. The lock also
/// serializes a late break with detaching the handle before cache reuse.
#[derive(Default)]
pub struct Execution {
    cancelled: Arc<OnceLock<&'static str>>,
    connection: Mutex<Option<Arc<Connection>>>,
    timeout: Option<Duration>,
    deadline: Mutex<Option<Instant>>,
}

impl Execution {
    pub fn new(timeout: Option<Duration>) -> Self {
        Self {
            timeout,
            deadline: Mutex::new(timeout.map(|limit| Instant::now() + limit)),
            ..Self::default()
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        *self.deadline.lock().unwrap()
    }

    pub fn cancel(&self, reason: &'static str) {
        let connection = self.connection.lock().unwrap();
        if self.cancelled.set(reason).is_err() {
            return;
        }
        if let Some(conn) = connection.as_ref() {
            if let Err(error) = conn.break_execution() {
                eprintln!("oracle-plugin: could not interrupt query: {error}");
            }
        }
    }

    fn run(&self, client: &mut Client, params: &Value, query: &str) -> Result<Value, PluginError> {
        {
            let mut connection = self.connection.lock().unwrap();
            if let Some(&reason) = self.cancelled.get() {
                return Err(PluginError::internal(reason));
            }
            *connection = Some(Arc::clone(client.conn()));
        }
        client.cancelled = Some(self.cancelled.clone());
        let result = execute_query_impl(client, params, query);
        *self.connection.lock().unwrap() = None;
        match (self.cancelled.get(), result) {
            (Some(reason), Err(error)) => Err(PluginError::internal(format!(
                "{reason}: {}",
                error.message
            ))),
            (_, result) => result,
        }
    }
}

pub fn timeout(params: &Value) -> Result<Option<Duration>, PluginError> {
    let value = &inner_params(params)["query_timeout_secs"];
    if value.is_null() {
        return Ok(None);
    }
    let secs = value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| PluginError::invalid_params("Invalid query_timeout_secs"))?;
    Ok((secs > 0).then(|| Duration::from_secs(secs.into())))
}

pub fn execute_query(id: Value, params: &Value, execution: &Execution) -> Value {
    respond(
        id,
        (|| {
            let query = req_str(params, "query")?;
            let mut client = execution.connect(params)?;
            let result = execution.run(&mut client, params, &query);
            if client.conn().autocommit() {
                return result;
            }
            let in_transaction = client.in_transaction()?;
            Ok(match result {
                Ok(value) => json!({"result": value, "in_transaction": in_transaction}),
                Err(error) => json!({"error": error.message, "in_transaction": in_transaction}),
            })
        })(),
    )
}

impl Execution {
    fn connect(&self, params: &Value) -> Result<Client, PluginError> {
        if let Some(&reason) = self.cancelled.get() {
            return Err(PluginError::internal(reason));
        }
        let manual = match &params["manual_commit"] {
            Value::Null => false,
            Value::Bool(value) => *value,
            _ => {
                return Err(PluginError::invalid_params(
                    "manual_commit must be a boolean",
                ))
            }
        };
        let cp = ConnectionParams::from_value(inner_params(params));
        Client::for_session(cp, opt_str(params, "session_id"), manual)
    }
}

pub fn execute_query_batch(id: Value, params: &Value, execution: &Execution) -> Value {
    respond(
        id,
        (|| {
            // Validate the entire input before the first statement can have effects.
            let queries = params["queries"]
                .as_array()
                .ok_or_else(|| PluginError::invalid_params("Expected queries"))?;
            let statements = queries
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::trim)
                        .filter(|sql| !sql.is_empty())
                        .ok_or_else(|| {
                            PluginError::invalid_params("Expected a non-empty SQL statement")
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut client = execution.connect(params)?;
            let mut results = Vec::with_capacity(statements.len());
            for (index, sql) in statements.into_iter().enumerate() {
                let start = Instant::now();
                if index != 0 {
                    *execution.deadline.lock().unwrap() =
                        execution.timeout.map(|limit| start + limit);
                }
                let result = execution.run(&mut client, params, sql);
                let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                match result {
                    Ok(value) => results.push(json!({"result":value, "execution_time_ms":elapsed})),
                    Err(error) => {
                        results.push(json!({"error":error.message, "execution_time_ms":elapsed}));
                        break;
                    }
                }
            }
            if client.conn().autocommit() {
                return Ok(Value::Array(results));
            }
            Ok(json!({"results": results, "in_transaction": client.in_transaction()?}))
        })(),
    )
}

pub fn session_state(id: Value, params: &Value) -> Value {
    respond(
        id,
        req_str(params, "session_id").and_then(|session| {
            Ok(json!({"in_transaction": crate::client::session_state(&session)?}))
        }),
    )
}

pub fn end_transaction(id: Value, params: &Value, commit: bool) -> Value {
    respond(
        id,
        req_str(params, "session_id").and_then(|session| {
            crate::client::end_transaction(&session, commit)?;
            Ok(json!({"in_transaction": false}))
        }),
    )
}

pub fn release_session(id: Value, params: &Value) -> Value {
    respond(
        id,
        req_str(params, "session_id").map(|session| {
            crate::client::release_session(&session);
            Value::Null
        }),
    )
}

fn execute_query_impl(client: &Client, params: &Value, query: &str) -> Result<Value, PluginError> {
    // The host sends `limit`; the published guide called it `page_size`.
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .or_else(|| params.get("page_size").and_then(Value::as_u64))
        .filter(|l| *l > 0);
    let page = params.get("page").and_then(Value::as_u64).unwrap_or(1);

    let prepared = prepare_statement(query);

    if prepared.starts_with(super::routines::OUTPUT_MARKER) && crate::utils::sql::is_plsql(prepared)
    {
        return execute_with_output(client, prepared);
    }

    if returns_rows(prepared) {
        match limit {
            Some(size) => {
                let offset = offset_for(page, size);
                // Fetch one row beyond the page to learn whether more pages exist.
                let probe = size.saturating_add(1);
                let mut result = if is_wrappable(prepared) {
                    client
                        .dialect()
                        .paginate(prepared, offset, probe)
                        .execute(client, prepared, offset, probe)?
                } else {
                    client.query_window(prepared, &[], offset, probe)?
                };
                let has_more = result.rows.len() as u64 > size;
                if has_more {
                    result.rows.truncate(size as usize);
                }
                Ok(json!({
                    "columns": result.columns,
                    "rows": result.rows,
                    "affected_rows": 0,
                    "truncated": has_more,
                    "pagination": {
                        "page": page,
                        "page_size": size,
                        "total_rows": Value::Null,
                        "has_more": has_more,
                    },
                }))
            }
            None => {
                let result = client.query(prepared, &[])?;
                Ok(json!({
                    "columns": result.columns,
                    "rows": result.rows,
                    "affected_rows": 0,
                    "truncated": false,
                    "pagination": Value::Null,
                }))
            }
        }
    } else {
        // DML/DDL/PLSQL: no result set, report the affected-row count.
        let affected = client.execute(prepared, &[]).map_err(|error| {
            if client.compilation_warning().is_none() {
                return error;
            }
            let Some((kind, target)) = crate::utils::sql::create_target(prepared) else {
                return error;
            };
            let owner = target.schema.or_else(|| {
                client
                    .query_single(
                        "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual",
                        &[],
                    )
                    .ok()
                    .flatten()
            });
            if let Some(owner) = owner {
                if let Ok(Some(errors)) =
                    super::compilation_errors(client, &owner, &target.name, kind)
                {
                    return PluginError::internal(format!(
                        "{}\n{kind} {owner}.{}\n{errors}",
                        error.message, target.name
                    ));
                }
            }
            error
        })?;
        Ok(json!({
            "columns": [],
            "rows": [],
            "affected_rows": affected,
            "truncated": false,
            "pagination": Value::Null,
        }))
    }
}

// Only generated calls requesting output use the server buffer. Keep the
// setup, execution and readback on the same connection, even across errors.
fn execute_with_output(client: &crate::client::Client, sql: &str) -> Result<Value, PluginError> {
    let conn = client.conn();
    client.execute("BEGIN SYS.DBMS_OUTPUT.ENABLE(1000000); END;", &[])?;
    let result = (|| {
        let affected = client.execute(sql, &[])?;
        let mut read = conn
            .statement("BEGIN SYS.DBMS_OUTPUT.GET_LINE(:line, :status); END;")
            .build()?;
        let mut rows = Vec::new();
        loop {
            client.check_cancelled()?;
            read.execute(&[&OracleType::Varchar2(32767), &OracleType::Number(10, 0)])?;
            if read.bind_value::<_, i32>(2)? != 0 {
                break;
            }
            let line: Option<String> = read.bind_value(1)?;
            rows.push(json!([line]));
        }
        Ok::<_, PluginError>(json!({
            "columns": ["DBMS_OUTPUT"], "rows": rows, "affected_rows": affected,
            "truncated": false, "pagination": Value::Null
        }))
    })();
    let cleanup = conn.execute("BEGIN SYS.DBMS_OUTPUT.DISABLE; END;", &[]);
    let value = result?;
    cleanup?;
    Ok(value)
}
