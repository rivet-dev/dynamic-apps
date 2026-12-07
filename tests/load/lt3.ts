// LT3: a log flood against the agentOS rate limit. The app writes 200-byte
// lines at 10 MiB per second for 60 s, once from a stateless VM (an HTTP
// route) and once from a node (an actor action), with a probe calling a
// trivial route 20 times per second throughout.
import {
	type Context,
	check,
	fetchApp,
	finish,
	percentile,
	type RunResult,
	readLog,
	round,
	sleep,
	usage,
	W_MS,
	waitFor,
	withApp,
} from "./lib.ts";

const SECONDS = Number(process.env.DYNAMIC_APPS_LOAD_LT3_SECONDS ?? 60);
const FLOOD_BYTES_PER_SECOND = 10 * 1024 * 1024;
const LINE_BYTES = 200;
// The agentOS limit (`log_batch.rs`) and the logs actor's window (`logs.rs`).
const RATE_BYTES_PER_SECOND = 64 * 1024;
const BURST_BYTES = 256 * 1024;
const BATCH_BYTES = 64 * 1024;
const MAX_ROWS = 10_000;
const MAX_BYTES = 8 * 1024 * 1024;
const HOST_WARNING = "log output is over 65536 bytes per second";

export type Where = "stateless" | "node";

export function run(ctx: Context, where: Where): Promise<RunResult> {
	// The flood actor stays awake for the whole run.
	return withApp(ctx, { env: { LOAD_SLEEP_MS: "600000" } }, (app) =>
		flood(ctx, app, where),
	);
}

async function flood(
	ctx: Context,
	app: string,
	where: Where,
): Promise<RunResult> {
	const source = where === "stateless" ? "http" : "node";
	const actor: any = (ctx.apps.client(app) as any).counter.getOrCreate([
		"flood",
	]);
	// Both VMs are up before the baseline: the probe's stateless VM, and the node.
	await (await fetchApp(ctx, app, "/")).arrayBuffer();
	if (where === "node") await actor.increment();
	await sleep(5000);

	// Rows stored before the flood are not the flood's.
	let afterSeq = 0;
	for await (const row of ctx.apps.logs(app)) afterSeq = row.seq;

	const counts = {
		storedLines: 0,
		storedBytes: 0,
		malformedLines: 0,
		startWarnings: 0,
		droppedCountLines: 0,
		droppedInCountLines: 0,
		droppedLines: 0,
		droppedRows: 0,
		firstStoredSeq: 0,
		lastStoredSeq: 0,
		rowsRead: 0,
		seqGaps: 0,
	};
	const reading = new AbortController();
	const reader = (async () => {
		let previous = afterSeq;
		for await (const row of ctx.apps.logs(app, {
			follow: true,
			afterSeq,
			signal: reading.signal,
		})) {
			counts.rowsRead += 1;
			// A row trimmed from the window before it was read leaves a gap.
			counts.seqGaps += row.seq - previous - 1;
			previous = row.seq;
			if (row.source !== source) continue;
			const message = row.message;
			if (row.stream === "agentos") {
				const dropped = /^(\d+) lines were dropped$/.exec(message);
				const lifted = /^dropped (\d+) lines of log output/.exec(message);
				if (dropped) {
					counts.droppedRows += 1;
					counts.droppedLines += Number(dropped[1]);
				} else if (lifted) {
					counts.droppedCountLines += 1;
					counts.droppedInCountLines += Number(lifted[1]);
				} else if (message.startsWith("log output is over")) {
					counts.startWarnings += 1;
				}
			} else if (message.includes("flood ")) {
				counts.storedLines += 1;
				counts.storedBytes += Buffer.byteLength(message) + 1;
				if (
					!/^flood \d+ x+$/.test(message) ||
					message.length !== LINE_BYTES - 1
				) {
					counts.malformedLines += 1;
				}
			}
		}
	})();

	const probe: number[] = [];
	const probeStatuses: Record<string, number> = {};
	let probing = true;
	const probeTimer = setInterval(async () => {
		if (!probing) return;
		const sent = performance.now();
		let status = "failed";
		try {
			const response = await fetchApp(ctx, app, "/");
			const headersAt = performance.now();
			await response.arrayBuffer();
			status = String(response.status);
			if (response.status === 200) probe.push(headersAt - sent);
		} catch (error) {
			status = `failed: ${String((error as Error).message).slice(0, 80)}`;
		}
		probeStatuses[status] = (probeStatuses[status] ?? 0) + 1;
	}, 50);

	const hostLogFrom = readLog(ctx.stack, "services").length;
	const before = usage(ctx.stack);
	const query = `seconds=${SECONDS}&bytesPerSecond=${FLOOD_BYTES_PER_SECOND}`;
	if (where === "stateless") {
		await (await fetchApp(ctx, app, `/flood?${query}`)).arrayBuffer();
	} else {
		await actor.flood(SECONDS, FLOOD_BYTES_PER_SECOND);
	}
	const status = async (): Promise<any> =>
		where === "stateless"
			? (await fetchApp(ctx, app, "/flood-status")).json()
			: actor.floodStatus();
	let peakMb = before.totalMb;
	const done = await waitFor(
		"the flood to end",
		(SECONDS + 120) * 1000,
		async () => {
			peakMb = Math.max(peakMb, usage(ctx.stack).totalMb);
			const flood = await status();
			return !flood.running && flood.endedMs > 0 && flood;
		},
		1000,
	);
	const after = usage(ctx.stack);
	probing = false;
	clearInterval(probeTimer);

	// The limit lifts a second after the last dropped chunk, and then the
	// dropped count is written and the last batch sent.
	let settleTimedOut = false;
	try {
		await waitFor(
			"the dropped count line",
			20_000,
			() => counts.droppedCountLines > 0,
			250,
		);
		await sleep(3000);
	} catch {
		settleTimedOut = true;
	}
	reading.abort();
	await reader;
	const settled = usage(ctx.stack);

	// What the logs actor holds now.
	let rows = 0;
	let bytes = 0;
	for await (const row of ctx.apps.logs(app)) {
		rows += 1;
		bytes += Buffer.byteLength(row.message);
	}
	const hostWarnings =
		readLog(ctx.stack, "services").slice(hostLogFrom).split(HOST_WARNING)
			.length - 1;

	const floodSeconds = (Number(done.endedMs) - Number(done.startedMs)) / 1000;
	const written = Number(done.lines);
	const allowedBytes = RATE_BYTES_PER_SECOND * floodSeconds + BURST_BYTES;
	const accounted = counts.storedLines + counts.droppedLines;
	const oneBatch = Math.ceil(BATCH_BYTES / LINE_BYTES);
	const probeP99 = round(percentile(probe, 99));
	const growthMb = round(settled.totalMb - before.totalMb);

	const numbers = {
		where,
		floodSeconds: round(floodSeconds, 2),
		linesWritten: written,
		mibPerSecondWritten: round(
			(written * LINE_BYTES) / floodSeconds / 1024 / 1024,
			2,
		),
		linesStored: counts.storedLines,
		bytesStored: counts.storedBytes,
		bytesAllowed: Math.round(allowedBytes),
		storedOverAllowed: round(counts.storedBytes / allowedBytes, 3),
		droppedLinesReported: counts.droppedLines,
		droppedLinesInCountLine: counts.droppedInCountLines,
		storedPlusDropped: accounted,
		unaccountedLines: written - accounted,
		malformedLines: counts.malformedLines,
		startWarningsInVmLogs: counts.startWarnings,
		startWarningsInServicesLog: hostWarnings,
		droppedCountLines: counts.droppedCountLines,
		droppedRowsFromBatches: counts.droppedRows,
		rowsReadDuringFlood: counts.rowsRead,
		rowsLostToTheWindowBeforeRead: counts.seqGaps,
		logsActorRows: rows,
		logsActorBytes: bytes,
		probe: {
			requests: Object.values(probeStatuses).reduce(
				(sum, count) => sum + count,
				0,
			),
			statuses: probeStatuses,
			p50Ms: round(percentile(probe, 50)),
			p99Ms: probeP99,
			maxMs: round(Math.max(...probe)),
		},
		cpuCores: round(
			(after.cpuSeconds - before.cpuSeconds) /
				((after.atMs - before.atMs) / 1000),
			2,
		),
		memoryMb: {
			before: before,
			atFloodEnd: after,
			settled,
			peakTotal: peakMb,
			growth: growthMb,
		},
		settleTimedOut,
	};
	const checks = [
		check(
			"stored bytes at most rate x duration + burst, within 10%",
			counts.storedBytes <= allowedBytes * 1.1,
			`${counts.storedBytes} against ${Math.round(allowedBytes)} (${numbers.storedOverAllowed})`,
		),
		check(
			"stored lines + dropped lines = lines written, within one batch",
			Math.abs(written - accounted) <= oneBatch && counts.seqGaps === 0,
			`${counts.storedLines} + ${counts.droppedLines} against ${written} (off by ${written - accounted}, one batch is ${oneBatch} lines; ${counts.seqGaps} rows left the window unread)`,
		),
		check(
			"exactly one start warning in the VM's logs",
			counts.startWarnings === 1,
			`${counts.startWarnings}`,
		),
		check(
			"exactly one start warning in Services' log",
			hostWarnings === 1,
			`${hostWarnings}`,
		),
		check(
			"exactly one dropped-count line",
			counts.droppedCountLines === 1,
			`${counts.droppedCountLines}`,
		),
		check(
			"the logs actor stays at or under its cap",
			rows <= MAX_ROWS && bytes <= MAX_BYTES,
			`${rows} rows, ${bytes} bytes`,
		),
		check(
			"probe p99 under 5 x W",
			probeP99 < 5 * W_MS &&
				(probeStatuses["200"] ?? 0) === numbers.probe.requests,
			`${probeP99} ms against ${5 * W_MS} ms; ${JSON.stringify(probeStatuses)}`,
		),
		check(
			"Services memory growth under 50 MB",
			growthMb < 50,
			`${growthMb} MB (${before.totalMb} to ${settled.totalMb}, peak ${peakMb})`,
		),
	];
	return finish(checks, numbers);
}
