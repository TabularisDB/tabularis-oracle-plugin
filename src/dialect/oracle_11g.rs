use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use serde_json::{json, Value};

use super::{OracleDialect, PageQuery};
use crate::error::PluginError;

pub(super) struct Oracle11g;

impl OracleDialect for Oracle11g {
    fn paginate(&self, sql: &str, offset: u64, fetch: u64) -> PageQuery {
        let end = offset.saturating_add(fetch);
        // Keep the helper alias stable for this statement and within 11g's
        // 30-byte identifier limit. The statement hash avoids common names.
        let mut hasher = DefaultHasher::new();
        sql.hash(&mut hasher);
        let row_number = format!("TABULARIS_RN_{:016X}", hasher.finish());

        // Assign row numbers after the user's ordering, with the upper bound
        // in the inner query so Oracle can stop once it reaches the page end.
        PageQuery {
            sql: format!(
                "SELECT * FROM (SELECT page_source.*, ROWNUM AS {row_number} \
                 FROM ({sql}\n) page_source WHERE ROWNUM <= {end}) \
                 WHERE {row_number} > {offset} ORDER BY {row_number}"
            ),
            has_row_number: true,
        }
    }

    fn supports_identity(&self) -> bool {
        false
    }

    fn supports_routine_debugging(&self) -> bool {
        false
    }

    fn connection_metadata(&self) -> Result<Value, PluginError> {
        let manifest: Value = serde_json::from_str(include_str!("../../.tabularium"))
            .map_err(|error| PluginError::internal(format!("invalid plugin manifest: {error}")))?;
        let mut data_types = manifest["data_types"]
            .as_array()
            .cloned()
            .ok_or_else(|| PluginError::internal("plugin manifest is missing data_types"))?;
        data_types.retain(|data_type| data_type["name"] != "JSON");
        for data_type in &mut data_types {
            data_type["supports_auto_increment"] = json!(false);
        }

        Ok(json!({
            "capabilities": { "auto_increment_keyword": "" },
            "data_types": data_types,
        }))
    }
}
