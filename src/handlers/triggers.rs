//! Oracle trigger discovery and single-statement editing.

use serde_json::{json, Value};

use super::{cell_i64, cell_str, connect, req_str, resolve_schema, respond};
use crate::client::Client;
use crate::error::PluginError;
use crate::utils::identifiers::{qualify, quote};
use crate::utils::sql::trigger_target;

pub fn get_triggers(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let result = client.query(
                "SELECT trigger_name, table_name, triggering_event, trigger_type, status \
             FROM all_triggers WHERE owner = :1 ORDER BY trigger_name",
                &[json!(owner)],
            )?;
            let triggers = result
                .rows
                .iter()
                .map(|row| {
                    let mut timing = cell_str(row, 3).unwrap_or_default();
                    // The host displays timing and event together and has no status field.
                    if row[4] == "DISABLED" {
                        timing.push_str(" [DISABLED]");
                    }
                    json!({
                        "name": row[0],
                        "table_name": cell_str(row, 1).unwrap_or_default(),
                        "event": row[2],
                        "timing": timing,
                        "definition": Value::Null,
                    })
                })
                .collect();
            Ok(Value::Array(triggers))
        })(),
    )
}

pub fn get_trigger_definition(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let name = req_str(params, "trigger_name")?;
            let result = client.query(
                "SELECT DBMS_METADATA.GET_DDL('TRIGGER', trigger_name, owner), \
                 trigger_body, status FROM all_triggers WHERE owner = :1 AND trigger_name = :2",
                &[json!(owner), json!(name)],
            )?;
            let row = result.rows.first().ok_or_else(|| {
                PluginError::invalid_params(format!("Trigger {owner}.{name} was not found"))
            })?;
            let ddl = row[0]
                .as_str()
                .ok_or_else(|| PluginError::internal("Missing trigger definition"))?;
            let target = qualify(Some(&owner), &name);
            let disabled = row[2] == "DISABLED";
            let action = if disabled { "DISABLE" } else { "ENABLE" };
            // GET_DDL includes a second, client-side ALTER statement. The editor
            // sends exactly one statement, so preserve DISABLE in its header.
            let suffix = format!("ALTER TRIGGER {target} {action}");
            let mut sql = ddl
                .trim()
                .strip_suffix(&suffix)
                .ok_or_else(|| PluginError::internal("Unexpected Oracle trigger definition"))?
                .trim_end()
                .to_owned();
            if disabled {
                let body = row[1]
                    .as_str()
                    .and_then(|body| sql.strip_suffix(body.trim_end()))
                    .ok_or_else(|| {
                        PluginError::internal("Cannot locate the disabled trigger body")
                    })?;
                sql.insert_str(body.len(), "DISABLE\n");
            }
            Ok(Value::String(sql))
        })(),
    )
}

pub fn create_trigger(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let sql = req_str(params, "trigger_sql")?;
            let target = trigger_target(&sql)?;
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            if target
                .schema
                .as_ref()
                .is_some_and(|schema| schema != &owner)
            {
                return Err(PluginError::invalid_params(
                    "Trigger schema does not match the selected schema",
                ));
            }
            let qualified;
            let statement = if target.schema.is_none() {
                qualified = format!(
                    "{}{}.{}",
                    &sql[..target.offset],
                    quote(&owner),
                    &sql[target.offset..]
                );
                &qualified
            } else {
                &sql
            };
            let execution = client.execute(statement, &[]);
            if execution.is_err() && client.compilation_warning().is_none() {
                return execution.map(|_| Value::Null);
            }
            check_compilation(&client, &owner, &target.name)?;
            execution?;
            Ok(Value::Null)
        })(),
    )
}

fn check_compilation(client: &Client, owner: &str, name: &str) -> Result<(), PluginError> {
    let result = client.query(
        "SELECT line, position, text FROM all_errors \
         WHERE owner = :1 AND name = :2 AND type = 'TRIGGER' AND attribute = 'ERROR' \
         ORDER BY sequence",
        &[json!(owner), json!(name)],
    )?;
    if result.rows.is_empty() {
        return Ok(());
    }
    let errors = result
        .rows
        .iter()
        .map(|row| {
            format!(
                "{}:{} {}",
                cell_i64(row, 0),
                cell_i64(row, 1),
                row[2].as_str().unwrap_or_default().trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Err(PluginError::internal(format!(
        "Trigger {owner}.{name}: Oracle stored the trigger with compilation errors. Any previous definition has been replaced.\n{errors}"
    )))
}

pub fn drop_trigger(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let name = req_str(params, "trigger_name")?;
            let target = qualify(Some(&owner), &name);
            client.execute(&format!("DROP TRIGGER {target}"), &[])?;
            Ok(Value::Null)
        })(),
    )
}
