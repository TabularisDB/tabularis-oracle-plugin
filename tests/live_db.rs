//! End-to-end JSON-RPC tests against a live Oracle database.
//!
//! Skipped unless `ORACLE_TEST_HOST` is set. The Oracle Instant Client must be
//! loadable, either from the standard library path or from
//! `ORACLE_CLIENT_LIB_DIR` (passed to the plugin through `initialize`).
//!
//! ```bash
//! just demo-db
//! ORACLE_TEST_HOST=127.0.0.1 ORACLE_CLIENT_LIB_DIR=/path/to/instantclient \
//!   cargo test --test live_db -- --test-threads=1
//! ```

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Plugin {
    child: Child,
    stdin: ChildStdin,
    responses: mpsc::Receiver<Value>,
    next_id: u64,
    conn: Value,
}

impl Plugin {
    /// Spawn the plugin and run `initialize`, or return `None` when no test
    /// database is configured.
    fn start() -> Option<Self> {
        let host = std::env::var("ORACLE_TEST_HOST").ok()?;
        let env = |key: &str, default: &str| std::env::var(key).unwrap_or_else(|_| default.into());
        let conn = json!({
            "host": host,
            "port": env("ORACLE_TEST_PORT", "1521").parse::<u16>().expect("ORACLE_TEST_PORT"),
            "database": env("ORACLE_TEST_SERVICE", "FREEPDB1"),
            "username": env("ORACLE_TEST_USER", "system"),
            "password": env("ORACLE_TEST_PASSWORD", "oracle"),
        });

        let mut child = Command::new(env!("CARGO_BIN_EXE_oracle-plugin"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn oracle-plugin");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, responses) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let response =
                    serde_json::from_str(&line.unwrap()).expect("valid JSON-RPC response");
                if sender.send(response).is_err() {
                    break;
                }
            }
        });
        let mut plugin = Plugin {
            child,
            stdin,
            responses,
            next_id: 0,
            conn,
        };

        let settings = match std::env::var("ORACLE_CLIENT_LIB_DIR") {
            Ok(dir) => json!({ "client_lib_dir": dir }),
            Err(_) => json!({}),
        };
        plugin.call_raw("initialize", json!({ "settings": settings }));
        Some(plugin)
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let request =
            json!({ "jsonrpc": "2.0", "method": method, "params": params, "id": self.next_id });
        writeln!(self.stdin, "{request}").unwrap();
        self.stdin.flush().unwrap();
        self.next_id
    }

    fn receive(&self, id: u64) -> Value {
        let response = self
            .responses
            .recv_timeout(Duration::from_secs(30))
            .expect("plugin response");
        assert_eq!(response["id"], id, "response id for request {id}");
        response
    }

    fn call_raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.receive(id)
    }

    fn cancel(&mut self, id: u64) {
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc":"2.0","method":"cancel","params":{"id":id}})
        )
        .unwrap();
        self.stdin.flush().unwrap();
    }

    fn connect(&self) -> oracle::Connection {
        if let Ok(dir) = std::env::var("ORACLE_CLIENT_LIB_DIR") {
            oracle_plugin::settings::apply(&json!({ "client_lib_dir": dir }));
        }
        let host = self.conn["host"].as_str().unwrap();
        let port = self.conn["port"].as_u64().unwrap();
        let service = self.conn["database"].as_str().unwrap();
        oracle::Connection::connect(
            self.conn["username"].as_str().unwrap(),
            self.conn["password"].as_str().unwrap(),
            format!("{host}:{port}/{service}"),
        )
        .unwrap()
    }

    /// Call a method with the connection block merged in and return `result`,
    /// failing the test on a JSON-RPC error.
    fn call(&mut self, method: &str, mut params: Value) -> Value {
        params["params"] = self.conn.clone();
        let response = self.call_raw(method, params);
        if let Some(error) = response.get("error") {
            panic!("{method} failed: {error}");
        }
        response["result"].clone()
    }

    fn current_schema(&mut self) -> String {
        let result = self.call(
            "execute_query",
            json!({ "query": "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM DUAL" }),
        );
        result["rows"][0][0]
            .as_str()
            .expect("current Oracle schema")
            .to_owned()
    }

    fn exec(&mut self, sql: &str) {
        self.call("execute_query", json!({ "query": sql }));
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn metadata_query_and_crud_round_trip() {
    let Some(mut p) = Plugin::start() else {
        eprintln!("ORACLE_TEST_HOST not set; skipping live Oracle test");
        return;
    };
    let schema = p.current_schema();

    assert_eq!(
        p.call("test_connection", json!({})),
        json!({ "success": true })
    );
    let version = p.call(
        "execute_query",
        json!({ "query": "SELECT version FROM product_component_version WHERE product LIKE 'Oracle%Database%'" }),
    );
    let major: u32 = version["rows"][0][0]
        .as_str()
        .unwrap()
        .split('.')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let identity = if major >= 12 {
        " GENERATED BY DEFAULT AS IDENTITY"
    } else {
        ""
    };
    let metadata = p.call("get_connection_metadata", json!({}));
    let negotiated_metadata = p.call(
        "get_connection_metadata",
        json!({ "supported_capability_overrides": ["routine_debug"] }),
    );
    let identity_sql = p.call_raw(
        "get_create_table_sql",
        json!({
            "table_name": "TABULARIS_IDENTITY_PREVIEW",
            "columns": [{"name": "ID", "data_type": "NUMBER", "is_auto_increment": true}],
            "params": p.conn,
        }),
    );
    if major < 12 {
        assert_eq!(metadata["capabilities"]["auto_increment_keyword"], "");
        assert_eq!(metadata["capabilities"]["server_session_cancel"], false);
        assert!(metadata["capabilities"].get("routine_debug").is_none());
        assert_eq!(negotiated_metadata["capabilities"]["routine_debug"], false);
        let types = metadata["data_types"].as_array().unwrap();
        assert!(types.iter().any(|ty| ty["name"] == "NUMBER"));
        assert!(types
            .iter()
            .all(|ty| ty["name"] != "JSON" && ty["supports_auto_increment"] == false));
        assert_eq!(identity_sql["error"]["code"], -32602);
    } else if major < 18 {
        assert_eq!(
            metadata,
            json!({ "capabilities": { "server_session_cancel": false } })
        );
    } else {
        assert_eq!(metadata, json!({}));
        assert_eq!(negotiated_metadata, metadata);
        assert!(identity_sql["result"][0]
            .as_str()
            .unwrap()
            .contains(identity));
    }

    // Idempotent fixture: drop leftovers from an aborted run first.
    for stmt in [
        "DROP VIEW TABULARIS_LIVE_V",
        "DROP TABLE TABULARIS_LIVE_ITEMS PURGE",
        "DROP TABLE TABULARIS_LIVE PURGE",
        "DROP FUNCTION TABULARIS_LIVE_FN",
    ] {
        let mut params = json!({ "query": stmt });
        params["params"] = p.conn.clone();
        p.call_raw("execute_query", params);
    }

    p.exec(&format!(
        "CREATE TABLE TABULARIS_LIVE (
           ID NUMBER{identity} PRIMARY KEY,
           NAME VARCHAR2(50) NOT NULL,
           AMOUNT NUMBER(10,2),
           BIG NUMBER(38),
           PAYLOAD CLOB,
           BYTES RAW(4),
           CREATED DATE DEFAULT SYSDATE)",
    ));
    p.exec("COMMENT ON TABLE TABULARIS_LIVE IS 'live test table'");
    p.exec("COMMENT ON COLUMN TABULARIS_LIVE.NAME IS 'display name'");
    let stmts = p.call(
        "get_add_column_sql",
        json!({ "schema": schema, "table": "TABULARIS_LIVE",
                "column": { "name": "EXTRA", "data_type": "VARCHAR2(20)" } }),
    );
    p.exec(stmts[0].as_str().unwrap());
    p.exec(
        "CREATE TABLE TABULARIS_LIVE_ITEMS (
           LIVE_ID NUMBER REFERENCES TABULARIS_LIVE(ID) ON DELETE CASCADE,
           SEQ NUMBER, CONSTRAINT TABULARIS_LIVE_ITEMS_PK PRIMARY KEY (LIVE_ID, SEQ))",
    );
    p.exec("CREATE VIEW TABULARIS_LIVE_V AS SELECT ID, NAME FROM TABULARIS_LIVE");
    p.exec(
        "CREATE OR REPLACE FUNCTION TABULARIS_LIVE_FN(p_x IN NUMBER) RETURN NUMBER AS
         BEGIN RETURN p_x * 2; END;",
    );

    // Metadata.
    let schemas = p.call("get_schemas", json!({}));
    assert!(schemas
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s == &json!(schema)));

    let tables = p.call("get_tables", json!({ "schema": schema }));
    let live = tables
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "TABULARIS_LIVE")
        .expect("TABULARIS_LIVE listed");
    assert_eq!(live["comment"], "live test table");

    let columns = p.call(
        "get_columns",
        json!({ "schema": schema, "table": "TABULARIS_LIVE" }),
    );
    let cols = columns.as_array().unwrap();
    assert_eq!(cols[0]["name"], "ID");
    assert_eq!(cols[0]["is_pk"], true);
    assert_eq!(cols[0]["is_auto_increment"], major >= 12);
    assert_eq!(cols[1]["comment"], "display name");
    assert_eq!(cols[1]["is_nullable"], false);
    assert!(cols.iter().any(|column| column["name"] == "EXTRA"));

    let fks = p.call(
        "get_foreign_keys",
        json!({ "schema": schema, "table": "TABULARIS_LIVE_ITEMS" }),
    );
    assert_eq!(fks.as_array().unwrap().len(), 1);
    assert_eq!(fks[0]["ref_table"], "TABULARIS_LIVE");

    let indexes = p.call(
        "get_indexes",
        json!({ "schema": schema, "table": "TABULARIS_LIVE_ITEMS" }),
    );
    assert!(!indexes.as_array().unwrap().is_empty());

    assert!(names(&p.call("get_views", json!({ "schema": schema })))
        .contains(&"TABULARIS_LIVE_V".to_string()));
    assert!(names(&p.call("get_routines", json!({ "schema": schema })))
        .contains(&"TABULARIS_LIVE_FN".to_string()));
    assert_eq!(
        names(&p.call(
            "get_routine_parameters",
            json!({ "schema": schema, "routine_name": "TABULARIS_LIVE_FN" }),
        )),
        vec!["P_X"]
    );
    if major < 12 {
        let debug = p.call_raw(
            "routine_debug",
            json!({
                "version": 1,
                "command": { "action": "preview", "target": {
                    "database": p.conn["database"], "schema": schema, "name": "TABULARIS_LIVE_FN",
                    "routine_type": "FUNCTION", "identity_args": ""
                }, "arguments": [{ "position": 1, "value": "21" }] },
                "params": p.conn,
            }),
        );
        assert_eq!(
            debug["error"]["message"],
            "Routine debugging is unavailable on Oracle 11g"
        );
    }

    let snapshot = p.call("get_schema_snapshot", json!({ "schema": schema }));
    assert!(names(&snapshot).contains(&"TABULARIS_LIVE_ITEMS".to_string()));

    // CRUD with bound values.
    let big = "123456789012345678901234567890";
    p.call(
        "insert_record",
        json!({
            "schema": schema,
            "table": "TABULARIS_LIVE",
            "data": { "ID": 1, "NAME": "alpha", "AMOUNT": 12.5, "BIG": big, "PAYLOAD": "hello" },
        }),
    );
    p.call(
        "insert_record",
        json!({ "schema": schema, "table": "TABULARIS_LIVE", "data": { "ID": 2, "NAME": "beta" } }),
    );
    p.call(
        "update_record",
        json!({
            "schema": schema,
            "table": "TABULARIS_LIVE",
            "pk_map": { "ID": 2 },
            "col_name": "NAME",
            "new_val": "gamma",
        }),
    );

    let result = p.call(
        "execute_query",
        json!({
            "query": "SELECT ID, NAME, AMOUNT, BIG, PAYLOAD FROM TABULARIS_LIVE ORDER BY ID;",
            "limit": 1,
            "page": 1,
        }),
    );
    assert_eq!(
        result["columns"],
        json!(["ID", "NAME", "AMOUNT", "BIG", "PAYLOAD"])
    );
    assert_eq!(result["rows"], json!([[1, "alpha", 12.5, big, "hello"]]));
    assert_eq!(result["pagination"]["has_more"], true);

    let page2 = p.call(
        "execute_query",
        json!({ "query": "SELECT NAME FROM TABULARIS_LIVE ORDER BY ID", "limit": 1, "page": 2 }),
    );
    assert_eq!(page2["columns"], json!(["NAME"]));
    assert_eq!(page2["rows"], json!([["gamma"]]));
    assert_eq!(page2["pagination"]["has_more"], false);

    let commented = p.call(
        "execute_query",
        json!({ "query": "SELECT 42 AS n FROM dual -- final comment", "limit": 1 }),
    );
    assert_eq!(commented["rows"], json!([[42]]));

    let duplicate_columns = p.call(
        "execute_query",
        json!({
            "query": "SELECT a.id, b.id FROM TABULARIS_LIVE a CROSS JOIN TABULARIS_LIVE b ORDER BY a.id, b.id",
            "limit": 1,
            "page": 2,
        }),
    );
    assert_eq!(duplicate_columns["columns"], json!(["ID", "ID"]));
    assert_eq!(duplicate_columns["rows"], json!([[1, 2]]));
    assert_eq!(duplicate_columns["pagination"]["has_more"], true);

    let cte = "WITH numbers AS (SELECT LEVEL AS n FROM dual CONNECT BY LEVEL <= 6) \
               SELECT n FROM numbers ORDER BY n DESC";
    let third_page = p.call(
        "execute_query",
        json!({ "query": cte, "limit": 2, "page": 3 }),
    );
    assert_eq!(third_page["columns"], json!(["N"]));
    assert_eq!(third_page["rows"], json!([[2], [1]]));
    assert_eq!(third_page["pagination"]["has_more"], false);
    let empty_page = p.call(
        "execute_query",
        json!({ "query": cte, "limit": 2, "page": 4 }),
    );
    assert_eq!(empty_page["columns"], json!(["N"]));
    assert_eq!(empty_page["rows"], json!([]));
    assert_eq!(empty_page["pagination"]["has_more"], false);

    if major >= 12 {
        let query = "WITH FUNCTION f(i NUMBER) RETURN NUMBER IS BEGIN RETURN i * 10; END; \
                     SELECT f(LEVEL) AS n FROM dual CONNECT BY LEVEL <= 5 ORDER BY n;";
        for (page, rows, has_more) in [
            (1, json!([[10], [20]]), true),
            (2, json!([[30], [40]]), true),
            (3, json!([[50]]), false),
            (4, json!([]), false),
        ] {
            let result = p.call(
                "execute_query",
                json!({ "query": query, "limit": 2, "page": page }),
            );
            assert_eq!(result["columns"], json!(["N"]));
            assert_eq!(result["rows"], rows);
            assert_eq!(result["pagination"]["page"], page);
            assert_eq!(result["pagination"]["has_more"], has_more);
        }
    }

    // Decimals wider than f64 come back with every digit.
    let wide = p.call(
        "execute_query",
        json!({ "query": "SELECT 1234567890123456789012345678.1234567891 AS WIDE, 1234.56 AS NARROW FROM DUAL" }),
    );
    assert_eq!(
        wide["rows"],
        json!([["1234567890123456789012345678.1234567891", 1234.56]])
    );

    p.call(
        "delete_record",
        json!({ "schema": schema, "table": "TABULARIS_LIVE", "pk_map": { "ID": 1 } }),
    );
    let remaining = p.call(
        "execute_query",
        json!({ "query": "SELECT COUNT(*) AS N FROM TABULARIS_LIVE" }),
    );
    assert_eq!(remaining["rows"], json!([[1]]));

    // PL/SQL keeps its terminator; the function is callable from SQL.
    let fn_result = p.call(
        "execute_query",
        json!({ "query": "SELECT TABULARIS_LIVE_FN(21) AS X FROM DUAL" }),
    );
    assert_eq!(fn_result["rows"], json!([[42]]));

    let invalid = format!("TABULARIS_BAD_{}", std::process::id());
    let compilation = p.call_raw(
        "execute_query",
        json!({
            "query": format!("CREATE PROCEDURE {invalid} AS BEGIN tabularis_missing_call; END;"),
            "params": p.conn,
        }),
    );
    let status = p.call(
        "execute_query",
        json!({ "query": format!("SELECT STATUS FROM USER_OBJECTS WHERE OBJECT_NAME = '{invalid}'") }),
    );
    p.exec(&format!("DROP PROCEDURE {invalid}"));
    assert_eq!(status["rows"], json!([["INVALID"]]));
    let diagnostic = compilation["error"]["message"].as_str().unwrap_or_default();
    assert!(diagnostic.contains("ORA-24344"), "{compilation}");
    assert!(diagnostic.contains("USER_ERRORS"), "{compilation}");

    // EXPLAIN returns raw `oracle-plan-json` for the TypeScript parser.
    for analyze in [false, true] {
        let plan = p.call(
            "explain_query",
            json!({ "query": "SELECT * FROM TABULARIS_LIVE_V", "analyze": analyze }),
        );
        assert_eq!(plan["engine"], "oracle");
        assert_eq!(plan["format"], "oracle-plan-json");
        let payload: Value = serde_json::from_str(plan["payload"].as_str().unwrap()).unwrap();
        assert_eq!(payload["version"], 1);
        assert_eq!(payload["statistics"], analyze);
        let rows = payload["plan"].as_array().unwrap();
        assert_eq!(rows[0]["id"], 0);
        assert_eq!(rows[0]["operation"], "SELECT STATEMENT");
        assert!(rows
            .iter()
            .any(|row| row["object_name"] == "TABULARIS_LIVE"));
        if analyze {
            assert!(rows.iter().any(|row| row["actual_rows"].is_number()));
        }
    }
    let mut dml = json!({ "query": "DELETE FROM TABULARIS_LIVE", "analyze": true });
    dml["params"] = p.conn.clone();
    assert_eq!(p.call_raw("explain_query", dml)["error"]["code"], -32602);

    p.exec("DROP VIEW TABULARIS_LIVE_V");
    p.exec("DROP FUNCTION TABULARIS_LIVE_FN");
    p.exec("DROP TABLE TABULARIS_LIVE_ITEMS PURGE");
    p.exec("DROP TABLE TABULARIS_LIVE PURGE");
}

#[test]
fn materialized_view_round_trip() {
    let Some(mut p) = Plugin::start() else { return };
    let schema = p.current_schema();
    let suffix = std::process::id();
    let source = format!("TABULARIS_SRC_{suffix}");
    let generated = format!("Mixed MV {suffix}");
    let existing = format!("TABULARIS_PRE_{suffix}");
    let target = |name: &str| json!({"schema":schema, "view_name":name});
    let scope = || json!({"schema":schema});
    p.exec(&format!("CREATE TABLE {source} (n NUMBER PRIMARY KEY)"));
    p.exec(&format!("INSERT INTO {source} VALUES (1)"));
    let select = format!("SELECT n FROM {source}");
    p.exec(&format!(
        "CREATE MATERIALIZED VIEW \"{generated}\" REFRESH COMPLETE ON DEMAND AS {select}"
    ));
    p.exec(&format!("CREATE TABLE {existing} (n NUMBER)"));
    p.exec(&format!("INSERT INTO {existing} VALUES (1)"));
    p.exec(&format!("CREATE MATERIALIZED VIEW {existing} ON PREBUILT TABLE REFRESH COMPLETE ON DEMAND AS {select}"));

    let views = p.call("get_materialized_views", scope());
    assert!(names(&views).contains(&generated));
    assert!(names(&views).contains(&existing));
    assert!(!names(&p.call("get_views", scope())).contains(&generated));
    for method in ["get_tables", "get_schema_snapshot"] {
        let tables = names(&p.call(method, scope()));
        assert!(tables.contains(&existing) && tables.contains(&source));
        assert!(!tables.contains(&generated));
    }
    for method in ["get_all_columns_batch", "get_all_foreign_keys_batch"] {
        let batch = p.call(method, scope());
        assert!(batch.get(&existing).is_some());
        assert!(batch.get(&generated).is_none());
    }
    let columns = p.call("get_materialized_view_columns", target(&generated));
    assert_eq!(names(&columns), ["N"]);
    assert_eq!(
        p.call("get_materialized_view_definition", target(&generated)),
        select
    );
    let read = |p: &mut Plugin| {
        p.call(
            "execute_query",
            json!({
                "query":format!("SELECT n FROM \"{generated}\" ORDER BY n")
            }),
        )["rows"]
            .clone()
    };
    p.exec(&format!("INSERT INTO {source} VALUES (2)"));
    assert_eq!(read(&mut p), json!([[1]]));
    assert_eq!(
        p.call("refresh_materialized_view", target(&generated)),
        Value::Null
    );
    assert_eq!(read(&mut p), json!([[1], [2]]));
    let failure = p.call_raw(
        "refresh_materialized_view",
        json!({
            "params":p.conn, "schema":schema, "view_name": "TABULARIS_MISSING_MV"
        }),
    );
    assert!(failure["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Could not refresh materialized view"));
    p.exec(&format!("DROP MATERIALIZED VIEW \"{generated}\""));
    p.exec(&format!("DROP MATERIALIZED VIEW {existing}"));
    p.exec(&format!("DROP TABLE {existing} PURGE"));
    p.exec(&format!("DROP TABLE {source} PURGE"));
}

#[test]
fn server_sessions_waits_cancel_and_terminate() {
    let Some(mut p) = Plugin::start() else {
        eprintln!("ORACLE_TEST_HOST not set; skipping live Oracle server sessions test");
        return;
    };

    let table = format!("TABULARIS_SESS_{}", std::process::id());
    let _ = p.call_raw(
        "execute_query",
        json!({ "query": format!("DROP TABLE {table} PURGE"), "params": p.conn }),
    );
    p.exec(&format!(
        "CREATE TABLE {table} (ID NUMBER PRIMARY KEY, VAL NUMBER NOT NULL)"
    ));
    p.exec(&format!("INSERT INTO {table} (ID, VAL) VALUES (1, 0)"));

    let version_res = p.call(
        "execute_query",
        json!({ "query": "SELECT version FROM product_component_version WHERE product LIKE 'Oracle%Database%'" }),
    );
    let major: u32 = version_res["rows"][0][0]
        .as_str()
        .unwrap()
        .split('.')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    // Open a holder connection (autocommit off) and lock row 1.
    let holder = p.connect();
    let holder_id: String = holder
        .query_row_as(
            "SELECT SID || ',' || SERIAL# FROM V$SESSION WHERE SID = TO_NUMBER(SYS_CONTEXT('USERENV', 'SID'))",
            &[],
        )
        .expect("holder session id");
    holder
        .execute(&format!("UPDATE {table} SET VAL = 1 WHERE ID = 1"), &[])
        .expect("holder row lock");

    // Open a waiter connection on a background thread blocked on row 1.
    let waiter = p.connect();
    let waiter_id: String = waiter
        .query_row_as(
            "SELECT SID || ',' || SERIAL# FROM V$SESSION WHERE SID = TO_NUMBER(SYS_CONTEXT('USERENV', 'SID'))",
            &[],
        )
        .expect("waiter session id");
    let waiter_sql = format!("UPDATE {table} SET VAL = 2 WHERE ID = 1");
    let waiter_handle = std::thread::spawn(move || waiter.execute(&waiter_sql, &[]).map(|_| ()));

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Poll until the blocking wait edge (waiter -> holder) is reported.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let waits_resp = p.call("list_server_session_waits", json!({}));
            assert_eq!(waits_resp["status"], json!("available"), "{waits_resp}");
            let has_edge = waits_resp["waits"].as_array().unwrap().iter().any(|w| {
                w["waiting_session_id"] == json!(waiter_id)
                    && w["blocking_session_id"] == json!(holder_id)
            });
            if has_edge {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for edge {waiter_id} -> {holder_id}; got {waits_resp}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // Verify list_server_sessions includes holder (inactive, command/query null),
        // waiter (active/waiting), and the plugin's own session (is_current: true).
        let sessions = p.call("list_server_sessions", json!({}));
        let list = sessions.as_array().expect("sessions array");
        assert!(
            list.iter().any(|s| s["is_current"] == json!(true)),
            "expected plugin's own session to be marked is_current"
        );
        let holder_row = list
            .iter()
            .find(|s| s["id"] == json!(holder_id))
            .unwrap_or_else(|| panic!("holder {holder_id} missing from sessions"));
        assert_eq!(holder_row["state"], json!("inactive"), "{holder_row}");
        assert!(holder_row["command"].is_null(), "{holder_row}");
        assert!(holder_row["query"].is_null(), "{holder_row}");

        let waiter_row = list
            .iter()
            .find(|s| s["id"] == json!(waiter_id))
            .unwrap_or_else(|| panic!("waiter {waiter_id} missing from sessions"));
        assert!(
            waiter_row["query"]
                .as_str()
                .is_some_and(|q| q.contains(&table)),
            "expected waiter query to reference {table}: {waiter_row}"
        );

        // Cancel works on Oracle 18c+; earlier versions advertise server_session_cancel=false
        // and return -32601 unsupported.
        if major >= 18 {
            assert_eq!(
                p.call("cancel_server_session", json!({ "session_id": waiter_id })),
                Value::Null
            );
        } else {
            let mut cancel_params = json!({ "session_id": waiter_id });
            cancel_params["params"] = p.conn.clone();
            let err = p.call_raw("cancel_server_session", cancel_params);
            assert_eq!(err["error"]["code"], -32601, "{err}");
        }

        // Terminate the holder session (succeeds even when Oracle returns ORA-00031).
        assert_eq!(
            p.call(
                "terminate_server_session",
                json!({ "session_id": holder_id })
            ),
            Value::Null
        );
    }));

    drop(holder);
    let _ = waiter_handle.join();
    let _ = p.call_raw(
        "execute_query",
        json!({ "query": format!("DROP TABLE {table} PURGE"), "params": p.conn }),
    );
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn routine_management_round_trip() {
    let Some(mut p) = Plugin::start() else { return };
    let schema = p.current_schema();
    let pkg = format!("TABULARIS_PKG_{}", std::process::id());
    let spec = format!(
        "CREATE OR REPLACE PACKAGE {pkg} AS
        PROCEDURE run;
        PROCEDURE run(v IN VARCHAR2, n OUT NUMBER);
        FUNCTION f(v IN NUMBER) RETURN NUMBER;
        FUNCTION f(v IN VARCHAR2) RETURN VARCHAR2;
        PROCEDURE inc(v IN OUT NUMBER);
    END;"
    );
    let body = format!(
        "CREATE OR REPLACE PACKAGE BODY {pkg} AS
        PROCEDURE run IS BEGIN NULL; END;
        PROCEDURE run(v IN VARCHAR2, n OUT NUMBER) IS BEGIN n := LENGTH(v); END;
        FUNCTION f(v IN NUMBER) RETURN NUMBER IS BEGIN RETURN v + 1; END;
        FUNCTION f(v IN VARCHAR2) RETURN VARCHAR2 IS BEGIN RETURN v || '!'; END;
        PROCEDURE inc(v IN OUT NUMBER) IS BEGIN v := v + 2; END;
    END;"
    );
    p.exec(&spec);
    p.exec(&body);
    let list = p.call("get_routines", json!({"schema":schema}));
    let members: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| {
            row["name"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{pkg}."))
        })
        .collect();
    assert_eq!(members.len(), 5);
    let target = |member: &str, signature: &str| {
        let name = format!("{pkg}.{member}");
        let entry = members
            .iter()
            .find(|row| row["name"] == name && row["identity_args"] == signature)
            .unwrap();
        json!({"schema":schema,"routine_name":name,"identity_args":signature,"routine_type":entry["routine_type"]})
    };
    let no_args = target("RUN", "");
    assert_eq!(p.call("get_routine_parameters", no_args.clone()), json!([]));
    let out = target("RUN", "V IN VARCHAR2, N OUT NUMBER");
    let args = p.call("get_routine_parameters", out.clone());
    assert_eq!(names(&args), ["V", "N"]);
    assert_eq!(args[1]["mode"], "OUT");
    let source = p.call("get_routine_definition", out.clone());
    assert!(source.as_str().unwrap().contains("PACKAGE BODY"));
    let ddl = p.call("get_routine_edit_script", out.clone());
    let scripts: Vec<_> = ddl.as_str().unwrap().split("\n/\n").collect();
    assert_eq!(scripts.len(), 2);
    for script in scripts {
        assert!(script.starts_with("CREATE OR REPLACE"));
        p.exec(script);
    }
    let run = |p: &mut Plugin, mut target: Value, args: Value| {
        target["args"] = args;
        let script = p.call("build_routine_call_sql", target);
        p.call("execute_query", json!({"query":script}))["rows"].clone()
    };
    assert_eq!(run(&mut p, no_args, json!([])), json!([]));
    let text = json!({"name":"V","mode":"IN","value":"O'Brien","is_raw":false});
    let number = json!({"name":"V","mode":"IN","value":"5","is_raw":true});
    assert_eq!(
        run(&mut p, target("F", "V IN NUMBER"), json!([number])),
        json!([[6]])
    );
    assert_eq!(
        run(&mut p, target("F", "V IN VARCHAR2"), json!([text])),
        json!([["O'Brien!"]])
    );
    assert_eq!(
        run(
            &mut p,
            out.clone(),
            json!([text,{"name":"N","mode":"OUT","value":null}])
        ),
        json!([["N: 7"]])
    );
    assert_eq!(
        run(
            &mut p,
            target("INC", "V INOUT NUMBER"),
            json!([{"name":"V","mode":"INOUT","value":"7","is_raw":true}])
        ),
        json!([["V: 9"]])
    );
    let mut call = out.clone();
    call["args"] = json!([text, {"name":"N","mode":"OUT","value":null}]);
    let script = p.call("build_routine_call_sql", call);
    let table = format!("TABULARIS_OUT_{}", std::process::id());
    p.exec(&format!("CREATE TABLE {table} (n NUMBER)"));
    let batch = p.call(
        "execute_query_batch",
        json!({
            "session_id":"routine", "manual_commit":true,
            "queries":[format!("INSERT INTO {table} VALUES (1)"), script]
        }),
    );
    assert_eq!(batch["results"][1]["result"]["rows"], json!([["N: 7"]]));
    assert_eq!(batch["in_transaction"], true);
    p.call("rollback_session", json!({"session_id":"routine"}));
    assert_eq!(
        p.call(
            "execute_query",
            json!({"query":format!("SELECT n FROM {table}")})
        )["rows"],
        json!([])
    );
    p.exec(&format!("DROP TABLE {table} PURGE"));

    let mut drop = out;
    drop["params"] = p.conn.clone();
    let error = p.call_raw("drop_routine", drop);
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("package member"));
    p.exec(&format!("DROP PACKAGE {pkg}"));
}

#[test]
fn routine_templates_and_compiler_diagnostics() {
    let Some(mut p) = Plugin::start() else { return };
    let schema = p.current_schema();
    for kind in ["FUNCTION", "PROCEDURE"] {
        let name = format!("TABULARIS_{}_{:X}", &kind[..1], std::process::id());
        let sql = p.call(
            "routine_create_template",
            json!({"schema":schema,"routine_type":kind}),
        );
        let script = sql.as_str().unwrap().replace(&format!("MY_{kind}"), &name);
        p.exec(&script);
        let target = json!({"schema":schema,"routine_type":kind,"routine_name":name});
        let edit = p.call("get_routine_edit_script", target.clone());
        p.exec(edit.as_str().unwrap());
        assert_eq!(p.call("drop_routine", target), Value::Null);
    }
    let name = format!("TABULARIS_BAD_{}", std::process::id());
    let bad = format!("CREATE OR REPLACE PROCEDURE {name} IS\nBEGIN\n  missing_routine;\nEND;");
    let response = p.call_raw("execute_query", json!({"params":p.conn,"query":bad}));
    let message = response["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("3:") && message.contains("PLS-"),
        "{message}"
    );
    p.exec(&format!("DROP PROCEDURE {name}"));
}

#[test]
fn trigger_round_trip() {
    let Some(mut p) = Plugin::start() else {
        eprintln!("ORACLE_TEST_HOST not set; skipping live Oracle trigger test");
        return;
    };
    let schema = p.current_schema();
    let target = |name: &str| json!({"schema": schema, "trigger_name": name, "table_name": ""});
    let save = |sql: &str| json!({"schema": schema, "trigger_sql": sql});
    let list = || json!({"schema": schema});
    let suffix = std::process::id();
    let table = format!("TABULARIS_T_{suffix}");
    let view = format!("TABULARIS_V_{suffix}");
    let schema_trigger = format!("TABULARIS_S_{suffix}");
    let mixed = format!("Mixed Trigger {suffix}");
    p.exec(&format!("CREATE TABLE {table} (n NUMBER)"));
    p.exec(&format!("CREATE VIEW {view} AS SELECT n FROM {table}"));

    let sql = format!("CREATE TRIGGER \"{mixed}\" BEFORE INSERT ON {table} FOR EACH ROW\nBEGIN\n :NEW.n := 42;\nEND;");
    assert_eq!(p.call("create_trigger", save(&sql)), Value::Null);
    let definition = p.call("get_trigger_definition", target(&mixed));
    let definition = definition.as_str().unwrap();
    assert!(definition.starts_with("CREATE OR REPLACE"));
    assert!(definition.ends_with("END;"));
    p.call(
        "create_trigger",
        save(&definition.replace(":= 42;", ":= 73;")),
    );
    p.exec(&format!("INSERT INTO {table} VALUES (1)"));
    let rows = p.call(
        "execute_query",
        json!({"query": format!("SELECT n FROM {table}")}),
    );
    assert_eq!(rows["rows"], json!([[73]]));

    let active = p.call("get_trigger_definition", target(&mixed));
    let invalid = format!("CREATE OR REPLACE TRIGGER \"{mixed}\" BEFORE INSERT ON {table} FOR EACH ROW\nBEGIN\n :NEW.missing := 1;\nEND;");
    let response = p.call_raw(
        "create_trigger",
        json!({"params": p.conn, "schema": schema, "trigger_sql": invalid}),
    );
    let error = response["error"]["message"].as_str().unwrap();
    assert!(
        error.contains("compilation errors") && error.contains("PLS-"),
        "{error}"
    );
    assert!(
        error.contains("previous definition has been replaced"),
        "{error}"
    );
    let stored = p.call("get_trigger_definition", target(&mixed));
    assert!(stored.as_str().unwrap().contains(":NEW.missing"));
    let blocked = p.call_raw(
        "execute_query",
        json!({"params": p.conn, "query": format!("INSERT INTO {table} VALUES (1)")}),
    );
    assert!(
        blocked["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ORA-04098"),
        "{blocked}"
    );
    p.call("create_trigger", save(active.as_str().unwrap()));
    p.exec(&format!("INSERT INTO {table} VALUES (1)"));
    let rows = p.call(
        "execute_query",
        json!({"query": format!("SELECT n FROM {table} ORDER BY n")}),
    );
    assert_eq!(rows["rows"], json!([[73], [73]]));
    p.exec(&format!("ALTER TRIGGER \"{mixed}\" DISABLE"));
    let disabled = p.call("get_trigger_definition", target(&mixed));
    p.call("create_trigger", save(disabled.as_str().unwrap()));
    let triggers = p.call("get_triggers", list());
    let row = triggers
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == mixed)
        .unwrap();
    assert_eq!(row["table_name"], table);
    assert_eq!(row["event"], "INSERT");
    assert!(row["timing"].as_str().unwrap().contains("DISABLED"));
    p.exec(&format!("INSERT INTO {table} VALUES (2)"));
    let rows = p.call(
        "execute_query",
        json!({"query": format!("SELECT n FROM {table} ORDER BY n")}),
    );
    assert_eq!(rows["rows"], json!([[2], [73], [73]]));

    let compound = format!("TABULARIS_C_{suffix}");
    let instead = format!("TABULARIS_I_{suffix}");
    for (name, clause, base) in [
        (&compound, format!("FOR INSERT OR UPDATE ON {table} COMPOUND TRIGGER\nAFTER STATEMENT IS BEGIN NULL; END AFTER STATEMENT;\nEND;"), table.as_str()),
        (&instead, format!("INSTEAD OF INSERT ON {view} BEGIN NULL; END;"), view.as_str()),
        (&schema_trigger, "AFTER CREATE ON SCHEMA BEGIN NULL; END;".to_owned(), ""),
    ] {
        p.call("create_trigger", save(&format!("CREATE TRIGGER {name} {clause}")));
        let triggers = p.call("get_triggers", list());
        let row = triggers.as_array().unwrap().iter().find(|row| row["name"] == name.as_str()).unwrap();
        assert_eq!(row["table_name"], base);
        let definition = p.call("get_trigger_definition", target(name));
        p.call("create_trigger", save(definition.as_str().unwrap()));
        p.call("drop_trigger", target(name));
    }
    let bad_sql = format!(
        "CREATE OR REPLACE TRIGGER \"{mixed}\" BEFORE INSERT ON missing_table BEGIN NULL; END;"
    );
    let response = p.call_raw(
        "create_trigger",
        json!({"params": p.conn, "schema": schema, "trigger_sql": bad_sql}),
    );
    assert!(response.get("error").is_some());
    assert_eq!(p.call("get_trigger_definition", target(&mixed)), disabled);
    let response = p.call_raw(
        "create_trigger",
        json!({"params": p.conn, "schema": schema, "trigger_sql": "DROP TABLE nonexistent_table"}),
    );
    assert_eq!(response["error"]["code"], -32602);
    p.call("drop_trigger", target(&mixed));
    assert!(!names(&p.call("get_triggers", list())).contains(&mixed));
    p.exec(&format!("DROP VIEW {view}"));
    p.exec(&format!("DROP TABLE {table} PURGE"));
}

#[test]
fn cancel_and_timeout_are_isolated_by_tab() {
    let Some(mut p) = Plugin::start() else { return };
    let observer = p.connect();
    // A CPU-bound SELECT also works on servers that only process in-band
    // breaks while executing SQL, e.g. Oracle Free with DISABLE_OOB=ON.
    let sql = "WITH nums AS (SELECT LEVEL n FROM dual CONNECT BY LEVEL <= 2000) \
               SELECT SUM(a.n*b.n*c.n) FROM nums a, nums b, nums c";
    let sid = |p: &mut Plugin, tab: &str| {
        let result = p.call(
            "execute_query",
            json!({
                "session_id": tab, "query": "SELECT SYS_CONTEXT('USERENV','SID') FROM dual"
            }),
        );
        result["rows"][0][0].as_str().unwrap().to_owned()
    };
    let a = sid(&mut p, "a");
    let b = sid(&mut p, "b");
    assert_ne!(a, b);
    let query = json!({"params":p.conn, "session_id":"a", "query":sql});
    let id = p.send("execute_query", query.clone());

    // Wait for the server to confirm execution before sending Stop.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let count: i64 = observer.query_row_as(
            "SELECT COUNT(*) FROM v$session WHERE sid = :1 AND status = 'ACTIVE' AND command = 3",
            &[&a],
        ).unwrap();
        if count == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "query never reached the server");
        std::thread::sleep(Duration::from_millis(20));
    }
    let queued = p.send("execute_query", query.clone());
    assert_eq!(sid(&mut p, "b"), b);
    assert!(p.call("get_schemas", json!({})).is_array());
    p.cancel(queued);
    assert!(p.receive(queued)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("before execution"));
    p.cancel(id);
    let response = p.receive(id);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ORA-01013"),
        "{response}"
    );
    p.cancel(id);
    assert_eq!(sid(&mut p, "a"), a);

    let mut timed = query;
    timed["params"]["query_timeout_secs"] = json!(1);
    let started = Instant::now();
    let response = p.call_raw("execute_query", timed);
    let message = response["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("timed out") && message.contains("ORA-01013"),
        "{response}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(sid(&mut p, "a"), a);
    assert_eq!(
        p.call_raw("release_session", json!({"session_id":"a"}))["result"],
        Value::Null
    );
    assert_eq!(sid(&mut p, "b"), b);
    let remaining: i64 = observer
        .query_row_as("SELECT COUNT(*) FROM v$session WHERE sid = :1", &[&a])
        .unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn manual_commit_round_trip() {
    let Some(mut p) = Plugin::start() else { return };
    let table = format!("TABULARIS_TX_{}", std::process::id());
    let insert = |n: i32| format!("INSERT INTO {table} VALUES ({n})");
    let select = format!("SELECT n FROM {table} ORDER BY n");
    let run = |p: &mut Plugin, tab: &str, sql: &str| {
        p.call(
            "execute_query",
            json!({"session_id": tab, "query":sql, "manual_commit":true}),
        )
    };
    let session = |tab: &str| json!({"session_id":tab});
    let state = |p: &mut Plugin, tab: &str| {
        p.call("get_session_state", session(tab))["in_transaction"]
            .as_bool()
            .unwrap()
    };
    let visible = |p: &mut Plugin| p.call("execute_query", json!({"query":select}))["rows"].clone();
    p.exec(&format!("CREATE TABLE {table} (n NUMBER PRIMARY KEY)"));
    assert!(!state(&mut p, "unknown"));
    assert_eq!(run(&mut p, "a", &select)["in_transaction"], false);
    assert_eq!(run(&mut p, "a", &insert(1))["in_transaction"], true);
    assert!(state(&mut p, "a"));
    assert_eq!(run(&mut p, "a", &select)["result"]["rows"], json!([[1]]));
    assert_eq!(run(&mut p, "b", &select)["result"]["rows"], json!([]));
    assert_eq!(visible(&mut p), json!([]));
    assert_eq!(run(&mut p, "b", &insert(2))["in_transaction"], true);
    let error = run(&mut p, "a", &insert(1));
    assert!(
        error["error"].as_str().unwrap().contains("ORA-00001"),
        "{error}"
    );
    assert_eq!(error["in_transaction"], true);
    assert_eq!(
        p.call("rollback_session", session("a"))["in_transaction"],
        false
    );
    assert!(state(&mut p, "b"));
    assert_eq!(
        p.call("commit_session", session("b"))["in_transaction"],
        false
    );
    assert_eq!(visible(&mut p), json!([[2]]));

    let batch = p.call("execute_query_batch", json!({
        "session_id":"a", "manual_commit":true, "queries":[insert(3), select, insert(3), insert(4)]
    }));
    assert_eq!(batch["in_transaction"], true);
    assert_eq!(batch["results"][1]["result"]["rows"], json!([[2], [3]]));
    assert!(batch["results"][2]["error"]
        .as_str()
        .unwrap()
        .contains("ORA-00001"));
    assert_eq!(batch["results"].as_array().unwrap().len(), 3);
    assert_eq!(
        run(&mut p, "a", "BEGIN COMMIT; END;")["in_transaction"],
        false
    );
    assert_eq!(visible(&mut p), json!([[2], [3]]));
    assert_eq!(run(&mut p, "a", &insert(4))["in_transaction"], true);
    let ddl = format!("ALTER TABLE {table} ADD (note VARCHAR2(10))");
    assert_eq!(run(&mut p, "a", &ddl)["in_transaction"], false);
    assert_eq!(visible(&mut p), json!([[2], [3], [4]]));
    let auto = p.call("execute_query", json!({"session_id":"a", "query":select}));
    assert_eq!(auto["rows"], json!([[2], [3], [4]]));

    let update = format!("UPDATE {table} SET n = 5 WHERE n = 4");
    assert_eq!(run(&mut p, "a", &update)["in_transaction"], true);
    let invalid = p.call_raw(
        "execute_query",
        json!({"params":p.conn, "session_id":"a", "query":update}),
    );
    assert!(invalid.get("error").is_some());
    assert!(state(&mut p, "a"));
    assert_eq!(p.call("release_session", session("a")), Value::Null);
    assert!(!state(&mut p, "a"));
    assert_eq!(visible(&mut p), json!([[2], [3], [4]]));
    p.exec(&format!("DROP TABLE {table} PURGE"));
}
