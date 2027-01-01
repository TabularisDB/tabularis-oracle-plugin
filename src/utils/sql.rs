//! Lightweight SQL statement classification for Oracle.
//!
//! `execute_query` accepts arbitrary SQL, so we need to tell apart statements
//! that return rows (and can be paginated) from DML/DDL, and — Oracle-specific
//! — PL/SQL blocks, which must keep their trailing semicolon while plain SQL
//! statements must lose it (OCI rejects `SELECT 1 FROM DUAL;`).

fn skip_trivia(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        if let Some(comment) = sql.strip_prefix("--") {
            sql = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = sql.strip_prefix("/*") {
            sql = comment.split_once("*/").map_or("", |(_, rest)| rest);
        } else {
            return sql;
        }
    }
}

fn query_start(mut sql: &str) -> &str {
    loop {
        sql = skip_trivia(sql);
        let Some(tail) = sql.strip_prefix('(') else {
            return sql;
        };
        sql = tail;
    }
}

fn next_keyword<'a>(sql: &mut &'a str) -> &'a str {
    let remaining = skip_trivia(sql);
    let end = remaining
        .find(|ch: char| !ch.is_alphanumeric() && !matches!(ch, '_' | '$' | '#'))
        .unwrap_or(remaining.len());
    *sql = &remaining[end..];
    &remaining[..end]
}

/// The first SQL keyword in lowercase.
pub fn first_keyword(sql: &str) -> String {
    next_keyword(&mut query_start(sql)).to_ascii_lowercase()
}

/// Does this statement produce a result set we should read with a row cursor?
pub fn returns_rows(sql: &str) -> bool {
    matches!(first_keyword(sql).as_str(), "select" | "with")
}

/// Can we safely wrap this statement in `SELECT * FROM (...)` for
/// OFFSET/FETCH pagination and `SELECT COUNT(*) FROM (...)` counting?
pub fn is_wrappable(sql: &str) -> bool {
    let mut sql = query_start(sql);
    match next_keyword(&mut sql).to_ascii_lowercase().as_str() {
        "select" => true,
        "with" => {
            let kind = next_keyword(&mut sql);
            if !kind.eq_ignore_ascii_case("FUNCTION") && !kind.eq_ignore_ascii_case("PROCEDURE") {
                return true;
            }
            // FUNCTION and PROCEDURE can also name an ordinary CTE.
            skip_trivia(sql).starts_with('(') || next_keyword(&mut sql).eq_ignore_ascii_case("AS")
        }
        _ => false,
    }
}

/// Object keyword after CREATE, including Oracle's optional modifiers.
fn create_object<'a>(sql: &mut &'a str) -> &'a str {
    let mut keyword = next_keyword(sql);
    if keyword.eq_ignore_ascii_case("OR") && next_keyword(sql).eq_ignore_ascii_case("REPLACE") {
        keyword = next_keyword(sql);
    }
    if keyword.eq_ignore_ascii_case("EDITIONABLE") || keyword.eq_ignore_ascii_case("NONEDITIONABLE")
    {
        keyword = next_keyword(sql);
    }
    keyword
}

fn object_identifier(sql: &mut &str) -> Option<String> {
    let input = skip_trivia(sql);
    if let Some(quoted) = input.strip_prefix('"') {
        let (name, rest) = quoted.split_once('"')?;
        *sql = rest;
        return (!name.is_empty()).then(|| name.to_owned());
    }
    let name = next_keyword(sql);
    (!name.is_empty()).then(|| name.to_ascii_uppercase())
}

pub(crate) struct ObjectTarget {
    pub schema: Option<String>,
    pub name: String,
    pub offset: usize,
}

pub(crate) fn trigger_target(sql: &str) -> Result<ObjectTarget, crate::error::PluginError> {
    create_target(sql)
        .filter(|(kind, _)| *kind == "TRIGGER")
        .map(|(_, target)| target)
        .ok_or_else(|| {
            crate::error::PluginError::invalid_params("Expected a CREATE TRIGGER statement")
        })
}

pub(crate) fn create_target(sql: &str) -> Option<(&'static str, ObjectTarget)> {
    let mut rest = sql;
    if !next_keyword(&mut rest).eq_ignore_ascii_case("CREATE") {
        return None;
    }
    let kind = match create_object(&mut rest).to_ascii_uppercase().as_str() {
        "TRIGGER" => "TRIGGER",
        "FUNCTION" => "FUNCTION",
        "PROCEDURE" => "PROCEDURE",
        "PACKAGE" => {
            let mut tail = rest;
            if next_keyword(&mut tail).eq_ignore_ascii_case("BODY") {
                rest = tail;
                "PACKAGE BODY"
            } else {
                "PACKAGE"
            }
        }
        _ => return None,
    };
    let offset = sql.len() - skip_trivia(rest).len();
    let first = object_identifier(&mut rest)?;
    let (schema, name) = if let Some(tail) = skip_trivia(rest).strip_prefix('.') {
        rest = tail;
        (Some(first), object_identifier(&mut rest)?)
    } else {
        (None, first)
    };
    Some((
        kind,
        ObjectTarget {
            schema,
            name,
            offset,
        },
    ))
}

/// Is this a PL/SQL block or stored-code definition? Those keep their trailing
/// semicolon (it terminates the block), unlike plain SQL.
pub fn is_plsql(mut sql: &str) -> bool {
    while let Some(label) = skip_trivia(sql).strip_prefix("<<") {
        let Some((_, rest)) = label.split_once(">>") else {
            return false;
        };
        sql = rest;
    }
    let first = next_keyword(&mut sql);
    if first.eq_ignore_ascii_case("BEGIN") || first.eq_ignore_ascii_case("DECLARE") {
        return true;
    }
    if !first.eq_ignore_ascii_case("CREATE") {
        return false;
    }

    let mut object = create_object(&mut sql);
    if object.eq_ignore_ascii_case("AND") {
        let option = next_keyword(&mut sql);
        if option.eq_ignore_ascii_case("COMPILE") || option.eq_ignore_ascii_case("RESOLVE") {
            object = next_keyword(&mut sql);
        }
    }
    if object.eq_ignore_ascii_case("NOFORCE") {
        object = next_keyword(&mut sql);
    }
    match object.to_ascii_lowercase().as_str() {
        "function" | "procedure" | "package" | "trigger" | "type" | "class" => true,
        "java" => matches!(
            next_keyword(&mut sql).to_ascii_lowercase().as_str(),
            "source" | "class" | "resource"
        ),
        _ => false,
    }
}

/// Prepare a user statement for OCI: PL/SQL passes through untouched, plain
/// SQL loses trailing semicolons and whitespace.
pub fn prepare_statement(sql: &str) -> &str {
    let trimmed = sql.trim();
    if is_plsql(trimmed) {
        trimmed
    } else {
        trimmed.trim_end_matches(';').trim_end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_trigger_targets_without_parsing_the_body() {
        let sql = r#"/* note */ create or replace editionable trigger "My Schema" . "a.b" before insert on t"#;
        let target = trigger_target(sql).unwrap();
        assert_eq!(target.schema.as_deref(), Some("My Schema"));
        assert_eq!(target.name, "a.b");
        assert!(sql[target.offset..].starts_with(r#""My Schema""#));
        let sql = "create trigger /* comment */ t$1# before insert on t";
        let target = trigger_target(sql).unwrap();
        assert_eq!(target.schema, None);
        assert_eq!(target.name, "T$1#");
        assert!(sql[target.offset..].starts_with("t$1#"));
    }

    #[test]
    fn rejects_non_trigger_ddl_and_missing_names() {
        for sql in [
            "DROP TABLE t",
            "CREATE TABLE t",
            "CREATE TRIGGER",
            "CREATE TRIGGER x.",
            "CREATE TRIGGER \"",
            "CREATE OR TRIGGER t",
        ] {
            assert!(trigger_target(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn detects_first_keyword_case_insensitively() {
        assert_eq!(first_keyword("  SELECT 1 FROM DUAL"), "select");
        assert_eq!(first_keyword("\nWITH x AS (...)"), "with");
        assert_eq!(first_keyword("(select 1)"), "select");
    }

    #[test]
    fn classifies_row_returning_statements() {
        assert!(returns_rows("select * from t"));
        assert!(returns_rows(
            "WITH a AS (select 1 from dual) select * from a"
        ));
        assert!(!returns_rows("insert into t values (1)"));
        assert!(!returns_rows("update t set a = 1"));
        assert!(!returns_rows("create table t (id number)"));
        assert!(!returns_rows("begin null; end;"));
    }

    #[test]
    fn only_wraps_queries_without_inline_plsql() {
        assert!(is_wrappable("SELECT 1 FROM dual"));
        assert!(is_wrappable(
            "WITH n AS (SELECT 1 FROM dual) SELECT * FROM n"
        ));
        assert!(is_wrappable(
            "WITH function /* columns */ (n) AS (SELECT 1 FROM dual) SELECT n FROM function"
        ));
        assert!(is_wrappable(
            "WITH procedure AS (SELECT 1 FROM dual) SELECT * FROM procedure"
        ));
        assert!(!is_wrappable("-- note\nWITH /* local */ FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; SELECT f() FROM dual"));
        assert!(!is_wrappable(
            "WITH PROCEDURE p IS BEGIN NULL; END; SELECT 1 FROM dual"
        ));
        assert!(!is_wrappable("BEGIN NULL; END;"));
    }

    #[test]
    fn detects_plsql_blocks() {
        assert!(is_plsql("BEGIN null; END;"));
        assert!(is_plsql("declare x number; begin null; end;"));
        assert!(is_plsql(
            "CREATE OR REPLACE PROCEDURE p AS BEGIN NULL; END;"
        ));
        assert!(is_plsql("create or replace package body pkg as end;"));
        assert!(is_plsql(
            "CREATE TRIGGER trg BEFORE INSERT ON t BEGIN NULL; END;"
        ));
        assert!(!is_plsql("create table t (id number)"));
        assert!(!is_plsql("select 1 from dual"));
    }

    #[test]
    fn strips_semicolons_from_sql_but_not_plsql() {
        assert_eq!(
            prepare_statement("select 1 from dual; "),
            "select 1 from dual"
        );
        assert_eq!(
            prepare_statement("select 1 from dual ;;"),
            "select 1 from dual"
        );
        assert_eq!(prepare_statement("BEGIN null; END;"), "BEGIN null; END;");
    }

    #[test]
    fn preserves_terminators_for_commented_and_editioned_plsql() {
        for statement in [
            "/* package header */\nCREATE OR REPLACE PACKAGE p AS PROCEDURE f; END;",
            "CREATE OR REPLACE EDITIONABLE PACKAGE BODY p AS PROCEDURE f AS BEGIN NULL; END; END;",
            "CREATE NONEDITIONABLE /* note */ PROCEDURE p AS BEGIN NULL; END;",
            "-- description\n<<label>> BEGIN NULL; END label;",
        ] {
            assert_eq!(prepare_statement(statement), statement);
        }
        assert_eq!(
            prepare_statement("CREATE TABLE body (id NUMBER);"),
            "CREATE TABLE body (id NUMBER)"
        );
        assert!(returns_rows("/* result */\n-- note\nSELECT 1 FROM dual;"));
    }
}
