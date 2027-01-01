//! JSON-RPC dispatch and response helpers.

use serde_json::{json, Value};

use crate::handlers::{self, query::Execution};

/// Parse one JSON-RPC line and return the response value (serialised by the
/// caller). Never panics — parse errors and handler failures become JSON-RPC
/// error responses.
pub fn handle_line(line: &str) -> Value {
    let request: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => return error_response(Value::Null, -32700, &format!("parse error: {err}")),
    };

    handle_request(&request, &Execution::default())
}

pub fn handle_request(request: &Value, execution: &Execution) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let params = request.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "routine_debug" => crate::debugger::handle(id, &params),
        // Lifecycle.
        "initialize" => handlers::initialize(id, &params),
        "ping" => handlers::query::ping(id, &params),
        "test_connection" => handlers::query::test_connection(id, &params),

        // Metadata.
        "get_connection_metadata" => handlers::metadata::get_connection_metadata(id, &params),
        "get_databases" => handlers::metadata::get_databases(id, &params),
        "get_schemas" => handlers::metadata::get_schemas(id, &params),
        "get_tables" => handlers::metadata::get_tables(id, &params),
        "get_columns" => handlers::metadata::get_columns(id, &params),
        "get_foreign_keys" => handlers::metadata::get_foreign_keys(id, &params),
        "get_indexes" => handlers::metadata::get_indexes(id, &params),
        "get_views" => handlers::metadata::get_views(id, &params),
        "get_view_definition" => handlers::metadata::get_view_definition(id, &params),
        "get_view_columns" => handlers::metadata::get_view_columns(id, &params),
        "get_routines" => handlers::routines::list(id, &params),
        "get_routine_parameters" => handlers::routines::parameters(id, &params),
        "get_routine_definition" => handlers::routines::definition(id, &params),
        "get_schema_snapshot" => handlers::metadata::get_schema_snapshot(id, &params),
        "get_all_columns_batch" => handlers::metadata::get_all_columns_batch(id, &params),
        "get_all_foreign_keys_batch" => handlers::metadata::get_all_foreign_keys_batch(id, &params),

        // Routine management.
        "routine_create_template" => handlers::routines::template(id, &params),
        "get_routine_edit_script" => handlers::routines::edit_script(id, &params),
        "build_routine_call_sql" => handlers::routines::call_sql(id, &params),
        "drop_routine" => handlers::routines::drop_routine(id, &params),

        // View mutation.
        "create_view" => handlers::metadata::create_view(id, &params),
        "alter_view" => handlers::metadata::alter_view(id, &params),
        "drop_view" => handlers::metadata::drop_view(id, &params),

        // Materialized views.
        "get_materialized_views" => handlers::materialized_views::list(id, &params),
        "get_materialized_view_columns" => handlers::materialized_views::columns(id, &params),
        "get_materialized_view_definition" => handlers::materialized_views::definition(id, &params),
        "refresh_materialized_view" => handlers::materialized_views::refresh(id, &params),

        // Triggers.
        "get_triggers" => handlers::triggers::get_triggers(id, &params),
        "get_trigger_definition" => handlers::triggers::get_trigger_definition(id, &params),
        "create_trigger" => handlers::triggers::create_trigger(id, &params),
        "drop_trigger" => handlers::triggers::drop_trigger(id, &params),

        // Query execution.
        "execute_query" => handlers::query::execute_query(id, &params, execution),
        "execute_query_batch" => handlers::query::execute_query_batch(id, &params, execution),
        "get_session_state" => handlers::query::session_state(id, &params),
        "commit_session" => handlers::query::end_transaction(id, &params, true),
        "rollback_session" => handlers::query::end_transaction(id, &params, false),
        "release_session" => handlers::query::release_session(id, &params),
        "explain_query" => handlers::explain::explain_query(id, &params),

        // Server sessions.
        "list_server_sessions" => handlers::sessions::list_server_sessions(id, &params),
        "cancel_server_session" => handlers::sessions::cancel_server_session(id, &params),
        "terminate_server_session" => handlers::sessions::terminate_server_session(id, &params),
        "list_server_session_waits" => handlers::sessions::list_server_session_waits(id, &params),

        // CRUD.
        "insert_record" => handlers::crud::insert_record(id, &params),
        "update_record" => handlers::crud::update_record(id, &params),
        "delete_record" => handlers::crud::delete_record(id, &params),

        // DDL.
        "get_create_table_sql" => handlers::ddl::get_create_table_sql(id, &params),
        "get_add_column_sql" => handlers::ddl::get_add_column_sql(id, &params),
        "get_alter_column_sql" => handlers::ddl::get_alter_column_sql(id, &params),
        "get_create_index_sql" => handlers::ddl::get_create_index_sql(id, &params),
        "get_create_foreign_key_sql" => handlers::ddl::get_create_foreign_key_sql(id, &params),
        "drop_index" => handlers::ddl::drop_index(id, &params),
        "drop_foreign_key" => handlers::ddl::drop_foreign_key(id, &params),

        other => not_implemented(id, other),
    }
}

pub fn ok_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "result": result, "id": id })
}

pub fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "error": { "code": code, "message": message }, "id": id })
}

pub fn not_implemented(id: Value, method: &str) -> Value {
    error_response(
        id,
        -32601,
        &format!("method '{method}' is not supported by this plugin"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_error_is_reported() {
        let resp = handle_line("not json");
        assert_eq!(resp["error"]["code"], -32700);
    }

    #[test]
    fn unknown_method_is_method_not_found() {
        let resp = handle_line(r#"{"jsonrpc":"2.0","method":"nope","params":{},"id":7}"#);
        assert_eq!(resp["error"]["code"], -32601);
        assert_eq!(resp["id"], 7);
    }

    #[test]
    fn initialize_succeeds() {
        let resp = handle_line(r#"{"jsonrpc":"2.0","method":"initialize","params":{},"id":1}"#);
        assert_eq!(resp["result"], Value::Null);
        assert_eq!(resp["id"], 1);
    }

    #[test]
    fn manual_commit_requires_a_session_before_connecting() {
        for method in ["execute_query", "execute_query_batch"] {
            let response = handle_line(&json!({
                "id":1, "method":method, "params":{"manual_commit":true,"query":"SELECT 1 FROM dual","queries":["SELECT 1 FROM dual"]}
            }).to_string());
            assert_eq!(response["error"]["code"], -32602);
            assert!(response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("session_id"));
        }
    }

    #[test]
    fn unknown_session_has_no_transaction() {
        for method in ["get_session_state", "commit_session", "rollback_session"] {
            let response = handle_line(
                &json!({"id":1, "method":method, "params":{"session_id":"unknown"}}).to_string(),
            );
            assert_eq!(response["result"], json!({"in_transaction":false}));
        }
    }

    #[test]
    fn missing_connection_target_is_invalid_params() {
        let resp =
            handle_line(r#"{"jsonrpc":"2.0","method":"get_tables","params":{"params":{}},"id":1}"#);
        assert_eq!(resp["error"]["code"], -32602);
    }
}
