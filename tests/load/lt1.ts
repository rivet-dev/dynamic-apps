// LT1: a burst of actor creations into a cold app. With 200 creations the
// app must grow to exactly the nodes it needs; with 300 it must stop at its
// cap and fail the creations that do not fit.
import { createClient } from "rivetkit/client";
import {
	appActors,
	B_MS,
	type Context,
	check,
	describeError,
	finish,
	percentile,
	poolNodes,
	poolStats,
	type RunResult,
	refusals,
	scrape,
	sleep,
	withApp,
} from "./lib.ts";

const SLOTS = 32;
const MAX_NODES = 8;

export function run(ctx: Context, creations: number): Promise<RunResult> {
	return withApp(
		ctx,
		{
			// The actors stay awake for the whole run, so the counts at the end
			// are the counts of the burst.
			env: { LOAD_SLEEP_MS: "300000" },
			scaling: { minNodes: 0, maxNodes: MAX_NODES, maxActorsPerNode: SLOTS },
		},
		(app) => burst(ctx, app, creations),
	);
}

async function burst(
	ctx: Context,
	app: string,
	creations: number,
): Promise<RunResult> {
	// DYNAMIC_APPS_LOAD_LT1_RETRY_TOKENS gives the client a larger retry
	// budget than RivetKit's 100, for a run made to find a cause.
	const tokens = process.env.DYNAMIC_APPS_LOAD_LT1_RETRY_TOKENS;
	const client: any = tokens
		? createClient({
				endpoint: ctx.stack.endpoint,
				token: ctx.stack.token,
				namespace: `dynamic-app-${app}`,
				poolName: "default",
				retryBudget: { maxTokens: Number(tokens) },
			})
		: ctx.apps.client(app);
	const coldNodes = await poolNodes(ctx.stack, app);
	const refusedBefore = refusals(await scrape(ctx.stack));
	const askedFrom = ctx.asked.length;

	// Every node the app or the Engine ever lists, with when it was first seen.
	const booted = new Map<string, number>();
	const connected = new Map<string, number>();
	let watching = true;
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
			for (const key of await poolNodes(ctx.stack, app)) {
				if (!connected.has(key)) connected.set(key, Date.now() - started);
			}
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
	// many actors it ever held at once.
	const perNode = new Map<string, { actors: number; peak: number }>();
	const infoErrors: string[] = [];
	await Promise.all(
		succeeded.map(async (call) => {
			try {
				const info = await client.counter.get([`a${call.index}`]).info();
				const node = perNode.get(info.node) ?? { actors: 0, peak: 0 };
				node.actors += 1;
				node.peak = Math.max(node.peak, Number(info.peak));
				perNode.set(info.node, node);
			} catch (error) {
				infoErrors.push(describeError(error));
			}
		}),
	);
	// What the Engine says of every actor, for the calls that failed.
	const actors = await appActors(ctx.stack, app).catch(() => []);
	const byKey = new Map(actors.map((actor) => [String(actor.key), actor]));
	const states: Record<string, number> = {};
	for (const actor of actors) {
		const state = actor.destroy_ts
			? "destroyed"
			: actor.connectable_ts
				? "connectable"
				: actor.pending_allocation_ts
					? "pending allocation"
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
				pendingAllocationMs:
					actor.pending_allocation_ts && actor.pending_allocation_ts - started,
				connectableMs: actor.connectable_ts && actor.connectable_ts - started,
				startMs: actor.start_ts && actor.start_ts - started,
				sleepMs: actor.sleep_ts && actor.sleep_ts - started,
			},
		};
	});

	// One more look, so a node that came up last is counted.
	await sleep(1000);
	watching = false;
	await Promise.all(watchers);
	const stats = await poolStats(ctx.stack, app);
	const refused = refusals(await scrape(ctx.stack)) - refusedBefore;

	const asked = ctx.asked
		.slice(askedFrom)
		.filter((request) => request.app === app)
		.map((request) => ({
			ms: request.atMs - started,
			desiredNodes: request.desiredNodes,
			drain: request.drain.length,
			status: request.status,
		}));
	const highest = Math.max(0, ...asked.map((request) => request.desiredNodes));
	const latencies = succeeded.map((call) => call.ms);
	const first = Math.min(...latencies);
	const last = Math.max(...latencies);
	const peak = Math.max(0, ...[...perNode.values()].map((node) => node.peak));
	const most = Math.max(0, ...[...perNode.values()].map((node) => node.actors));

	const numbers = {
		creations,
		succeeded: succeeded.length,
		failed: failed.length,
		errors,
		sentWithinMs: lastSentMs,
		firstResponseMs: first,
		p50Ms: percentile(latencies, 50),
		p95Ms: percentile(latencies, 95),
		maxMs: last,
		lastFailureMs: Math.max(0, ...failed.map((call) => call.ms)),
		desiredNodes: asked,
		proxyRequests: asked.length,
		highestDesiredNodes: highest,
		nodesBooted: booted.size,
		nodesConnected: connected.size,
		nodeFirstSeenMs: [...booted.values()].sort((a, b) => a - b),
		nodeConnectedMs: [...connected.values()].sort((a, b) => a - b),
		actorsPerNode: [...perNode.values()]
			.map((node) => node.actors)
			.sort((a, b) => b - a),
		peakActorsOnANode: peak,
		poolStats: stats,
		nodeFullRefusals: refused,
		infoErrors,
		nodesBeforeBurst: coldNodes.length,
		clientRetryTokens: tokens ? Number(tokens) : "default (100)",
		actorStatesAfterBurst: states,
		failures,
	};

	const checks = [
		check(
			"the app was cold",
			coldNodes.length === 0,
			`${coldNodes.length} nodes before the burst`,
		),
		check(
			"every call was sent within 1 s",
			lastSentMs <= 1000,
			`${lastSentMs} ms`,
		),
		check(
			"no node ever held more than 32",
			peak <= SLOTS && most <= SLOTS && infoErrors.length === 0,
			`peak ${peak}, most at the end ${most}, ${infoErrors.length} actors did not answer`,
		),
	];
	if (creations <= SLOTS * MAX_NODES) {
		const needed = Math.ceil((creations + SLOTS / 4) / SLOTS);
		checks.push(
			check("0 errors", failed.length === 0, JSON.stringify(errors)),
			check(
				`highest desired_nodes is ${needed}`,
				highest === needed,
				`${highest}`,
			),
			check(
				`exactly ${needed} nodes boot`,
				booted.size === needed && connected.size === needed,
				`${booted.size} booted, ${connected.size} connected`,
			),
			check(
				"at most 14 requests reach the proxy",
				asked.length <= 14,
				`${asked.length}`,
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
		);
	} else {
		const allowed = failed.every(
			(call) =>
				call.error === "actor.no_nodes" ||
				/timeout|timed out/i.test(call.error),
		);
		checks.push(
			check(
				`exactly ${MAX_NODES} nodes boot`,
				booted.size === MAX_NODES && connected.size === MAX_NODES,
				`${booted.size} booted, ${connected.size} connected`,
			),
			check(
				`at least ${SLOTS * MAX_NODES} creations succeed`,
				succeeded.length >= SLOTS * MAX_NODES,
				`${succeeded.length}`,
			),
			check(
				"the rest fail with actor.no_nodes or a timeout",
				allowed,
				JSON.stringify(errors),
			),
		);
	}
	return finish(checks, numbers);
}
