use std::time::Instant;

use super::*;
use crate::sql::testing::MemorySql;

async fn store() -> (MemorySql, Logs) {
	let sql = MemorySql::new();
	Logs::ensure_schema(&sql).await.unwrap();
	(sql, Logs::new())
}

fn batch(labels: &[(&str, &str)], entries: &[(&str, i64, &str)]) -> LogBatch {
	LogBatch {
		labels: labels
			.iter()
			.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
			.collect(),
		entries: entries
			.iter()
			.map(|(stream, timestamp_ms, data)| LogEntry {
				stream: (*stream).to_owned(),
				timestamp_ms: *timestamp_ms,
				data: (*data).to_owned(),
			})
			.collect(),
		dropped_lines: 0,
	}
}

async fn read_all(sql: &MemorySql, logs: &Logs, after_seq: i64) -> Vec<LogRow> {
	let mut rows = Vec::new();
	let mut after_seq = after_seq;
	loop {
		let page = logs
			.read(
				sql,
				Read {
					after_seq: Some(after_seq),
					..Read::default()
				},
			)
			.await
			.unwrap()
			.rows;
		let Some(last) = page.last() else {
			return rows;
		};
		after_seq = last.seq;
		rows.extend(page);
	}
}

fn messages(rows: &[LogRow]) -> Vec<&str> {
	rows.iter().map(|row| row.message.as_str()).collect()
}

#[tokio::test]
async fn append_splits_lines_and_keeps_partial_lines_across_batches() {
	let (sql, logs) = store().await;
	let node = [("source", "node"), ("node", "n1"), ("release", "r1")];

	logs.append(
		&sql,
		batch(
			&node,
			&[("stdout", 10, "one\ntwo\r\nthr"), ("stderr", 11, "oops")],
		),
	)
	.await
	.unwrap();
	let rows = read_all(&sql, &logs, 0).await;
	assert_eq!(messages(&rows), ["one", "two"]);
	assert_eq!(
		rows[0],
		LogRow {
			seq: 1,
			ts_ms: 10,
			source: "node".into(),
			stream: "stdout".into(),
			node: "n1".into(),
			release: "r1".into(),
			message: "one".into(),
		}
	);

	// Another node's output does not end this node's line.
	logs.append(
		&sql,
		batch(
			&[("source", "node"), ("node", "n2"), ("release", "r1")],
			&[("stdout", 12, "other\n")],
		),
	)
	.await
	.unwrap();
	logs.append(
		&sql,
		batch(&node, &[("stdout", 13, "ee\n"), ("stderr", 14, "\n")]),
	)
	.await
	.unwrap();

	let rows = read_all(&sql, &logs, 2).await;
	assert_eq!(messages(&rows), ["other", "three", "oops"]);
	assert_eq!(
		(
			rows[1].ts_ms,
			rows[1].stream.as_str(),
			rows[1].node.as_str()
		),
		(13, "stdout", "n1")
	);
	assert_eq!(rows[2].stream, "stderr");
}

#[tokio::test]
async fn a_line_without_its_newline_is_stored_before_the_actor_sleeps() {
	let (sql, logs) = store().await;
	logs.append(
		&sql,
		batch(&[("source", "build")], &[("stdout", 5, "no newline")]),
	)
	.await
	.unwrap();
	assert!(read_all(&sql, &logs, 0).await.is_empty());

	logs.flush(&sql).await.unwrap();
	let rows = read_all(&sql, &logs, 0).await;
	assert_eq!(messages(&rows), ["no newline"]);
	assert_eq!((rows[0].ts_ms, rows[0].source.as_str()), (5, "build"));
}

#[tokio::test]
async fn the_window_drops_the_oldest_rows_at_the_cap() {
	// Rows: 10,050 short lines leave the newest 10,000.
	let (sql, logs) = store().await;
	let lines: String = (1..=10_050).map(|line| format!("line {line}\n")).collect();
	for part in lines.as_bytes().chunks(60_000) {
		let part = std::str::from_utf8(part).unwrap();
		logs.append(&sql, batch(&[], &[("stdout", 1, part)]))
			.await
			.unwrap();
	}
	let rows = read_all(&sql, &logs, 0).await;
	assert_eq!(rows.len() as u64, MAX_ROWS);
	assert_eq!(rows[0].message, "line 51");
	assert_eq!(rows[0].seq, 51);
	assert_eq!(rows.last().unwrap().message, "line 10050");

	// Bytes: 200 lines of 60 KiB are 11.7 MiB, so only the newest 8 MiB stay.
	let (sql, logs) = store().await;
	let line = "x".repeat(60 * 1024);
	for number in 1..=200 {
		logs.append(
			&sql,
			batch(&[], &[("stdout", number, &format!("{line}\n"))]),
		)
		.await
		.unwrap();
	}
	let rows = read_all(&sql, &logs, 0).await;
	let kept = MAX_BYTES / (60 * 1024);
	assert_eq!(rows.len() as u64, kept);
	assert_eq!(rows.last().unwrap().ts_ms, 200);
	assert_eq!(rows[0].ts_ms, 200 - kept as i64 + 1);

	// A new `Logs` over the same rows counts them again and keeps the cap.
	let logs = Logs::new();
	logs.append(&sql, batch(&[], &[("stdout", 201, &format!("{line}\n"))]))
		.await
		.unwrap();
	let rows = read_all(&sql, &logs, 0).await;
	assert_eq!(rows.len() as u64, kept);
	assert_eq!(rows.last().unwrap().ts_ms, 201);
}

#[tokio::test]
async fn a_long_line_is_truncated_and_marked() {
	let (sql, logs) = store().await;
	// The line arrives in three pieces and is cut inside a two-byte character.
	let head = "a".repeat(MAX_MESSAGE_BYTES - 1);
	logs.append(&sql, batch(&[], &[("stdout", 1, &head)]))
		.await
		.unwrap();
	logs.append(&sql, batch(&[], &[("stdout", 2, "éé")]))
		.await
		.unwrap();
	logs.append(&sql, batch(&[], &[("stdout", 3, "tail\nnext\n")]))
		.await
		.unwrap();

	let rows = read_all(&sql, &logs, 0).await;
	assert_eq!(rows.len(), 2);
	assert_eq!(rows[0].message, format!("{head}{TRUNCATED_MARK}"));
	assert_eq!(rows[1].message, "next");

	// A line of exactly the cap is kept whole.
	let exact = "b".repeat(MAX_MESSAGE_BYTES);
	logs.append(&sql, batch(&[], &[("stdout", 4, &format!("{exact}\n"))]))
		.await
		.unwrap();
	assert_eq!(read_all(&sql, &logs, 2).await[0].message, exact);
}

#[tokio::test]
async fn a_dropped_count_becomes_one_row() {
	let (sql, logs) = store().await;
	let mut dropped = batch(
		&[("source", "node"), ("node", "n1"), ("release", "r1")],
		&[("stdout", 7, "kept\n")],
	);
	dropped.dropped_lines = 1_234;
	logs.append(&sql, dropped).await.unwrap();

	let rows = read_all(&sql, &logs, 0).await;
	assert_eq!(messages(&rows), ["kept", "1234 lines were dropped"]);
	assert_eq!(
		(
			rows[1].stream.as_str(),
			rows[1].node.as_str(),
			rows[1].ts_ms
		),
		("agentos", "n1", 7)
	);

	// A batch that is only a count still adds its row.
	let only_count = LogBatch {
		dropped_lines: 2,
		..LogBatch::default()
	};
	logs.append(&sql, only_count).await.unwrap();
	assert_eq!(
		messages(&read_all(&sql, &logs, 2).await),
		["2 lines were dropped"]
	);
}

#[tokio::test]
async fn read_after_the_newest_row_waits_for_an_append() {
	let (sql, logs) = store().await;
	logs.append(&sql, batch(&[], &[("stdout", 1, "first\n")]))
		.await
		.unwrap();
	let wait = |wait_ms| Read {
		after_seq: Some(1),
		limit: None,
		wait_ms: Some(wait_ms),
	};

	// Nothing arrives: the read gives up after its wait.
	let started = Instant::now();
	let nothing = logs.read(&sql, wait(100)).await.unwrap();
	assert!(nothing.rows.is_empty());
	assert!(started.elapsed() >= Duration::from_millis(100));

	// A row arrives during the wait: the read returns it at once.
	let started = Instant::now();
	let (found, ()) = tokio::join!(logs.read(&sql, wait(20_000)), async {
		tokio::time::sleep(Duration::from_millis(50)).await;
		logs.append(&sql, batch(&[], &[("stdout", 2, "second\n")]))
			.await
			.unwrap();
	});
	assert_eq!(messages(&found.unwrap().rows), ["second"]);
	assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn read_with_a_seq_older_than_the_window_starts_at_the_oldest_row() {
	let (sql, logs) = store().await;
	let lines: String = (1..=10_010).map(|line| format!("line {line}\n")).collect();
	for part in lines.as_bytes().chunks(60_000) {
		let part = std::str::from_utf8(part).unwrap();
		logs.append(&sql, batch(&[], &[("stdout", 1, part)]))
			.await
			.unwrap();
	}

	// Rows 1 to 10 are gone. A reader that stopped at row 3 continues at row 11.
	let page = logs
		.read(
			&sql,
			Read {
				after_seq: Some(3),
				limit: Some(2),
				wait_ms: None,
			},
		)
		.await
		.unwrap();
	assert_eq!(
		page.rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
		[11, 12]
	);
	assert_eq!(page.rows[0].message, "line 11");
}

#[test]
fn actions_decode_from_the_arguments_clients_send() {
	fn args(value: serde_json::Value) -> Vec<u8> {
		rivetkit::action::encode_positional(&value).unwrap()
	}
	// agentOS sends the batch as the one argument.
	let append: Append = rivetkit::action::decode_positional(&args(serde_json::json!([{
		"labels": { "source": "node" },
		"entries": [{ "stream": "stdout", "timestampMs": 4, "data": "x\n" }],
		"droppedLines": 3,
	}])))
	.unwrap();
	assert_eq!(append.batch.dropped_lines, 3);
	assert_eq!(append.batch.entries[0].timestamp_ms, 4);

	let read: Read = rivetkit::action::decode_positional(&args(
		serde_json::json!([{ "afterSeq": 9, "waitMs": 100 }]),
	))
	.unwrap();
	assert_eq!(
		(read.after_seq, read.limit, read.wait_ms),
		(Some(9), None, Some(100))
	);
	let read: Read = rivetkit::action::decode_positional(&args(serde_json::json!([]))).unwrap();
	assert_eq!(read.after_seq, None);
	rivetkit::action::decode_positional::<Destroy>(&args(serde_json::json!([]))).unwrap();
}

#[tokio::test]
async fn clear_removes_every_row_and_what_follows_is_stored_again() {
	let (sql, logs) = store().await;
	let node = [("source", "node"), ("node", "n1"), ("release", "r1")];
	logs.append(&sql, batch(&node, &[("stdout", 1, "one\ntwo\nhalf a li")]))
		.await
		.unwrap();
	assert_eq!(messages(&read_all(&sql, &logs, 0).await), ["one", "two"]);

	logs.clear(&sql).await.unwrap();
	assert!(read_all(&sql, &logs, 0).await.is_empty());

	// The line that was half received went too, and the window counts
	// from nothing.
	logs.append(&sql, batch(&node, &[("stdout", 2, "ne\nlater\n")]))
		.await
		.unwrap();
	assert_eq!(messages(&read_all(&sql, &logs, 0).await), ["ne", "later"]);
}
