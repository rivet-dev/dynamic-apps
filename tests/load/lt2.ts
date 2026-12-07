// LT2: sustained HTTP through stateless VMs. 200 requests per second for five
// minutes through `apps.fetch`, after one request that boots the VM.
import {
	type Context,
	check,
	fetchApp,
	finish,
	percentile,
	poolNodes,
	type RunResult,
	round,
	type Usage,
	usage,
	W_MS,
	withApp,
} from "./lib.ts";

const RATE = 200;
const SECONDS = Number(process.env.DYNAMIC_APPS_LOAD_LT2_SECONDS ?? 300);

export function run(ctx: Context): Promise<RunResult> {
	return withApp(ctx, {}, (app) => sustain(ctx, app));
}

async function sustain(ctx: Context, app: string): Promise<RunResult> {
	// The cold request boots the app's stateless VM. It is the warm-up.
	const coldStarted = performance.now();
	const cold = await fetchApp(ctx, app, "/");
	await cold.arrayBuffer();
	const coldMs = round(performance.now() - coldStarted);

	const total = RATE * SECONDS;
	const firstByte: number[] = [];
	const whole: number[] = [];
	const minuteOf: number[] = [];
	const statuses: Record<string, number> = {};
	const vms = new Set<string>();
	let wrongBody = 0;
	const fire = async (minute: number) => {
		const sent = performance.now();
		let status = "failed";
		try {
			const response = await fetchApp(ctx, app, "/");
			const headersAt = performance.now();
			const body = await response.arrayBuffer();
			status = String(response.status);
			if (response.status === 200) {
				firstByte.push(headersAt - sent);
				whole.push(performance.now() - sent);
				minuteOf.push(minute);
				vms.add(response.headers.get("x-vm") ?? "none");
				if (body.byteLength !== 1024) wrongBody += 1;
			}
		} catch (error) {
			status = `failed: ${String((error as Error).message).slice(0, 80)}`;
		}
		statuses[status] = (statuses[status] ?? 0) + 1;
	};

	// Requests leave on the clock, whether or not earlier ones were answered.
	const samples: Usage[] = [usage(ctx.stack)];
	const pending: Promise<void>[] = [];
	const started = performance.now();
	await new Promise<void>((resolve) => {
		let sent = 0;
		const timer = setInterval(() => {
			const elapsed = performance.now() - started;
			const due = Math.min(total, Math.floor((elapsed / 1000) * RATE) + 1);
			while (sent < due) {
				pending.push(fire(Math.floor(sent / (RATE * 60))));
				sent += 1;
			}
			if (elapsed / 5000 >= samples.length) samples.push(usage(ctx.stack));
			if (sent >= total) {
				clearInterval(timer);
				resolve();
			}
		}, 1);
	});
	await Promise.all(pending);
	const tookSeconds = (performance.now() - started) / 1000;
	samples.push(usage(ctx.stack));

	const status = await ctx.apps.status(app);
	const nodes = await poolNodes(ctx.stack, app);
	const minutes = Math.ceil(SECONDS / 60);
	// Memory by minute: the mean of the samples taken in it, one every 5 s.
	const memory = Array.from({ length: minutes }, (_, minute) => {
		const inMinute = samples.filter(
			(sample) =>
				Math.min(
					minutes - 1,
					Math.floor((sample.atMs - samples[0].atMs) / 60_000),
				) === minute,
		);
		const mean = (pick: (sample: Usage) => number) =>
			round(
				inMinute.reduce((sum, sample) => sum + pick(sample), 0) /
					inMinute.length,
			);
		return {
			minute: minute + 1,
			servicesMb: mean((sample) => sample.servicesMb),
			sidecarMb: mean((sample) => sample.sidecarMb),
			totalMb: mean((sample) => sample.totalMb),
		};
	});
	const byMinute = Array.from({ length: minutes }, (_, minute) => {
		const inMinute = firstByte.filter((_, index) => minuteOf[index] === minute);
		return {
			minute: minute + 1,
			requests: inMinute.length,
			p50Ms: round(percentile(inMinute, 50)),
			p99Ms: round(percentile(inMinute, 99)),
		};
	});
	const ok = statuses["200"] ?? 0;
	const p50 = round(percentile(firstByte, 50));
	const p95 = round(percentile(firstByte, 95));
	const p99 = round(percentile(firstByte, 99));
	const firstMinute = memory[0].totalMb;
	const lastMinute = memory[memory.length - 1].totalMb;
	const growth = round(((lastMinute - firstMinute) / firstMinute) * 100);
	const cpu =
		(samples[samples.length - 1].cpuSeconds - samples[0].cpuSeconds) /
		tookSeconds;

	const numbers = {
		requests: total,
		ratePerSecond: round(total / tookSeconds),
		seconds: round(tookSeconds),
		coldFirstRequestMs: coldMs,
		firstByte: {
			p50Ms: p50,
			p95Ms: p95,
			p99Ms: p99,
			maxMs: round(Math.max(...firstByte)),
		},
		wholeResponse: {
			p50Ms: round(percentile(whole, 50)),
			p95Ms: round(percentile(whole, 95)),
			p99Ms: round(percentile(whole, 99)),
		},
		byMinute,
		statuses,
		errorRate: round((total - ok) / total, 5),
		wrongBody,
		statelessVms: vms.size,
		nodesRunning: status.nodes.length,
		nodesInPool: nodes.length,
		memoryByMinute: memory,
		memoryGrowthPercent: growth,
		cpuCores: round(cpu, 2),
	};
	const checks = [
		check("0 non-200 responses", ok === total, JSON.stringify(statuses)),
		check("every body is 1 KiB", wrongBody === 0, `${wrongBody} wrong`),
		check("exactly 1 stateless VM", vms.size === 1, `${vms.size}`),
		check(
			"0 nodes",
			status.nodes.length === 0 && nodes.length === 0,
			`${status.nodes.length} in the app, ${nodes.length} in the pool`,
		),
		check(
			"p50 under 2 x W",
			p50 < 2 * W_MS,
			`${p50} ms against ${2 * W_MS} ms`,
		),
		check(
			"p99 under 5 x W",
			p99 < 5 * W_MS,
			`${p99} ms against ${5 * W_MS} ms`,
		),
		check(
			"memory in the last minute within 10% of minute 1",
			Math.abs(growth) <= 10,
			`${firstMinute} MB then ${lastMinute} MB (${growth}%)`,
		),
	];
	return finish(checks, numbers);
}
