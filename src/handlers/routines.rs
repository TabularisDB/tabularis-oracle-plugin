//! Oracle exposes callable package members in ALL_PROCEDURES. The parent
//! package is a compilation unit, so its members share the same source.

use serde_json::{json, Value};

use super::{cell_i64, cell_str, connect, req_str, req_str_any, resolve_schema, respond};
use crate::client::Client;
use crate::error::PluginError;
use crate::utils::identifiers::{qualify, quote, quote_literal};

struct Parameter {
    name: String,
    data_type: String,
    mode: String,
    position: i64,
}

struct Routine {
    object: String,
    member: Option<String>,
    subprogram: i64,
    kind: &'static str,
    parameters: Vec<Parameter>,
    return_type: Option<String>,
}

impl Routine {
    fn name(&self) -> String {
        match &self.member {
            Some(member) => format!("{}.{}", self.object, member),
            None => self.object.clone(),
        }
    }

    fn qualified(&self, owner: &str) -> String {
        let mut name = qualify(Some(owner), &self.object);
        if let Some(member) = &self.member {
            name.push('.');
            name.push_str(&quote(member));
        }
        name
    }

    fn signature(&self) -> String {
        self.parameters
            .iter()
            .map(|arg| format!("{} {} {}", arg.name, arg.mode, arg.data_type))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

// 11g has a placeholder argument for a procedure with no parameters.
// Newer releases omit that row. The outer join preserves both cases.
fn catalog(client: &Client, owner: &str, name: Option<&str>) -> Result<Vec<Routine>, PluginError> {
    let mut sql = String::from(
        "SELECT p.object_name, p.procedure_name, p.subprogram_id, p.object_type, \
                a.argument_name, a.data_type, a.in_out, a.position, \
                a.type_owner, a.type_name, a.type_subname, a.pls_type \
         FROM all_procedures p LEFT JOIN all_arguments a \
           ON a.owner = p.owner AND a.object_id = p.object_id \
          AND a.subprogram_id = p.subprogram_id AND a.data_level = 0 \
         WHERE p.owner = :1 AND (p.object_type IN ('PROCEDURE', 'FUNCTION') \
            OR (p.object_type = 'PACKAGE' AND p.procedure_name IS NOT NULL))",
    );
    let mut args = vec![json!(owner)];
    if let Some(name) = name {
        sql.push_str(" AND (p.object_name = :2 OR p.object_name || '.' || p.procedure_name = :3)");
        args.extend([json!(name), json!(name)]);
    }
    sql.push_str(" ORDER BY p.object_name, p.subprogram_id, a.position");
    let rows = client.query(&sql, &args)?.rows;
    let mut routines: Vec<Routine> = Vec::new();
    for row in rows {
        let object = cell_str(&row, 0).unwrap_or_default();
        let subprogram = cell_i64(&row, 2);
        if routines
            .last()
            .is_none_or(|last| last.object != object || last.subprogram != subprogram)
        {
            routines.push(Routine {
                object,
                member: cell_str(&row, 1),
                subprogram,
                kind: if row[3] == "FUNCTION" {
                    "FUNCTION"
                } else {
                    "PROCEDURE"
                },
                parameters: Vec::new(),
                return_type: None,
            });
        }
        let Some(data_type) = cell_str(&row, 5) else {
            continue;
        };
        let routine = routines.last_mut().unwrap();
        let position = cell_i64(&row, 7);
        let data_type = if let (Some(schema), Some(name)) = (cell_str(&row, 8), cell_str(&row, 9)) {
            let mut ty = qualify(Some(&schema), &name);
            if let Some(subname) = cell_str(&row, 10) {
                ty.push('.');
                ty.push_str(&quote(&subname));
            }
            ty
        } else {
            cell_str(&row, 11).unwrap_or(data_type)
        };
        if position == 0 {
            routine.kind = "FUNCTION";
            routine.return_type = Some(data_type);
        } else if let Some(name) = cell_str(&row, 4) {
            let mode = cell_str(&row, 6).unwrap_or_default().replace('/', "");
            routine.parameters.push(Parameter {
                name,
                data_type,
                mode,
                position,
            });
        }
    }
    Ok(routines)
}

fn lookup(client: &Client, owner: &str, params: &Value) -> Result<Routine, PluginError> {
    let name = req_str_any(params, &["routine_name", "routine"])?;
    let signature = params["identity_args"].as_str();
    let kind = params["routine_type"].as_str();
    let mut matches = catalog(client, owner, Some(&name))?
        .into_iter()
        .filter(|routine| {
            routine.name() == name
                && kind.is_none_or(|kind| routine.kind.eq_ignore_ascii_case(kind))
                && signature.is_none_or(|s| routine.member.is_none() || routine.signature() == s)
        });
    let routine = matches.next().ok_or_else(|| {
        PluginError::invalid_params(format!("Routine {owner}.{name} was not found"))
    })?;
    if matches.next().is_some() {
        return Err(PluginError::invalid_params(format!(
            "Specify the overload of {owner}.{name} using identity_args"
        )));
    }
    Ok(routine)
}

pub fn list(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let routines = catalog(&client, &owner, None)?;
            let items = routines
                .into_iter()
                .map(|routine| {
                    let mut item = json!({
                        "name": routine.name(),
                        "routine_type": routine.kind,
                        "definition": Value::Null
                    });
                    if routine.member.is_some() {
                        item["identity_args"] = json!(routine.signature());
                    }
                    item
                })
                .collect();
            Ok(Value::Array(items))
        })(),
    )
}

pub fn parameters(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let routine = lookup(&client, &owner, params)?;
            let parameters = routine
                .parameters
                .into_iter()
                .map(|arg| {
                    json!({
                        "name": arg.name,
                        "data_type": arg.data_type,
                        "mode": arg.mode,
                        "ordinal_position": arg.position
                    })
                })
                .collect();
            Ok(Value::Array(parameters))
        })(),
    )
}

fn source(client: &Client, owner: &str, routine: &Routine) -> Result<String, PluginError> {
    let types = if routine.member.is_some() {
        "('PACKAGE', 'PACKAGE BODY')"
    } else {
        "('PROCEDURE', 'FUNCTION')"
    };
    let rows = client
        .query(
            &format!(
                "SELECT type, text FROM all_source WHERE owner = :1 AND name = :2 \
          AND type IN {types} ORDER BY type, line"
            ),
            &[json!(owner), json!(routine.object)],
        )?
        .rows;
    let mut source = String::new();
    let mut previous = None;
    for row in &rows {
        let kind = row[0].as_str();
        if previous.is_some() && previous != kind {
            source.push_str("\n/\n");
        }
        previous = kind;
        source.push_str(row[1].as_str().unwrap_or_default());
    }
    if source.is_empty() {
        return Err(PluginError::internal(format!(
            "Source for {owner}.{} is unavailable",
            routine.object
        )));
    }
    Ok(source)
}

pub fn definition(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let routine = lookup(&client, &owner, params)?;
            Ok(Value::String(source(&client, &owner, &routine)?))
        })(),
    )
}

pub fn edit_script(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let routine = lookup(&client, &owner, params)?;
            let mut types = vec![routine.kind];
            if routine.member.is_some() {
                types = vec!["PACKAGE_SPEC"];
                let body = client.query_single(
                    "SELECT object_name FROM all_objects WHERE owner = :1 \
                     AND object_name = :2 AND object_type = 'PACKAGE BODY'",
                    &[json!(owner), json!(routine.object)],
                )?;
                if body.is_some() {
                    types.push("PACKAGE_BODY");
                }
            }
            let mut scripts = Vec::new();
            for kind in types {
                let ddl = client
                    .query_single(
                        "SELECT SYS.DBMS_METADATA.GET_DDL(:1, :2, :3) FROM dual",
                        &[json!(kind), json!(routine.object), json!(owner)],
                    )?
                    .ok_or_else(|| PluginError::internal("Missing routine definition"))?;
                scripts.push(ddl.trim().to_owned());
            }
            Ok(Value::String(scripts.join("\n/\n")))
        })(),
    )
}

pub fn template(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let kind = req_str(params, "routine_type")?.to_ascii_uppercase();
            let schema = super::opt_str(params, "schema");
            let (name, body) = match kind.as_str() {
                "FUNCTION" => (
                    "MY_FUNCTION",
                    "(p_value IN NUMBER) RETURN NUMBER IS\nBEGIN\n    RETURN p_value;\nEND;",
                ),
                "PROCEDURE" => ("MY_PROCEDURE", " IS\nBEGIN\n    NULL;\nEND;"),
                _ => {
                    return Err(PluginError::invalid_params(
                        "Expected FUNCTION or PROCEDURE",
                    ))
                }
            };
            Ok(Value::String(format!(
                "CREATE OR REPLACE {kind} {}{body}",
                qualify(schema.as_deref(), name)
            )))
        })(),
    )
}

pub fn drop_routine(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let routine = lookup(&client, &owner, params)?;
            if routine.member.is_some() {
                return Err(PluginError::invalid_params(
                    "Oracle cannot drop an individual package member. \
                     Edit the package specification and body instead.",
                ));
            }
            client.execute(
                &format!("DROP {} {}", routine.kind, routine.qualified(&owner)),
                &[],
            )?;
            Ok(Value::Null)
        })(),
    )
}

// The generated block can also be run in a client with SERVEROUTPUT enabled.
pub(super) const OUTPUT_MARKER: &str = "/* tabularis:dbms_output */";

fn declaration(data_type: &str) -> Result<String, PluginError> {
    match data_type {
        "VARCHAR2" | "VARCHAR" | "CHAR" => Ok("VARCHAR2(32767)".into()),
        "NCHAR" | "NVARCHAR2" => Ok("NVARCHAR2(16383)".into()),
        "RAW" => Ok("RAW(32767)".into()),
        "PL/SQL BOOLEAN" => Ok("BOOLEAN".into()),
        "REF CURSOR" => Ok("SYS_REFCURSOR".into()),
        "NUMBER"
        | "INTEGER"
        | "PLS_INTEGER"
        | "BINARY_INTEGER"
        | "BINARY_FLOAT"
        | "BINARY_DOUBLE"
        | "FLOAT"
        | "DATE"
        | "TIMESTAMP"
        | "TIMESTAMP WITH TIME ZONE"
        | "TIMESTAMP WITH LOCAL TIME ZONE"
        | "CLOB"
        | "NCLOB"
        | "BLOB"
        | "BOOLEAN" => Ok(data_type.into()),
        // The catalog supplies fully quoted names for SQL and package types.
        name if name.starts_with('"') => Ok(name.into()),
        _ => Err(PluginError::invalid_params(format!(
            "Cannot declare a variable of type {data_type}"
        ))),
    }
}

fn input(arg: &Value) -> Result<String, PluginError> {
    match &arg["value"] {
        Value::Null => Ok("NULL".into()),
        Value::String(value) if arg["is_raw"] == true => {
            if value.trim().is_empty() {
                return Err(PluginError::invalid_params(
                    "A raw argument must contain an expression",
                ));
            }
            Ok(value.clone())
        }
        Value::String(value) => Ok(quote_literal(value)),
        _ => Err(PluginError::invalid_params(
            "Expected a string or null argument",
        )),
    }
}

fn invocation(routine: &Routine, owner: &str, args: &[Value]) -> Result<String, PluginError> {
    if args.len() != routine.parameters.len() {
        return Err(PluginError::invalid_params(
            "Argument count does not match the selected routine",
        ));
    }
    let mut declarations = Vec::new();
    let mut arguments = Vec::new();
    let mut outputs = Vec::new();
    let sql_function = routine.kind == "FUNCTION"
        && routine.parameters.iter().all(|arg| arg.mode == "IN")
        && routine.return_type.as_deref().is_some_and(|ty| {
            matches!(
                ty,
                "NUMBER"
                    | "VARCHAR2"
                    | "CHAR"
                    | "DATE"
                    | "TIMESTAMP"
                    | "CLOB"
                    | "BINARY_FLOAT"
                    | "BINARY_DOUBLE"
            )
        });
    for (param, arg) in routine.parameters.iter().zip(args) {
        if arg["name"] != param.name || arg["mode"] != param.mode {
            return Err(PluginError::invalid_params(
                "Arguments do not match the selected routine",
            ));
        }
        let name = quote(&param.name);
        let value = if param.mode == "OUT" {
            String::new()
        } else {
            input(arg)?
        };
        if sql_function {
            let expression = match param.data_type.as_str() {
                "NUMBER" | "DATE" | "TIMESTAMP" | "BINARY_DOUBLE" | "BINARY_FLOAT" => {
                    format!("CAST({value} AS {})", param.data_type)
                }
                "VARCHAR2" | "CHAR" => format!("CAST({value} AS VARCHAR2(4000))"),
                _ => value,
            };
            arguments.push(format!("{name} => {expression}"));
            continue;
        }
        let variable = format!("v_arg{}", param.position);
        let ty = declaration(&param.data_type)?;
        let init = if param.mode == "OUT" {
            String::new()
        } else {
            format!(" := {value}")
        };
        declarations.push(format!("    {variable} {ty}{init};"));
        arguments.push(format!("{name} => {variable}"));
        if param.mode != "IN" {
            outputs.push(output(&param.name, &variable, &ty)?);
        }
    }
    let mut call = routine.qualified(owner);
    if !arguments.is_empty() || routine.kind == "FUNCTION" {
        call.push_str(&format!("({})", arguments.join(", ")));
    }
    if sql_function {
        return Ok(format!("SELECT {call} AS result FROM dual"));
    }
    if let Some(ty) = &routine.return_type {
        let ty = declaration(ty)?;
        declarations.push(format!("    v_result {ty};"));
        outputs.push(output("RESULT", "v_result", &ty)?);
        call = format!("v_result := {call}");
    }
    let mut result = String::new();
    if !outputs.is_empty() {
        result.push_str(OUTPUT_MARKER);
        result.push('\n');
    }
    if !declarations.is_empty() {
        result.push_str("DECLARE\n");
        result.push_str(&declarations.join("\n"));
        result.push('\n');
    }
    result.push_str(&format!("BEGIN\n    {call};\n"));
    for line in outputs {
        result.push_str(&line);
        result.push('\n');
    }
    result.push_str("END;");
    Ok(result)
}

fn output(label: &str, variable: &str, ty: &str) -> Result<String, PluginError> {
    let expression = match ty {
        "BOOLEAN" => {
            format!("CASE WHEN {variable} THEN 'TRUE' WHEN NOT {variable} THEN 'FALSE' END")
        }
        "RAW(32767)" => format!("RAWTOHEX({variable})"),
        "CLOB" | "NCLOB" => format!("SYS.DBMS_LOB.SUBSTR({variable}, 4000, 1)"),
        name if matches!(name, "BLOB" | "SYS_REFCURSOR") || name.starts_with('"') => {
            return Err(PluginError::invalid_params(format!(
                "Cannot display {ty} as a scalar output"
            )))
        }
        _ => format!("TO_CHAR({variable})"),
    };
    Ok(format!(
        "    SYS.DBMS_OUTPUT.PUT_LINE({} || NVL({expression}, 'NULL'));",
        quote_literal(&format!("{label}: "))
    ))
}

pub fn call_sql(id: Value, params: &Value) -> Value {
    respond(
        id,
        (|| {
            let client = connect(params)?;
            let owner = resolve_schema(&client, params)?;
            let routine = lookup(&client, &owner, params)?;
            let args = params["args"]
                .as_array()
                .ok_or_else(|| PluginError::invalid_params("Missing routine arguments"))?;
            Ok(Value::String(invocation(&routine, &owner, args)?))
        })(),
    )
}
