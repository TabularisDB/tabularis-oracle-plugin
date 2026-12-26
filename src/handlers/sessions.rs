//! Oracle server session inspection, cancellation/termination, and blocking
//! chain discovery (`list_server_sessions`, `cancel_server_session`,
//! `terminate_server_session`, and `list_server_session_waits`).
//!
//! Session identifiers use Oracle's `SID,SERIAL#` pair (for example
//! `"142,58391"`), matching the syntax required by `ALTER SYSTEM CANCEL SQL`
//! and `ALTER SYSTEM KILL SESSION`.

use std::collections::BTreeSet;

use serde_json::{json, Value};

use crate::error::PluginError;
use crate::handlers::{cell_i64, cell_str, connect, req_str_any, respond};

/// Full query joining `V$SESSION` with `V$SQL` for active SQL text.
/// Only active sessions populate `command` and `query` so idle/inactive
/// sessions remain visible in the unfiltered list (e.g. as idle blockers)
/// without tripping the host's "Active only" filter.
const LIST_SESSIONS_WITH_SQL: &str = "\
SELECT \
    s.SID || ',' || s.SERIAL# AS session_id, \
    NVL(s.USERNAME, '') AS username, \
    s.MACHINE AS host, \
    s.SCHEMANAME AS schema_name, \
    CASE WHEN s.STATUS = 'ACTIVE' THEN s.COMMAND ELSE 0 END AS command_code, \
    s.STATUS AS status, \
    s.STATE AS wait_state, \
    s.WAIT_CLASS AS wait_class, \
    s.EVENT AS wait_event, \
    s.LAST_CALL_ET AS last_call_et, \
    CASE WHEN s.STATUS = 'ACTIVE' THEN q.SQL_TEXT ELSE NULL END AS sql_text, \
    CASE WHEN s.SID = TO_NUMBER(SYS_CONTEXT('USERENV', 'SID')) THEN 1 ELSE 0 END AS is_current \
FROM V$SESSION s \
LEFT JOIN V$SQL q \
    ON s.STATUS = 'ACTIVE' \
   AND q.SQL_ID = s.SQL_ID \
   AND q.CHILD_NUMBER = s.SQL_CHILD_NUMBER \
WHERE s.TYPE = 'USER' \
ORDER BY \
    CASE WHEN s.STATUS = 'ACTIVE' THEN 0 ELSE 1 END, \
    NVL(s.LAST_CALL_ET, 0) DESC, \
    s.SID ASC";

/// Fallback when the caller has access to `V$SESSION` but not `V$SQL`.
const LIST_SESSIONS_WITHOUT_SQL: &str = "\
SELECT \
    s.SID || ',' || s.SERIAL# AS session_id, \
    NVL(s.USERNAME, '') AS username, \
    s.MACHINE AS host, \
    s.SCHEMANAME AS schema_name, \
    CASE WHEN s.STATUS = 'ACTIVE' THEN s.COMMAND ELSE 0 END AS command_code, \
    s.STATUS AS status, \
    s.STATE AS wait_state, \
    s.WAIT_CLASS AS wait_class, \
    s.EVENT AS wait_event, \
    s.LAST_CALL_ET AS last_call_et, \
    NULL AS sql_text, \
    CASE WHEN s.SID = TO_NUMBER(SYS_CONTEXT('USERENV', 'SID')) THEN 1 ELSE 0 END AS is_current \
FROM V$SESSION s \
WHERE s.TYPE = 'USER' \
ORDER BY \
    CASE WHEN s.STATUS = 'ACTIVE' THEN 0 ELSE 1 END, \
    NVL(s.LAST_CALL_ET, 0) DESC, \
    s.SID ASC";

const LIST_SESSION_WAITS_SQL: &str = "\
SELECT \
    w.SID || ',' || w.SERIAL# AS waiting_session_id, \
    b.SID || ',' || b.SERIAL# AS blocking_session_id \
FROM V$SESSION w \
JOIN V$SESSION b ON b.SID = w.BLOCKING_SESSION \
WHERE w.TYPE = 'USER' \
  AND w.BLOCKING_SESSION IS NOT NULL \
  AND w.BLOCKING_SESSION <> w.SID \
  AND (w.BLOCKING_INSTANCE IS NULL OR w.BLOCKING_INSTANCE = TO_NUMBER(SYS_CONTEXT('USERENV', 'INSTANCE'))) \
ORDER BY w.SID ASC, b.SID ASC";

pub fn list_server_sessions(id: Value, params: &Value) -> Value {
    respond(id, list_server_sessions_impl(params))
}

pub fn cancel_server_session(id: Value, params: &Value) -> Value {
    respond(id, cancel_server_session_impl(params))
}

pub fn terminate_server_session(id: Value, params: &Value) -> Value {
    respond(id, terminate_server_session_impl(params))
}

pub fn list_server_session_waits(id: Value, params: &Value) -> Value {
    respond(id, list_server_session_waits_impl(params))
}

fn list_server_sessions_impl(params: &Value) -> Result<Value, PluginError> {
    let client = connect(params)?;
    let result = match client.query(LIST_SESSIONS_WITH_SQL, &[]) {
        Ok(res) => res,
        Err(err) if is_privilege_or_missing_view_error(&err.message) => client
            .query(LIST_SESSIONS_WITHOUT_SQL, &[])
            .map_err(|fallback_err| {
                if is_privilege_or_missing_view_error(&fallback_err.message) {
                    PluginError::internal(
                        "Cannot read V$SESSION: grant SELECT ON V_$SESSION or SELECT_CATALOG_ROLE.",
                    )
                } else {
                    fallback_err
                }
            })?,
        Err(err) => return Err(err),
    };

    let sessions: Vec<Value> = result
        .rows
        .iter()
        .filter_map(|row| map_session_row(row))
        .collect();
    Ok(Value::Array(sessions))
}

fn cancel_server_session_impl(params: &Value) -> Result<Value, PluginError> {
    let raw_id = req_str_any(params, &["session_id", "sessionId"])?;
    let (sid, serial) = parse_oracle_session_id(&raw_id)?;
    let client = connect(params)?;
    if !client.supports_sql_cancel() {
        return Err(PluginError::unsupported(
            "ALTER SYSTEM CANCEL SQL requires Oracle Database 18c or newer",
        ));
    }
    client.execute(&build_cancel_sql(sid, serial), &[])?;
    Ok(Value::Null)
}

fn terminate_server_session_impl(params: &Value) -> Result<Value, PluginError> {
    let raw_id = req_str_any(params, &["session_id", "sessionId"])?;
    let (sid, serial) = parse_oracle_session_id(&raw_id)?;
    let client = connect(params)?;
    match client.execute(&build_terminate_sql(sid, serial), &[]) {
        Ok(_) => Ok(Value::Null),
        // Killing an active session (e.g. executing PL/SQL) returns ORA-00031
        // even though Oracle accepted the kill and is terminating the session.
        Err(err) if is_session_marked_for_kill_error(&err.message) => Ok(Value::Null),
        Err(err) => Err(err),
    }
}

fn list_server_session_waits_impl(params: &Value) -> Result<Value, PluginError> {
    let client = connect(params)?;
    let result = match client.query(LIST_SESSION_WAITS_SQL, &[]) {
        Ok(res) => res,
        Err(err) if is_privilege_or_missing_view_error(&err.message) => {
            return Ok(json!({
                "status": "insufficient_privileges",
                "waits": [],
                "message": "Cannot read V$SESSION: grant SELECT ON V_$SESSION or SELECT_CATALOG_ROLE."
            }));
        }
        Err(err) => return Err(err),
    };

    let waits = map_wait_rows(&result.rows);
    Ok(json!({
        "status": "available",
        "waits": waits
    }))
}

/// Parse an Oracle `sid,serial#` session identifier strictly into `(sid, serial)`.
/// `sid` must be a positive integer and `serial` must be a non-negative integer.
pub(crate) fn parse_oracle_session_id(raw: &str) -> Result<(u64, u64), PluginError> {
    let trimmed = raw.trim();
    let Some((sid_part, serial_part)) = trimmed.split_once(',') else {
        return Err(PluginError::invalid_params(format!(
            "invalid Oracle session_id '{raw}': expected '<sid>,<serial#>'"
        )));
    };
    if serial_part.contains(',')
        || sid_part.is_empty()
        || serial_part.is_empty()
        || !sid_part.bytes().all(|b| b.is_ascii_digit())
        || !serial_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(PluginError::invalid_params(format!(
            "invalid Oracle session_id '{raw}': expected '<sid>,<serial#>'"
        )));
    }
    let sid = sid_part
        .parse::<u64>()
        .map_err(|_| PluginError::invalid_params(format!("invalid Oracle session_id '{raw}'")))?;
    let serial = serial_part
        .parse::<u64>()
        .map_err(|_| PluginError::invalid_params(format!("invalid Oracle session_id '{raw}'")))?;
    if sid == 0 {
        return Err(PluginError::invalid_params(format!(
            "invalid Oracle session_id '{raw}': SID must be positive"
        )));
    }
    Ok((sid, serial))
}

pub(crate) fn build_cancel_sql(sid: u64, serial: u64) -> String {
    format!("ALTER SYSTEM CANCEL SQL '{sid},{serial}'")
}

pub(crate) fn build_terminate_sql(sid: u64, serial: u64) -> String {
    format!("ALTER SYSTEM KILL SESSION '{sid},{serial}' IMMEDIATE")
}

pub(crate) fn is_privilege_or_missing_view_error(message: &str) -> bool {
    message.contains("ORA-00942") || message.contains("ORA-01031")
}

pub(crate) fn is_session_marked_for_kill_error(message: &str) -> bool {
    message.contains("ORA-00031")
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Map Oracle `V$SESSION.COMMAND` codes to human-readable SQL command names.
fn oracle_command_name(code: i64) -> Option<&'static str> {
    match code {
        0 => None,
        1 => Some("CREATE TABLE"),
        2 => Some("INSERT"),
        3 => Some("SELECT"),
        6 => Some("UPDATE"),
        7 => Some("DELETE"),
        9 => Some("CREATE INDEX"),
        11 => Some("ALTER INDEX"),
        15 => Some("ALTER TABLE"),
        26 => Some("LOCK TABLE"),
        42 => Some("ALTER SESSION"),
        44 => Some("COMMIT"),
        45 => Some("ROLLBACK"),
        47 => Some("PL/SQL EXECUTE"),
        85 => Some("TRUNCATE TABLE"),
        170 => Some("CALL"),
        189 => Some("MERGE"),
        _ => Some("ACTIVE"),
    }
}

pub(crate) fn map_session_row(row: &[Value]) -> Option<Value> {
    let id = non_empty(cell_str(row, 0))?;
    let user = cell_str(row, 1).unwrap_or_default().trim().to_string();
    let host = non_empty(cell_str(row, 2));
    let database = non_empty(cell_str(row, 3));
    let command_code = cell_i64(row, 4);
    let status = non_empty(cell_str(row, 5)).map(|s| s.to_ascii_lowercase());
    let wait_state = non_empty(cell_str(row, 6));
    let wait_class = non_empty(cell_str(row, 7));
    let wait_event = non_empty(cell_str(row, 8));

    let is_active = status.as_deref() == Some("active");

    let command = if is_active {
        oracle_command_name(command_code).map(str::to_string)
    } else {
        None
    };

    let state = if is_active
        && wait_state
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("WAITING"))
        && wait_class
            .as_deref()
            .is_none_or(|c| !c.eq_ignore_ascii_case("Idle"))
    {
        wait_event.or(status)
    } else {
        status
    };

    let duration_ms = row
        .get(9)
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .filter(|&secs| secs >= 0)
        .map(|secs| (secs as u64).saturating_mul(1000));

    let query = if is_active {
        non_empty(cell_str(row, 10))
    } else {
        None
    };

    let is_current = cell_i64(row, 11) != 0;

    Some(json!({
        "id": id,
        "user": user,
        "host": host,
        "database": database,
        "command": command,
        "duration_ms": duration_ms,
        "state": state,
        "query": query,
        "is_current": is_current,
    }))
}

pub(crate) fn map_wait_rows(rows: &[Vec<Value>]) -> Vec<Value> {
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for row in rows {
        let Some(waiting) = non_empty(cell_str(row, 0)) else {
            continue;
        };
        let Some(blocking) = non_empty(cell_str(row, 1)) else {
            continue;
        };
        if waiting == blocking {
            continue;
        }
        seen.insert((waiting, blocking));
    }

    seen.into_iter()
        .map(|(waiting_session_id, blocking_session_id)| {
            json!({
                "waiting_session_id": waiting_session_id,
                "blocking_session_id": blocking_session_id,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::handle_line;

    #[test]
    fn parses_valid_oracle_session_ids() {
        assert_eq!(parse_oracle_session_id("142,58391").unwrap(), (142, 58391));
        assert_eq!(parse_oracle_session_id(" 7,0 ").unwrap(), (7, 0));
    }

    #[test]
    fn rejects_invalid_or_injected_oracle_session_ids() {
        for bad in [
            "",
            "142",
            "0,10",
            "-1,10",
            "142,-5",
            "142, 58391",
            "142,58391,1",
            "142,58391'; DROP TABLE t; --",
            "abc,123",
        ] {
            let err = parse_oracle_session_id(bad).unwrap_err();
            assert_eq!(err.code, -32602, "expected -32602 for '{bad}'");
        }
    }

    #[test]
    fn builds_cancel_and_terminate_sql() {
        assert_eq!(
            build_cancel_sql(42, 9001),
            "ALTER SYSTEM CANCEL SQL '42,9001'"
        );
        assert_eq!(
            build_terminate_sql(42, 9001),
            "ALTER SYSTEM KILL SESSION '42,9001' IMMEDIATE"
        );
    }

    #[test]
    fn maps_active_waiting_and_inactive_sessions() {
        let active_waiting = vec![
            json!("142,58391"),
            json!("SHOP"),
            json!("app-01"),
            json!("SHOP"),
            json!(6),
            json!("ACTIVE"),
            json!("WAITING"),
            json!("Application"),
            json!("enq: TX - row lock contention"),
            json!(12),
            json!("UPDATE orders SET status = 'paid' WHERE id = 1"),
            json!(0),
        ];
        let mapped = map_session_row(&active_waiting).unwrap();
        assert_eq!(mapped["id"], "142,58391");
        assert_eq!(mapped["user"], "SHOP");
        assert_eq!(mapped["host"], "app-01");
        assert_eq!(mapped["database"], "SHOP");
        assert_eq!(mapped["command"], "UPDATE");
        assert_eq!(mapped["state"], "enq: TX - row lock contention");
        assert_eq!(mapped["duration_ms"], 12_000);
        assert_eq!(
            mapped["query"],
            "UPDATE orders SET status = 'paid' WHERE id = 1"
        );
        assert_eq!(mapped["is_current"], false);

        // Inactive sessions keep their row (for idle blockers) but clear
        // command and query so the host's "Active only" filter excludes them.
        let inactive = vec![
            json!("140,100"),
            json!("SYSTEM"),
            json!("laptop"),
            json!("SYSTEM"),
            json!(3),
            json!("INACTIVE"),
            json!("WAITING"),
            json!("Idle"),
            json!("SQL*Net message from client"),
            json!(45),
            json!("SELECT 1 FROM DUAL"),
            json!(1),
        ];
        let mapped_idle = map_session_row(&inactive).unwrap();
        assert_eq!(mapped_idle["state"], "inactive");
        assert!(mapped_idle["command"].is_null());
        assert!(mapped_idle["query"].is_null());
        assert_eq!(mapped_idle["duration_ms"], 45_000);
        assert_eq!(mapped_idle["is_current"], true);
    }

    #[test]
    fn dedupes_and_filters_wait_edges() {
        let rows = vec![
            vec![json!("142,58391"), json!("140,100")],
            vec![json!("142,58391"), json!("140,100")],
            vec![json!("140,100"), json!("140,100")],
            vec![json!(""), json!("140,100")],
            vec![json!("145,200"), json!("142,58391")],
        ];
        let waits = map_wait_rows(&rows);
        assert_eq!(
            waits,
            vec![
                json!({ "waiting_session_id": "142,58391", "blocking_session_id": "140,100" }),
                json!({ "waiting_session_id": "145,200", "blocking_session_id": "142,58391" }),
            ]
        );
    }

    #[test]
    fn detects_oracle_privilege_and_marked_for_kill_errors() {
        assert!(is_privilege_or_missing_view_error(
            "oracle error: ORA-00942: table or view does not exist"
        ));
        assert!(is_privilege_or_missing_view_error(
            "oracle error: ORA-01031: insufficient privileges"
        ));
        assert!(!is_privilege_or_missing_view_error(
            "oracle error: ORA-12541: TNS:no listener"
        ));
        assert!(is_session_marked_for_kill_error(
            "oracle error: ORA-00031: session marked for kill"
        ));
        assert!(!is_session_marked_for_kill_error(
            "oracle error: ORA-00030: User session ID does not exist."
        ));
    }

    #[test]
    fn waits_sql_guards_against_cross_instance_rac_sid_collisions() {
        assert!(LIST_SESSION_WAITS_SQL.contains("w.BLOCKING_INSTANCE"));
        assert!(LIST_SESSION_WAITS_SQL.contains("SYS_CONTEXT('USERENV', 'INSTANCE')"));
    }

    #[test]
    fn connection_metadata_disables_sql_cancel_before_oracle_18c() {
        use crate::dialect::for_version;
        use crate::handlers::metadata::apply_version_capability_overrides;
        use oracle::Version;

        for major in [11, 12] {
            let dialect = for_version(Version::new(major, 2, 0, 0, 0));
            let mut metadata = dialect.connection_metadata().unwrap();
            apply_version_capability_overrides(
                &mut metadata,
                major,
                dialect.supports_routine_debugging(),
                &json!({}),
            );
            assert_eq!(
                metadata["capabilities"]["server_session_cancel"],
                json!(false),
                "expected server_session_cancel=false on Oracle {major}"
            );
        }

        for major in [18, 19, 26] {
            let dialect = for_version(Version::new(major, 0, 0, 0, 0));
            let mut metadata = dialect.connection_metadata().unwrap();
            apply_version_capability_overrides(
                &mut metadata,
                major,
                dialect.supports_routine_debugging(),
                &json!({}),
            );
            assert_eq!(
                metadata,
                json!({}),
                "expected no metadata override on Oracle {major}"
            );
        }
    }

    #[test]
    fn rpc_rejects_invalid_session_id_without_connecting() {
        for method in ["cancel_server_session", "terminate_server_session"] {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{"params":{{}},"session_id":"bad-id"}}}}"#
            );
            let resp = handle_line(&line);
            assert_eq!(resp["error"]["code"], -32602);
        }

        let missing =
            r#"{"jsonrpc":"2.0","id":2,"method":"cancel_server_session","params":{"params":{}}}"#;
        let resp = handle_line(missing);
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn manifest_declares_server_sessions_capabilities() {
        let raw = include_str!("../../.tabularium");
        let manifest: Value = serde_json::from_str(raw).expect("valid .tabularium JSON");
        assert_eq!(manifest["capabilities"]["server_sessions"], true);
        assert_eq!(manifest["capabilities"]["server_session_cancel"], true);
        assert_eq!(
            manifest["capabilities"]["server_session_blocking_chains"],
            true
        );
    }
}
