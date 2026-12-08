// LT6: a ramp of awake actors past what one node runs. Services runs with
// its defaults: a node that holds 900 actors asks for another node, and an
// app gets four nodes at most. The app's VMs have the default 128 MB heap, on
// which one node died near 2,000 awake actors (LT5). The test raises the
// app's awake actors step by step to 3,584, with one action sent every 10 ms
// for the whole run, and passes when no call fails, no node's process dies
// and the nodes are added as the load requests say.
import { loadavg } from "node:os";
import {
	type Asked,
	type Context,
	check,
	describeError,
	each,
	engine,
	finish,
	nodeVms,
	type RunResult,
	readLog,
	round,
	sleep,
	type Timed,
	timed,
	usage,
	withApp,
} from "./lib.ts";

/** Awake actors at each step. DYNAMIC_APPS_LOAD_LT6_STEPS overrides it. */
const STEPS: number[] = (
	process.env.DYNAMIC_APPS_LOAD_LT6_STEPS ?? "512,1024,1792,2560,3584"
)
	.split(",")
	.map(Number);
/** What Services runs with: its defaults, unless the run's environment says otherwise. */
const HINT = Number(
	process.env.DYNAMIC_APPS_LOAD_LT6_HINT ??
		JSON.parse(process.env.DYNAMIC_APPS_LOAD_SERVICES_ENV ?? "{}")
			.DYNAMIC_APPS_EXPERIMENTAL_NODE_ACTOR_HINT ??
		900,
);
const MAX_NODES = Number(
	JSON.parse(process.env.DYNAMIC_APPS_LOAD_SERVICES_ENV ?? "{}")
		.DYNAMIC_APPS_EXPERIMENTAL_MAX_NODES ?? 4,
);
/** The most actors a node may hold at the end: under what one node passed in LT5. */
const MOST_ON_A_NODE = 1600;
/** The most load requests a run may send. */
const MOST_LOAD_REQUESTS = 20;
/** New actors made at once while a step fills. */
const FILL_AT_ONCE = 8;
/** New actors made one at a time at the end of a step, which are the timed starts. */
const TIMED_STARTS = 20;
/** Actions sent one at a time to actors that are already awake. */
const TIMED_ACTIONS = 300;
/** Actors called at once by the sweep that checks every actor. */
const SWEEP_AT_ONCE = 64;
const IDLE_MS = 5000;
/**
 * A soak after the ramp, off unless DYNAMIC_APPS_LOAD_LT6_SOAK_S is set: the
 * actors stay awake and are called for this many seconds, to see whether a
 * node's memory keeps growing with no new actor.
 */
const SOAK_S = Number(process.env.DYNAMIC_APPS_LOAD_LT6_SOAK_S ?? 0);
const SOAK_SWEEP_EVERY_MS = 20_000;
/** One background action is sent this often, for the whole run. */
const BACKGROUND_EVERY_MS = 10;
/** How often the Engine is asked which nodes it lists. */
const WATCH_EVERY_MS = 50;
/**
 * What a timed start and a timed action stayed under at their p99 in LT5, on
 * one node and a quiet machine. Reported, and not part of the pass: on a busy
 * machine one slow call of twenty passes them.
 */
const START_P99_MS = 100;
const ACTION_P99_MS = 15;

interface Step {
	actors: number;
	/** Seconds since the ramp started when the step's measurements ended. */
	atS: number;
	/** New actors made eight at a time. */
	fill: Timed;
	/** New actors made one at a time, with the step's other actors awake. */
	start: Timed;
	/** One action at a time on actors that were already awake. */
	action: Timed;
	/** The background actions sent during the step. */
	background: Timed;
	/** Those sent while the step made its new actors, before its other calls. */
	backgroundWhileCreating: Timed;
	/** One action on every actor, 64 at a time. */
	sweep: Timed & { tookMs: number };
	/** The nodes the Engine lists, and the actors that answered from each. */
	nodes: number;
	actorsByNode: Record<string, number>;
	/** What each node's own process says of its memory, in MB. */
	memoryByNode: Record<
		string,
		{ heapUsedMb: number; heapTotalMb: number; externalMb: number }
	>;
	sidecarMb: number;
	servicesMb: number;
	busyCores: number;
	idleCores: number;
	loadAverage: number;
	failed: string;
}

/** One line of Services' log for a load request the app's actor took. */
interface Taken {
	atMs: number;
	node: string;
	added: boolean;
}

/** The load requests Services logged for the app, oldest first. */
function takenLoadRequests(ctx: Context, app: string): Taken[] {
	const taken: Taken[] = [];
	// The log has color codes.
	const plain = readLog(ctx.stack, "services").replace(/\u001b\[[0-9;]*m/g, "");
	for (const line of plain.split("\n")) {
		if (!line.includes("experimental load request") || !line.includes(app)) {
			continue;
		}
		const added = /added=(true|false)/.exec(line);
		const node = /node_id="([^"]*)"/.exec(line);
		const at = Date.parse(line.trim().split(/\s+/)[0]);
		if (!added || !node || Number.isNaN(at)) continue;
		taken.push({ atMs: at, node: node[1], added: added[1] === "true" });
	}
	return taken;
}

export function run(ctx: Context): Promise<RunResult> {
	return withApp(
		ctx,
		// The actors stay awake for the whole ramp. The VM's heap is the default.
		{ env: { LOAD_SLEEP_MS: "3600000" } },
		(app) => ramp(ctx, app),
	);
}

async function ramp(ctx: Context, app: string): Promise<RunResult> {
	const client: any = ctx.apps.client(app);
	const listedNow = async (): Promise<string[]> => {
		const { body } = await engine(
			ctx.stack,
			`/pools/default/nodes?namespace=dynamic-app-${app}`,
		);
		return (body.nodes ?? [])
			.filter((node: any) => node.connected && !node.stopping)
			.map((node: any) => node.key);
	};
	const coldNodes = await listedNow();
	const idleBefore = usage(ctx.stack);
	const started = Date.now();
	const steps: Step[] = [];

	/** The actors that answered their creation, and when. */
	const created: Array<{ key: string; node: string; atMs: number }> = [];
	const createErrors: string[] = [];

	// The watcher: when the Engine first listed each node, and when one left.
	// A node that is listed again only lost its connection for a moment.
	const listed = new Map<string, number>();
	const left = new Map<string, number>();
	let reconnects = 0;
	const timeline: Array<{ atS: number; awake: number; nodes: number }> = [];
	let watching = true;
	const watcher = (async () => {
		let last = -1;
		while (watching) {
			try {
				const now = Date.now();
				const keys = await listedNow();
				for (const key of keys) {
					if (!listed.has(key)) listed.set(key, now);
					if (left.delete(key)) reconnects += 1;
				}
				for (const key of listed.keys()) {
					if (!keys.includes(key) && !left.has(key)) left.set(key, now);
				}
				if (keys.length !== last) {
					last = keys.length;
					timeline.push({
						atS: round((now - started) / 1000, 2),
						awake: created.length,
						nodes: keys.length,
					});
				}
			} catch {
				// The next look asks again.
			}
			await sleep(WATCH_EVERY_MS);
		}
	})();

	// The background caller: one action every 10 ms on an actor that is awake.
	const background: Array<{ atMs: number; ms: number }> = [];
	const backgroundErrors: Array<{ atMs: number; error: string }> = [];
	let calling = true;
	const pending = new Set<Promise<void>>();
	const caller = (async () => {
		while (calling) {
			if (created.length > 0) {
				const { key } = created[Math.floor(Math.random() * created.length)];
				const atMs = Date.now();
				const begun = performance.now();
				const call: Promise<void> = client.counter
					.get([key])
					.increment()
					.then(
						() => {
							background.push({ atMs, ms: performance.now() - begun });
						},
						(error: unknown) => {
							backgroundErrors.push({ atMs, error: describeError(error) });
						},
					)
					.finally(() => pending.delete(call));
				pending.add(call);
			}
			await sleep(BACKGROUND_EVERY_MS);
		}
	})();

	/** Makes a new actor, which says which node it started on. */
	const create = async (key: string, samples: number[], errors: string[]) => {
		const begun = performance.now();
		try {
			const info = await client.counter.getOrCreate([key]).info();
			samples.push(performance.now() - begun);
			created.push({ key, node: info.node, atMs: Date.now() });
		} catch (error) {
			errors.push(describeError(error));
			createErrors.push(describeError(error));
		}
	};

	/** When each step made its new actors. */
	const creating: Array<[number, number]> = [];
	const whileCreating = (windows: Array<[number, number]>) =>
		timed(
			background
				.filter((call) =>
					windows.some(([from, to]) => call.atMs >= from && call.atMs < to),
				)
				.map((call) => call.ms),
			[],
		);

	let made = 0;
	for (const target of STEPS) {
		const stepStarted = Date.now();
		// Fill: new actors eight at a time, up to the last timed starts.
		const fillKeys: string[] = [];
		const fillTo = Math.max(made, target - TIMED_STARTS);
		for (; made < fillTo; made++) fillKeys.push(`a${made}`);
		const fillMs: number[] = [];
		const fillErrors: string[] = [];
		await each(fillKeys, FILL_AT_ONCE, (key) =>
			create(key, fillMs, fillErrors),
		);

		// Timed starts: a new actor, one at a time.
		const startMs: number[] = [];
		const startErrors: string[] = [];
		for (; made < target; made++) {
			await create(`a${made}`, startMs, startErrors);
		}

		const createdBy = Date.now();
		creating.push([stepStarted, createdBy]);

		// Timed actions: an actor that is already awake, one at a time.
		const beforeActions = usage(ctx.stack);
		const actionsStarted = Date.now();
		const actionMs: number[] = [];
		const actionErrors: string[] = [];
		for (let index = 0; index < TIMED_ACTIONS; index++) {
			const { key } = created[Math.floor(Math.random() * created.length)];
			const begun = performance.now();
			try {
				await client.counter.get([key]).increment();
				actionMs.push(performance.now() - begun);
			} catch (error) {
				actionErrors.push(describeError(error));
			}
		}
		const afterActions = usage(ctx.stack);
		const busyCores =
			(afterActions.cpuSeconds - beforeActions.cpuSeconds) /
			((Date.now() - actionsStarted) / 1000);

		// Sweep: every actor answers, and says which node it is awake in.
		const sweepMs: number[] = [];
		const sweepErrors: string[] = [];
		const actorsByNode: Record<string, number> = {};
		const oneOf: Record<string, string> = {};
		const sweepStarted = Date.now();
		await each(
			Array.from({ length: made }, (_, index) => `a${index}`),
			SWEEP_AT_ONCE,
			async (key) => {
				const begun = performance.now();
				try {
					const info = await client.counter.get([key]).info();
					sweepMs.push(performance.now() - begun);
					actorsByNode[info.node] = (actorsByNode[info.node] ?? 0) + 1;
					oneOf[info.node] = key;
				} catch (error) {
					sweepErrors.push(describeError(error));
				}
			},
		);
		const sweepTookMs = Date.now() - sweepStarted;

		const memoryByNode: Step["memoryByNode"] = {};
		for (const [node, key] of Object.entries(oneOf)) {
			const memory = await client.counter
				.get([key])
				.memory()
				.catch(() => null);
			if (memory) {
				memoryByNode[node] = {
					heapUsedMb: memory.heapUsedMb,
					heapTotalMb: memory.heapTotalMb,
					externalMb: memory.externalMb,
				};
			}
		}

		// Idle: the actors are awake and only the background caller calls.
		const beforeIdle = usage(ctx.stack);
		await sleep(IDLE_MS);
		const afterIdle = usage(ctx.stack);
		const idleCores =
			(afterIdle.cpuSeconds - beforeIdle.cpuSeconds) / (IDLE_MS / 1000);

		const stepEnded = Date.now();
		const inStep = (atMs: number) => atMs >= stepStarted && atMs < stepEnded;
		const stepBackground = timed(
			background.filter((call) => inStep(call.atMs)).map((call) => call.ms),
			backgroundErrors
				.filter((call) => inStep(call.atMs))
				.map((call) => call.error),
		);
		const nodes = await listedNow().catch((): string[] => []);
		const failures: string[] = [];
		const errors =
			fillErrors.length +
			startErrors.length +
			actionErrors.length +
			sweepErrors.length +
			Object.values(stepBackground.errors).reduce((sum, n) => sum + n, 0);
		if (errors > 0) failures.push(`${errors} calls failed`);
		if (left.size > 0) {
			failures.push(`${left.size} nodes left the Engine's list`);
		}
		const answered = Object.values(actorsByNode).reduce((sum, n) => sum + n, 0);
		if (answered < made && sweepErrors.length === 0) {
			failures.push(`${answered} of ${made} actors answered`);
		}

		const step: Step = {
			actors: made,
			atS: round((stepEnded - started) / 1000, 1),
			fill: timed(fillMs, fillErrors),
			start: timed(startMs, startErrors),
			action: timed(actionMs, actionErrors),
			background: stepBackground,
			backgroundWhileCreating: whileCreating([[stepStarted, createdBy]]),
			sweep: { ...timed(sweepMs, sweepErrors), tookMs: sweepTookMs },
			nodes: nodes.length,
			actorsByNode,
			memoryByNode,
			sidecarMb: afterIdle.sidecarMb,
			servicesMb: afterIdle.servicesMb,
			busyCores: round(busyCores, 2),
			idleCores: round(idleCores, 2),
			loadAverage: round(loadavg()[0], 1),
			failed: failures.join("; "),
		};
		steps.push(step);
		console.log(
			`  ${made} actors on ${step.nodes} nodes (${Object.values(actorsByNode).join(", ")}): start p50 ${step.start.p50Ms} p99 ${step.start.p99Ms} ms, action p50 ${step.action.p50Ms} p95 ${step.action.p95Ms} p99 ${step.action.p99Ms} ms, background p50 ${step.background.p50Ms} p99 ${step.background.p99Ms} ms, heap ${Object.values(
				memoryByNode,
			)
				.map((memory) => memory.heapUsedMb)
				.join(
					", ",
				)} MB, sidecar ${step.sidecarMb} MB, load ${step.loadAverage}${step.failed ? `, FAILED: ${step.failed}` : ""}`,
		);
		if (step.failed) break;
	}

	// The soak: no new actor, the background caller goes on, and every actor
	// is called once every 20 s.
	const soak: Array<{
		atS: number;
		errors: number;
		heapUsedMb: number[];
		heapTotalMb: number[];
		sidecarMb: number;
	}> = [];
	const soakStarted = Date.now();
	while (SOAK_S > 0 && !steps.some((step) => step.failed)) {
		const oneOf = new Map<string, string>();
		let errors = 0;
		await each(
			Array.from({ length: made }, (_, index) => `a${index}`),
			SWEEP_AT_ONCE,
			async (key) => {
				try {
					oneOf.set((await client.counter.get([key]).info()).node, key);
				} catch {
					errors += 1;
				}
			},
		);
		// In the order the Engine listed the nodes.
		const memory = await Promise.all(
			[...listed.keys()].map((node) =>
				client.counter
					.get([oneOf.get(node) ?? "a0"])
					.memory()
					.catch(() => null),
			),
		);
		soak.push({
			atS: round((Date.now() - soakStarted) / 1000, 1),
			errors,
			heapUsedMb: memory.map((each) => each?.heapUsedMb ?? -1),
			heapTotalMb: memory.map((each) => each?.heapTotalMb ?? -1),
			sidecarMb: usage(ctx.stack).sidecarMb,
		});
		console.log(
			`  soak ${soak[soak.length - 1].atS} s: heap ${soak[soak.length - 1].heapUsedMb.join(", ")} MB, sidecar ${soak[soak.length - 1].sidecarMb} MB, ${errors} errors`,
		);
		if (Date.now() - soakStarted >= SOAK_S * 1000) break;
		await sleep(SOAK_SWEEP_EVERY_MS);
	}
	const soakErrors = soak.reduce((sum, look) => sum + look.errors, 0);

	calling = false;
	await caller;
	await Promise.all([...pending]);
	// A node that a load request added in the ramp's last moments gets time
	// to connect before the nodes are counted.
	const expected = () =>
		Math.min(
			MAX_NODES,
			1 + takenLoadRequests(ctx, app).filter((request) => request.added).length,
		);
	for (let look = 0; look < 100 && listed.size < expected(); look++) {
		await sleep(100);
	}
	watching = false;
	await watcher;

	const last = steps[steps.length - 1];
	const failed = steps.find((step) => step.failed);
	const status = await ctx.apps.status(app).catch(() => ({ nodes: [] }));
	const vms = await nodeVms(ctx.stack, app);
	const listedAtTheEnd = await listedNow().catch((): string[] => []);
	const asked: Asked[] = ctx.asked.filter(
		(request) => request.app === app && request.reason === "load",
	);
	const noNodeRequests = ctx.asked.filter(
		(request) => request.app === app && request.reason !== "load",
	);
	const taken = takenLoadRequests(ctx, app);
	const dropped = readLog(ctx.stack, "services")
		.split("\n")
		.filter(
			(line) =>
				line.includes("the node's process is gone") && line.includes(app),
		).length;

	// Each node in the order the Engine listed it, with the load request that
	// added it: the one Services took and added a node for, just before.
	const order = [...listed.entries()].sort((a, b) => a[1] - b[1]);
	const accepted = taken.filter((request) => request.added);
	const awakeAt = (atMs: number) =>
		created.filter((actor) => actor.atMs <= atMs).length;
	const nodesAdded = order.map(([node, listedMs], index) => {
		const first = created.find((actor) => actor.node === node);
		// The first node came from a request for an actor that found no node.
		const request = index === 0 ? undefined : accepted[index - 1];
		return {
			node,
			listedAtS: round((listedMs - started) / 1000, 2),
			awakeWhenListed: awakeAt(listedMs),
			askedBy: request?.node ?? "",
			askedAtS: request ? round((request.atMs - started) / 1000, 2) : null,
			awakeWhenAsked: request ? awakeAt(request.atMs) : null,
			/** From the load request to the Engine listing the node. */
			askedToListedMs: request ? listedMs - request.atMs : null,
			/** From the load request to the first new actor that answered from the node. */
			askedToFirstActorMs: request && first ? first.atMs - request.atMs : null,
			actorsAtTheEnd: last?.actorsByNode[node] ?? 0,
		};
	});

	// How many actors had started on each node by every 128th creation.
	const filling: Array<{ awake: number; byNode: number[] }> = [];
	const counts = new Map<string, number>(order.map(([node]) => [node, 0]));
	[...created]
		.sort((a, b) => a.atMs - b.atMs)
		.forEach((actor, index, sorted) => {
			counts.set(actor.node, (counts.get(actor.node) ?? 0) + 1);
			if ((index + 1) % 128 === 0 || index + 1 === sorted.length) {
				filling.push({ awake: index + 1, byNode: [...counts.values()] });
			}
		});

	const all = timed(
		background.map((call) => call.ms),
		backgroundErrors.map((call) => call.error),
	);
	const numbers = {
		hint: HINT,
		maxNodes: MAX_NODES,
		vmMemoryMb: 128,
		steps,
		nodesOverTime: timeline,
		nodesAdded,
		/** In the order of `nodesAdded`. */
		actorsStartedByNode: filling,
		loadRequests: asked.map((request) => ({
			atS: round((request.atMs - started) / 1000, 2),
			node: request.node ?? "",
			actorCount: request.actorCount ?? null,
			status: request.status,
			answeredInMs: request.answeredMs - request.atMs,
			awake: awakeAt(request.atMs),
		})),
		loadRequestsTaken: taken.map((request) => ({
			atS: round((request.atMs - started) / 1000, 2),
			node: request.node,
			added: request.added,
		})),
		noNodeRequests: noNodeRequests.length,
		actorsByNodeAtTheEnd: last?.actorsByNode ?? {},
		background: all,
		/** The background actions sent while new actors were being made. */
		backgroundWhileCreating: whileCreating(creating),
		created: created.length,
		createErrors: createErrors.length,
		sidecarBeforeMb: idleBefore.sidecarMb,
		servicesBeforeMb: idleBefore.servicesMb,
		sidecarAfterMb: last?.sidecarMb ?? 0,
		nodeVmsAtTheEnd: vms.length,
		nodesDroppedByServices: dropped,
		nodeReconnects: reconnects,
		/** Whether every step's timed starts and actions stayed under LT5's p99. */
		soak,
		underLt5P99: steps.every(
			(step) =>
				step.start.p99Ms < START_P99_MS && step.action.p99Ms < ACTION_P99_MS,
		),
		tookS: round((Date.now() - started) / 1000, 1),
	};

	const errors = steps.reduce(
		(sum, step) =>
			sum +
			[step.fill, step.start, step.action, step.sweep].reduce(
				(inner, each) =>
					inner + Object.values(each.errors).reduce((a, b) => a + b, 0),
				0,
			),
		backgroundErrors.length + soakErrors,
	);
	const most = Math.max(0, ...Object.values(last?.actorsByNode ?? {}));
	const target = STEPS[STEPS.length - 1];
	const firstRequest = asked[0];
	console.log(
		`  info  timed start / action p99 against LT5's ${START_P99_MS} / ${ACTION_P99_MS} ms: ${steps
			.map(
				(step) => `${step.actors}: ${step.start.p99Ms} / ${step.action.p99Ms}`,
			)
			.join(", ")}`,
	);
	const checks = [
		check(
			"the app was cold",
			coldNodes.length === 0,
			`${coldNodes.length} nodes before the ramp`,
		),
		check(
			`the ramp reached ${target} awake actors`,
			!failed && last?.actors === target,
			failed
				? `failed at ${failed.actors}: ${failed.failed}`
				: `${last?.actors}`,
		),
		check(
			"no creation and no call failed",
			errors === 0,
			`${errors} failed of ${created.length} creations, ${all.count + backgroundErrors.length} background actions and the steps' calls${
				errors > 0
					? `: ${JSON.stringify(all.errors)} ${createErrors.slice(0, 3).join("; ")}`
					: ""
			}`,
		),
		check(
			"no node's process died: every node the Engine listed is listed at the end",
			left.size === 0 &&
				dropped === 0 &&
				order.every(([node]) => listedAtTheEnd.includes(node)) &&
				status.nodes.filter((node) => node.state === "ready").length ===
					order.length &&
				vms.length === order.length,
			`${order.length} listed, ${left.size} left, ${reconnects} reconnected, ${dropped} dropped by Services, ${listedAtTheEnd.length} listed and ${vms.length} VMs at the end`,
		),
		check(
			`a node was added for each load request Services took, up to ${MAX_NODES}`,
			order.length === Math.min(MAX_NODES, 1 + accepted.length) &&
				order.length >= 2,
			`${order.length} nodes, ${accepted.length} requests added a node, ${taken.length - accepted.length} added none`,
		),
		check(
			// Eight starts are on their way at once, so the count the request
			// carries is the hint or a few more.
			`the first load request came from the first node at ${HINT} actors`,
			firstRequest !== undefined &&
				(firstRequest.actorCount ?? 0) >= HINT &&
				(firstRequest.actorCount ?? 0) < HINT + FILL_AT_ONCE &&
				firstRequest.node === order[0]?.[0],
			firstRequest
				? `${firstRequest.actorCount} actors on ${firstRequest.node}`
				: "no load request",
		),
		check(
			"every node that was added took actors",
			nodesAdded.every((node) => node.actorsAtTheEnd > 0),
			nodesAdded.map((node) => node.actorsAtTheEnd).join(", "),
		),
		check(
			`no node holds more than ${MOST_ON_A_NODE} actors`,
			most <= MOST_ON_A_NODE,
			`the fullest holds ${most}`,
		),
		check(
			`every load request was answered 200, and fewer than ${MOST_LOAD_REQUESTS} were sent`,
			asked.every((request) => request.status === 200) &&
				asked.length < MOST_LOAD_REQUESTS,
			`${asked.length} sent, answered in ${asked.map((request) => request.answeredMs - request.atMs).join(", ")} ms`,
		),
		check(
			// An actor waits for a VM only through such a request.
			"nobody waited for a VM: no request for an actor with no node after the first node",
			noNodeRequests.every(
				(request) => request.atMs <= (order[0]?.[1] ?? 0) + 1000,
			),
			`${noNodeRequests.length} such requests in all`,
		),
	];
	return finish(checks, numbers);
}
