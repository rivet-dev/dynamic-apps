// LT1: a burst of actor creations into a cold app. The app has one node, so
// every creation waits for that node's boot and then runs on it. With 200 and
// with 300 creations the test records how the burst went and how much memory
// the node's VM took.
import {
	appActors,
	B_MS,
	type Context,
	check,
	describeError,
	finish,
	nodeVms,
	percentile,
	poolNodes,
	type RunResult,
	sleep,
	usage,
	withApp,
} from "./lib.ts";

export function run(ctx: Context, creations: number): Promise<RunResult> {
	return withApp(
		ctx,
		{
			// The actors stay awake for the whole run, so the counts at the end
			// are the counts of the burst.
			env: { LOAD_SLEEP_MS: "300000" },
		},
		(app) => burst(ctx, app, creations),
	);
}

async function burst(
	ctx: Context,
	app: string,
	creations: number,
): Promise<RunResult> {
	const client: any = ctx.apps.client(app);
	const coldNodes = await poolNodes(ctx.stack, app);
	const coldVms = await nodeVms(ctx.stack, app);
	const askedFrom = ctx.asked.length;
	const usageBefore = usage(ctx.stack);

	// Every node the app or the Engine ever lists, with when it was first seen.
	const booted = new Map<string, number>();
	const connected = new Map<string, number>();
	// The memory of Services and its sidecar, which holds the node's VM.
	const memory: Array<{ ms: number; servicesMb: number; sidecarMb: number }> =
		[];
	let watching = true;
	// When the last look that found no node in the Engine's list was sent.
	let notListedMs = 0;
	const started = Date.now();
	const watch = async (everyMs: number, look: () => Promise<void>) => {
		while (watching) {
			// A failed look is tried again at the next turn.
			await look().catch(() => {});
			await sleep(everyMs);
		}
	};
	const watchers = [
		watch(500, async () => {
			for (const node of (await ctx.apps.status(app)).nodes) {
				if (!booted.has(node.id)) booted.set(node.id, Date.now() - started);
			}
		}),
		watch(100, async () => {
			const asked = Date.now() - started;
			const keys = await poolNodes(ctx.stack, app);
			// The Engine listed no node when this look was sent.
			if (keys.length === 0 && connected.size === 0) notListedMs = asked;
			for (const key of keys) {
				if (!connected.has(key)) connected.set(key, Date.now() - started);
			}
		}),
		watch(250, async () => {
			const now = usage(ctx.stack);
			memory.push({
				ms: Date.now() - started,
				servicesMb: now.servicesMb,
				sidecarMb: now.sidecarMb,
			});
		}),
	];

	let lastSentMs = 0;
	const calls = await Promise.all(
		Array.from({ length: creations }, async (_, index) => {
			const handle = client.counter.getOrCreate([`a${index}`]);
			lastSentMs = Date.now() - started;
			try {
				const count = await handle.increment();
				return {
					index,
					ok: count === 1,
					ms: Date.now() - started,
					error: count === 1 ? "" : `the count was ${count}`,
				};
			} catch (error) {
				return {
					index,
					ok: false,
					ms: Date.now() - started,
					error: describeError(error),
				};
			}
		}),
	);
	const succeeded = calls.filter((call) => call.ok);
	const failed = calls.filter((call) => !call.ok);
	const errors: Record<string, number> = {};
	for (const call of failed) errors[call.error] = (errors[call.error] ?? 0) + 1;

	// Each actor says which node it runs on, and that node's process says how
	// many actors were awake in it at once.
	const perNode = new Map<string, { actors: number; peak: number }>();
	const infoErrors: string[] = [];
	const infoStarted = Date.now();
	const infoMs: number[] = [];
	await Promise.all(
		succeeded.map(async (call) => {
			try {
				const sent = Date.now();
				const info = await client.counter.get([`a${call.index}`]).info();
				infoMs.push(Date.now() - sent);
				const node = perNode.get(info.node) ?? { actors: 0, peak: 0 };
				node.actors += 1;
				node.peak = Math.max(node.peak, Number(info.peak));
				perNode.set(info.node, node);
			} catch (error) {
				infoErrors.push(describeError(error));
			}
		}),
	);
	const infoTookMs = Date.now() - infoStarted;
	// What the Engine says of every actor, for the calls that failed.
	const actors = await appActors(ctx.stack, app).catch(() => []);
	const byKey = new Map(actors.map((actor) => [String(actor.key), actor]));
	const states: Record<string, number> = {};
	for (const actor of actors) {
		const state = actor.destroy_ts
			? "destroyed"
			: actor.connectable_ts
				? "connectable"
				: actor.pending_scale_up_ts
					? "pending scale-up"
					: actor.sleep_ts
						? "asleep"
						: "starting";
		states[state] = (states[state] ?? 0) + 1;
	}
	const failures = failed.slice(0, 20).map((call) => {
		const actor = byKey.get(`a${call.index}`);
		return {
			key: `a${call.index}`,
			ms: call.ms,
			error: call.error,
			actor: actor && {
				id: actor.actor_id,
				createMs: actor.create_ts - started,
				pendingScaleUpMs:
					actor.pending_scale_up_ts && actor.pending_scale_up_ts - started,
				connectableMs: actor.connectable_ts && actor.connectable_ts - started,
				sleepMs: actor.sleep_ts && actor.sleep_ts - started,
			},
		};
	});

	// One more look, so a node that came up last is counted.
	await sleep(1000);
	watching = false;
	await Promise.all(watchers);
	const usageAfter = usage(ctx.stack);
	const vms = await nodeVms(ctx.stack, app);

	// The Engine asks once for each actor that found no node. Services
	// answers each when the node has connected.
	const asked = ctx.asked
		.slice(askedFrom)
		.filter((request) => request.app === app)
		.map((request) => ({
			ms: request.atMs - started,
			answeredMs: request.answeredMs - started,
			status: request.status,
		}));
	const statuses: Record<string, number> = {};
	for (const request of asked) {
		statuses[request.status] = (statuses[request.status] ?? 0) + 1;
	}
	const latencies = succeeded.map((call) => call.ms);
	const first = Math.min(...latencies);
	const last = Math.max(...latencies);
	const peak = Math.max(0, ...[...perNode.values()].map((node) => node.peak));
	const most = Math.max(0, ...[...perNode.values()].map((node) => node.actors));
	const sidecarPeakMb = Math.max(
		0,
		...memory.map((sample) => sample.sidecarMb),
	);

	const numbers = {
		creations,
		succeeded: succeeded.length,
		failed: failed.length,
		errors,
		sentWithinMs: lastSentMs,
		firstResponseMs: first,
		p50Ms: percentile(latencies, 50),
		p95Ms: percentile(latencies, 95),
		p99Ms: percentile(latencies, 99),
		maxMs: last,
		lastFailureMs: Math.max(0, ...failed.map((call) => call.ms)),
		scaleUpRequests: asked.length,
		scaleUpStatuses: statuses,
		scaleUpFirstSentMs: Math.min(...asked.map((request) => request.ms)),
		scaleUpLastSentMs: Math.max(...asked.map((request) => request.ms)),
		scaleUpFirstAnsweredMs: Math.min(
			...asked.map((request) => request.answeredMs),
		),
		scaleUpLastAnsweredMs: Math.max(
			...asked.map((request) => request.answeredMs),
		),
		nodesBooted: booted.size,
		nodesConnected: connected.size,
		nodeFirstSeenMs: [...booted.values()].sort((a, b) => a - b),
		nodeConnectedMs: [...connected.values()].sort((a, b) => a - b),
		nodeVmsAfterBurst: vms.length,
		actorsPerNode: [...perNode.values()]
			.map((node) => node.actors)
			.sort((a, b) => b - a),
		peakActorsOnTheNode: peak,
		// One action on each awake actor, all at once.
		infoAllAtOnce: {
			tookMs: infoTookMs,
			p50Ms: percentile(infoMs, 50),
			p95Ms: percentile(infoMs, 95),
			p99Ms: percentile(infoMs, 99),
		},
		memory: {
			sidecarBeforeMb: usageBefore.sidecarMb,
			sidecarAfterMb: usageAfter.sidecarMb,
			sidecarPeakMb,
			servicesBeforeMb: usageBefore.servicesMb,
			servicesAfterMb: usageAfter.servicesMb,
			sidecarMbPerActor:
				succeeded.length > 0
					? Math.round(
							((usageAfter.sidecarMb - usageBefore.sidecarMb) /
								succeeded.length) *
								1000,
						) / 1000
					: null,
		},
		cpuSeconds:
			Math.round((usageAfter.cpuSeconds - usageBefore.cpuSeconds) * 100) / 100,
		infoErrors,
		nodesBeforeBurst: coldNodes.length,
		nodeVmsBeforeBurst: coldVms.length,
		actorStatesAfterBurst: states,
		failures,
	};

	const checks = [
		check(
			"the app was cold",
			coldNodes.length === 0 && coldVms.length === 0,
			`${coldNodes.length} nodes and ${coldVms.length} VMs before the burst`,
		),
		check(
			"every call was sent within 1 s",
			lastSentMs <= 1000,
			`${lastSentMs} ms`,
		),
		check("0 errors", failed.length === 0, JSON.stringify(errors)),
		check(
			"exactly 1 node boots",
			booted.size === 1 && connected.size === 1 && vms.length === 1,
			`${booted.size} booted, ${connected.size} connected, ${vms.length} VMs`,
		),
		check(
			`all ${creations} actors run on that node`,
			most === creations && perNode.size === 1 && infoErrors.length === 0,
			`${most} on the node, peak ${peak}, ${infoErrors.length} actors did not answer`,
		),
		check(
			"every scale-up request was answered 200",
			asked.length > 0 && asked.every((request) => request.status === 200),
			`${asked.length} requests: ${JSON.stringify(statuses)}`,
		),
		check(
			"no scale-up request was answered while the Engine listed no node",
			asked.every((request) => request.answeredMs >= notListedMs),
			`first answer at ${numbers.scaleUpFirstAnsweredMs} ms; the Engine listed no node at ${notListedMs} ms and the node by ${Math.min(...connected.values())} ms`,
		),
		check(
			"first response within B + 3 s",
			first <= B_MS + 3000,
			`${first} ms against ${B_MS + 3000} ms`,
		),
		check(
			"last response within 2B + 10 s and under 30 s",
			last <= 2 * B_MS + 10_000 && last < 30_000,
			`${last} ms against ${2 * B_MS + 10_000} ms`,
		),
	];
	return finish(checks, numbers);
}
