//! `dynamicApps.logs [appId]`: the recent output of an app's builds, nodes and
//! HTTP VMs. It is a window, not a record: old rows are dropped.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use rivetkit::{action, Action, Actor, BindParam, Ctx, Handles};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex};

use crate::sql::{integer, text, Sql};

/// The most rows kept.
pub(crate) const MAX_ROWS: u64 = 10_000;
/// The most message bytes kept.
pub(crate) const MAX_BYTES: u64 = 8 * 1024 * 1024;
/// A longer line is cut here and marked.
pub(crate) const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub(crate) const TRUNCATED_MARK: &str = " [truncated]";
/// The stream of the rows this actor writes about the logs themselves.
const NOTICE_STREAM: &str = "agentos";
const DEFAULT_READ_ROWS: u32 = 1_000;
/// The most message bytes one `read` returns, so an answer fits in a message.
const MAX_READ_BYTES: usize = 512 * 1024;
const MAX_WAIT_MS: u64 = 25_000;
/// Old rows are deleted this many at a time.
const TRIM_STEP: u32 = 256;
/// How long the actor stays after `destroy`. A VM of a deleted app prints on
/// its way out, and a line that found no logs actor would make a new one,
/// which nothing would remove. A node gets about twenty seconds to stop, and
/// a VM that serves HTTP stays five minutes after its last request.
const DESTROY_AFTER_MS: i64 = 6 * 60 * 1000;

const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS dynamic_apps_logs (
	seq INTEGER PRIMARY KEY,
	ts_ms INTEGER NOT NULL,
	source TEXT NOT NULL,
	stream TEXT NOT NULL,
	node TEXT NOT NULL,
	release TEXT NOT NULL,
	message TEXT NOT NULL
) STRICT";

/// Output of one VM, as agentOS sends it to a log sink.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogBatch {
	/// `source`, `node` and `release` say where the output came from.
	#[serde(default)]
	pub labels: BTreeMap<String, String>,
	#[serde(default)]
	pub entries: Vec<LogEntry>,
	/// Lines agentOS left out since the previous batch.
	#[serde(default)]
	pub dropped_lines: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
	pub stream: String,
	pub timestamp_ms: i64,
	/// Output text. It may end in the middle of a line.
	pub data: String,
}

/// One line of output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogRow {
	pub seq: i64,
	pub ts_ms: i64,
	/// `build`, `node` or `http`.
	pub source: String,
	pub stream: String,
	pub node: String,
	pub release: String,
	pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadResult {
	pub rows: Vec<LogRow>,
}

/// Which process and stream a line belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Origin {
	source: String,
	node: String,
	release: String,
	stream: String,
}

/// The start of a line whose end has not arrived.
#[derive(Default)]
struct Partial {
	text: String,
	truncated: bool,
	ts_ms: i64,
}

struct NewRow {
	origin: Origin,
	ts_ms: i64,
	message: String,
}

#[derive(Default)]
struct Window {
	partials: HashMap<Origin, Partial>,
	/// Rows and message bytes stored. Unset until first counted.
	size: Option<(u64, u64)>,
}

/// The stored window and the lines still being received.
pub(crate) struct Logs {
	window: Mutex<Window>,
	appended: watch::Sender<()>,
}

impl Logs {
	pub(crate) fn new() -> Self {
		Self {
			window: Mutex::new(Window::default()),
			appended: watch::channel(()).0,
		}
	}

	pub(crate) async fn ensure_schema(sql: &impl Sql) -> Result<()> {
		sql.run(CREATE_TABLE, Vec::new()).await?;
		Ok(())
	}

	/// Stores the complete lines of `batch` and drops the rows that no longer
	/// fit in the window.
	pub(crate) async fn append(&self, sql: &impl Sql, batch: LogBatch) -> Result<()> {
		let mut window = self.window.lock().await;
		let label = |name: &str| batch.labels.get(name).cloned().unwrap_or_default();
		let origin = |stream: &str| Origin {
			source: label("source"),
			node: label("node"),
			release: label("release"),
			stream: stream.to_owned(),
		};
		let mut rows = Vec::new();
		let mut last_ts_ms = 0;
		for entry in &batch.entries {
			last_ts_ms = entry.timestamp_ms;
			let origin = origin(&entry.stream);
			let mut rest = entry.data.as_str();
			while let Some(end) = rest.find('\n') {
				let mut partial = window.partials.remove(&origin).unwrap_or_default();
				push_text(&mut partial, &rest[..end]);
				rows.push(finish(origin.clone(), partial, entry.timestamp_ms));
				rest = &rest[end + 1..];
			}
			if !rest.is_empty() {
				let partial = window.partials.entry(origin).or_default();
				push_text(partial, rest);
				partial.ts_ms = entry.timestamp_ms;
			}
		}
		if batch.dropped_lines > 0 {
			rows.push(NewRow {
				origin: origin(NOTICE_STREAM),
				ts_ms: last_ts_ms,
				message: format!("{} lines were dropped", batch.dropped_lines),
			});
		}
		self.store(sql, &mut window, rows).await
	}

	/// Stores the lines that never got their newline. Called when the actor
	/// is about to sleep and would forget them.
	pub(crate) async fn flush(&self, sql: &impl Sql) -> Result<()> {
		let mut window = self.window.lock().await;
		let rows = std::mem::take(&mut window.partials)
			.into_iter()
			.map(|(origin, partial)| {
				let ts_ms = partial.ts_ms;
				finish(origin, partial, ts_ms)
			})
			.collect();
		self.store(sql, &mut window, rows).await
	}

	async fn store(&self, sql: &impl Sql, window: &mut Window, rows: Vec<NewRow>) -> Result<()> {
		if rows.is_empty() {
			return Ok(());
		}
		let (mut count, mut bytes) = match window.size {
			Some(size) => size,
			None => {
				let counted = sql
					.run(
						"SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(message AS BLOB))), 0) FROM dynamic_apps_logs",
						Vec::new(),
					)
					.await?;
				let row = counted.first();
				(
					integer(row.and_then(|row| row.first())) as u64,
					integer(row.and_then(|row| row.get(1))) as u64,
				)
			}
		};
		// The counts are wrong if a statement below fails. Count again then.
		window.size = None;
		for row in rows {
			count += 1;
			bytes += row.message.len() as u64;
			// One row a statement keeps the bound parameters small.
			sql.run(
				"INSERT INTO dynamic_apps_logs (ts_ms, source, stream, node, release, message) VALUES (?, ?, ?, ?, ?, ?)",
				vec![
					BindParam::Integer(row.ts_ms),
					BindParam::Text(row.origin.source),
					BindParam::Text(row.origin.stream),
					BindParam::Text(row.origin.node),
					BindParam::Text(row.origin.release),
					BindParam::Text(row.message),
				],
			)
			.await?;
		}
		while count > MAX_ROWS || bytes > MAX_BYTES {
			let oldest = sql
				.run(
					"SELECT seq, LENGTH(CAST(message AS BLOB)) FROM dynamic_apps_logs ORDER BY seq LIMIT ?",
					vec![BindParam::Integer(i64::from(TRIM_STEP))],
				)
				.await?;
			let mut last_seq = None;
			for row in &oldest {
				if count <= MAX_ROWS && bytes <= MAX_BYTES {
					break;
				}
				count -= 1;
				bytes -= integer(row.get(1)) as u64;
				last_seq = Some(integer(row.first()));
			}
			let Some(last_seq) = last_seq else { break };
			sql.run(
				"DELETE FROM dynamic_apps_logs WHERE seq <= ?",
				vec![BindParam::Integer(last_seq)],
			)
			.await?;
		}
		window.size = Some((count, bytes));
		self.appended.send_replace(());
		Ok(())
	}

	/// Removes every row and every line still being received.
	pub(crate) async fn clear(&self, sql: &impl Sql) -> Result<()> {
		let mut window = self.window.lock().await;
		window.partials.clear();
		window.size = None;
		sql.run("DELETE FROM dynamic_apps_logs", Vec::new()).await?;
		Ok(())
	}

	/// Returns the rows after `after_seq`, oldest first. With `wait_ms` and no
	/// rows, waits for the next append.
	pub(crate) async fn read(&self, sql: &impl Sql, request: Read) -> Result<ReadResult> {
		// Subscribed before the query, so an append during it is not missed.
		let mut appended = self.appended.subscribe();
		let rows = read_rows(sql, &request).await?;
		let wait_ms = request.wait_ms.unwrap_or(0).min(MAX_WAIT_MS);
		if !rows.is_empty() || wait_ms == 0 {
			return Ok(ReadResult { rows });
		}
		let waited = tokio::time::timeout(Duration::from_millis(wait_ms), appended.changed()).await;
		match waited {
			Ok(Ok(())) => Ok(ReadResult {
				rows: read_rows(sql, &request).await?,
			}),
			_ => Ok(ReadResult { rows }),
		}
	}
}

fn push_text(partial: &mut Partial, text: &str) {
	if partial.truncated {
		return;
	}
	let room = MAX_MESSAGE_BYTES - partial.text.len();
	if text.len() <= room {
		partial.text.push_str(text);
		return;
	}
	let mut end = room;
	while !text.is_char_boundary(end) {
		end -= 1;
	}
	partial.text.push_str(&text[..end]);
	partial.truncated = true;
}

fn finish(origin: Origin, partial: Partial, ts_ms: i64) -> NewRow {
	let mut message = partial.text;
	if message.ends_with('\r') {
		message.pop();
	}
	if partial.truncated {
		message.push_str(TRUNCATED_MARK);
	}
	NewRow {
		origin,
		ts_ms,
		message,
	}
}

async fn read_rows(sql: &impl Sql, request: &Read) -> Result<Vec<LogRow>> {
	let limit = request
		.limit
		.unwrap_or(DEFAULT_READ_ROWS)
		.clamp(1, DEFAULT_READ_ROWS);
	let found = sql
		.run(
			"SELECT seq, ts_ms, source, stream, node, release, message FROM dynamic_apps_logs WHERE seq > ? ORDER BY seq LIMIT ?",
			vec![
				BindParam::Integer(request.after_seq.unwrap_or(0)),
				BindParam::Integer(i64::from(limit)),
			],
		)
		.await?;
	let mut rows = Vec::with_capacity(found.len());
	let mut bytes = 0;
	for row in found {
		let message = text(row.get(6));
		bytes += message.len();
		if bytes > MAX_READ_BYTES && !rows.is_empty() {
			break;
		}
		rows.push(LogRow {
			seq: integer(row.first()),
			ts_ms: integer(row.get(1)),
			source: text(row.get(2)),
			stream: text(row.get(3)),
			node: text(row.get(4)),
			release: text(row.get(5)),
			message,
		});
	}
	Ok(rows)
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;

pub struct LogsActor {
	logs: Logs,
}

/// Adds one batch of a VM's output.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Append {
	pub batch: LogBatch,
}

impl Action for Append {
	type Output = ();
	const NAME: &'static str = "append";
}

/// Reads rows after `after_seq`. `wait_ms` (at most 25,000) waits for a row
/// when there is none.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Read {
	#[serde(default)]
	pub after_seq: Option<i64>,
	#[serde(default)]
	pub limit: Option<u32>,
	#[serde(default)]
	pub wait_ms: Option<u64>,
}

impl Action for Read {
	type Output = ReadResult;
	const NAME: &'static str = "read";
}

/// Removes the rows now and the actor `DESTROY_AFTER_MS` later. Called when
/// the app is deleted.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Destroy {}

impl Action for Destroy {
	type Output = ();
	const NAME: &'static str = "destroy";
}

/// The scheduled end of an actor that `destroy` was called on.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expire {}

impl Action for Expire {
	type Output = ();
	const NAME: &'static str = "expire";
}

#[async_trait]
impl Actor for LogsActor {
	type State = ();
	type Input = ();
	type Actions = (Append, Read, Destroy, Expire);
	type Events = ();
	type Queue = ();
	type ConnParams = ();
	type ConnState = ();
	type Action = action::Raw;

	const HAS_DATABASE: bool = true;

	async fn create_state(_ctx: &Ctx<Self>, _input: Self::Input) -> Result<Self::State> {
		Ok(())
	}

	async fn create(ctx: &Ctx<Self>) -> Result<Self> {
		Logs::ensure_schema(ctx.sql()).await?;
		Ok(Self { logs: Logs::new() })
	}

	async fn on_sleep(self: Arc<Self>, ctx: Ctx<Self>) -> Result<()> {
		self.logs.flush(ctx.sql()).await
	}
}

impl Handles<Append> for LogsActor {
	type Future = BoxFuture<()>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: Append) -> Self::Future {
		Box::pin(async move { self.logs.append(ctx.sql(), action.batch).await })
	}
}

impl Handles<Read> for LogsActor {
	type Future = BoxFuture<ReadResult>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, action: Read) -> Self::Future {
		Box::pin(async move { self.logs.read(ctx.sql(), action).await })
	}
}

impl Handles<Destroy> for LogsActor {
	type Future = BoxFuture<()>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, _action: Destroy) -> Self::Future {
		Box::pin(async move {
			self.logs.clear(ctx.sql()).await?;
			// The few lines that still arrive go with the actor.
			let at = crate::app::now_ms() + DESTROY_AFTER_MS;
			ctx.schedule().at(at, Expire::NAME, &[]).await?;
			Ok(())
		})
	}
}

impl Handles<Expire> for LogsActor {
	type Future = BoxFuture<()>;

	fn handle(self: Arc<Self>, ctx: Ctx<Self>, _action: Expire) -> Self::Future {
		Box::pin(async move { ctx.destroy() })
	}
}

#[cfg(test)]
#[path = "../tests/unit/logs.rs"]
mod tests;
