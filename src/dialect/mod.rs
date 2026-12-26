//! SQL that depends on the Oracle server release.

mod oracle_11g;
mod oracle_12c;

use oracle::Version;
use serde_json::Value;

use crate::client::{Client, QueryResult};
use crate::error::PluginError;

pub(crate) use oracle_12c::IDENTITY_CLAUSE;

pub(crate) trait OracleDialect: Sync {
    fn paginate(&self, sql: &str, offset: u64, fetch: u64) -> PageQuery;
    fn supports_identity(&self) -> bool;
    fn supports_routine_debugging(&self) -> bool;
    fn connection_metadata(&self) -> Result<Value, PluginError>;

    fn identity_column(&self) -> &'static str {
        if self.supports_identity() {
            "c.identity_column"
        } else {
            "'NO'"
        }
    }
}

pub(crate) fn for_version(version: Version) -> &'static dyn OracleDialect {
    if version.major() < 12 {
        &oracle_11g::Oracle11g
    } else {
        &oracle_12c::Oracle12c
    }
}

pub(crate) struct PageQuery {
    sql: String,
    has_row_number: bool,
}

impl PageQuery {
    pub(crate) fn execute(
        self,
        client: &Client,
        original_sql: &str,
        offset: u64,
        fetch: u64,
    ) -> Result<QueryResult, PluginError> {
        let Some(mut result) = client.try_wrapped_page(&self.sql)? else {
            return client.query_window(original_sql, &[], offset, fetch);
        };
        if self.has_row_number {
            result.columns.pop();
            for row in &mut result.rows {
                row.pop();
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_sql_for_the_server_release() {
        let legacy = for_version(Version::new(11, 2, 0, 3, 0));
        assert_eq!(legacy.identity_column(), "'NO'");
        assert!(legacy.paginate("SELECT X FROM T", 10, 11).has_row_number);

        for major in [12, 19, 26] {
            let modern = for_version(Version::new(major, 1, 0, 0, 0));
            assert_eq!(modern.identity_column(), "c.identity_column");
            let page = modern.paginate("SELECT X FROM T", 10, 11);
            assert!(!page.has_row_number);
            assert_eq!(
                page.sql,
                "SELECT * FROM (SELECT X FROM T\n) OFFSET 10 ROWS FETCH NEXT 11 ROWS ONLY"
            );
        }
    }
}
