use std::sync::Mutex;

use rusqlite::types::{Value, ValueRef};

use super::*;

/// An in-memory SQLite database behind the `Sql` trait.
pub(crate) struct MemorySql(Mutex<rusqlite::Connection>);

impl MemorySql {
	pub(crate) fn new() -> Self {
		Self(Mutex::new(
			rusqlite::Connection::open_in_memory().expect("open in-memory database"),
		))
	}
}

#[async_trait]
impl Sql for MemorySql {
	async fn run(&self, sql: &str, params: Vec<BindParam>) -> Result<Vec<Vec<ColumnValue>>> {
		let db = self.0.lock().expect("database lock");
		let mut statement = db.prepare(sql)?;
		let params = params.into_iter().map(|param| match param {
			BindParam::Null => Value::Null,
			BindParam::Integer(value) => Value::Integer(value),
			BindParam::Float(value) => Value::Real(value),
			BindParam::Text(value) => Value::Text(value),
			BindParam::Blob(value) => Value::Blob(value),
		});
		let columns = statement.column_count();
		let mut rows = statement.query(rusqlite::params_from_iter(params))?;
		let mut out = Vec::new();
		while let Some(row) = rows.next()? {
			let mut values = Vec::with_capacity(columns);
			for column in 0..columns {
				values.push(match row.get_ref(column)? {
					ValueRef::Null => ColumnValue::Null,
					ValueRef::Integer(value) => ColumnValue::Integer(value),
					ValueRef::Real(value) => ColumnValue::Float(value),
					ValueRef::Text(value) => ColumnValue::Text(String::from_utf8(value.to_vec())?),
					ValueRef::Blob(value) => ColumnValue::Blob(value.to_vec()),
				});
			}
			out.push(values);
		}
		Ok(out)
	}
}
