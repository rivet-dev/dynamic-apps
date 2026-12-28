//! The SQL the actors run, behind a trait so tests can run it without an Engine.

use anyhow::Result;
use async_trait::async_trait;
use rivetkit::{BindParam, ColumnValue, SqliteDb};

/// One actor's SQLite database. `SqliteDb` in the service.
#[async_trait]
pub(crate) trait Sql: Sync {
	async fn run(&self, sql: &str, params: Vec<BindParam>) -> Result<Vec<Vec<ColumnValue>>>;
}

#[async_trait]
impl Sql for SqliteDb {
	async fn run(&self, sql: &str, params: Vec<BindParam>) -> Result<Vec<Vec<ColumnValue>>> {
		Ok(self.execute(sql, Some(params)).await?.rows)
	}
}

pub(crate) fn integer(value: Option<&ColumnValue>) -> i64 {
	match value {
		Some(ColumnValue::Integer(value)) => *value,
		_ => 0,
	}
}

pub(crate) fn text(value: Option<&ColumnValue>) -> String {
	match value {
		Some(ColumnValue::Text(value)) => value.clone(),
		_ => String::new(),
	}
}

#[cfg(test)]
#[path = "../tests/unit/sql.rs"]
pub(crate) mod testing;
