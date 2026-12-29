//! Materialized views use ALL_MVIEWS for their definitions and ALL_TAB_COLUMNS
//! for the columns of their storage tables.

use serde_json::{json, Value};

use super::{connect, metadata, req_str, resolve_schema, respond};
use crate::error::PluginError;
use crate::utils::identifiers::qualify;

pub fn list(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let result = client.query(
                "SELECT mview_name FROM all_mviews WHERE owner = :1 ORDER BY mview_name",
                &[json!(owner)],
            )?;
            Ok(Value::Array(
                result
                    .rows
                    .into_iter()
                    .map(|row| json!({"name": row[0], "schema": owner, "definition": Value::Null}))
                    .collect(),
            ))
        })(),
    )
}

pub fn columns(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let name = req_str(params, "view_name")?;
            let container = client
                .query_single(
                    "SELECT container_name FROM all_mviews WHERE owner = :1 AND mview_name = :2",
                    &[json!(owner), json!(name)],
                )?
                .ok_or_else(|| {
                    PluginError::invalid_params(format!(
                        "Materialized view {owner}.{name} was not found"
                    ))
                })?;
            let mut grouped = metadata::columns_grouped(&client, &owner, Some(&container))?;
            Ok(Value::Array(grouped.remove(&container).unwrap_or_default()))
        })(),
    )
}

pub fn definition(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let name = req_str(params, "view_name")?;
            let sql = client
                .query_single(
                    "SELECT query FROM all_mviews WHERE owner = :1 AND mview_name = :2",
                    &[json!(owner), json!(name)],
                )?
                .ok_or_else(|| {
                    PluginError::invalid_params(format!(
                        "Materialized view {owner}.{name} was not found"
                    ))
                })?;
            Ok(Value::String(sql.trim().to_owned()))
        })(),
    )
}

pub fn refresh(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let name = req_str(params, "view_name")?;
            let target = qualify(Some(&owner), &name);
            // DBMS_MVIEW is a public synonym for SYS.DBMS_SNAPSHOT.
            // Qualify the package so a local synonym cannot shadow it.
            client
                .execute(
                    "BEGIN SYS.DBMS_SNAPSHOT.REFRESH(list => :1); END;",
                    &[json!(target)],
                )
                .map_err(|error| {
                    let hint = if error.message.contains("ORA-01031")
                        || error.message.contains("PLS-00201")
                        || error.message.contains("ORA-00942")
                    {
                        " Check access to the view, its source objects and DBMS_MVIEW."
                    } else {
                        ""
                    };
                    PluginError::internal(format!(
                        "Could not refresh materialized view {target}: {}{hint}",
                        error.message
                    ))
                })?;
            Ok(Value::Null)
        })(),
    )
}
