// LT5: how many awake actors one node runs. An app has one node, so every
// actor of the app is awake in the same VM. The test raises the number of
// awake actors step by step and measures, at each step, how long a new actor
// takes to start, how long an action on an awake actor takes, and the memory
// and CPU of the VM's host process. It stops at the first step that fails.
import {
	type Context,
	check,
	describeError,
	each,
	finish,
	nodeVms,
	poolNodes,
	type RunResult,
	round,
	sleep,
	type Timed,
	timed,
	usage,
	withApp,
} from "./lib.ts";

/** Awake actors at each step. DYNAMIC_APPS_LOAD_LT5_STEPS overrides it. */
const STEPS: number[] = (
	process.env.DYNAMIC_APPS_LOAD_LT5_STEPS ?? "32,64,128,256,512,1024,2048"
)
	.split(",")
	.map(Number);
/** The VM's JavaScript heap. The app default is 128. */
const MEMORY_MB = Number(process.env.DYNAMIC_APPS_LOAD_LT5_MEMORY_MB ?? 128);
/** New actors made at once while a step fills. */
const FILL_AT_ONCE = 8;
/** New actors made one at a time at the end of a step, which are the timed starts. */
const TIMED_STARTS = 20;
/** Actions sent one at a time to actors that are already awake. */
const TIMED_ACTIONS = 300;
/** Actors called at once by the sweep that checks every actor. */
const SWEEP_AT_ONCE = 64;
const IDLE_MS = 5000;

interface Step {
	actors: number;
	/** New actors made eight at a time. */
	fill: Timed;
	/** New actors made one at a time, with the step's other actors awake. */
	start: Timed;
	/** One action at a time on actors that were already awake. */
	action: Timed;
	/** One action on every actor, 64 at a time. */
	sweep: Timed & { tookMs: number; awakeInTheNode: number; nodes: number };
	sidecarMb: number;
	servicesMb: number;
	/** What the node's own process says of its JavaScript heap. */
	heap: { heapUsedMb: number; heapTotalMb: number; externalMb: number } | null;
	/** CPU cores used by Services and the sidecar during the timed actions, and with no call for five seconds. */
	busyCores: number;
	idleCores: number;
	node: string;
	loadAverage: number;
	failed: string;
}

export function run(ctx: Context): Promise<RunResult> {
	return withApp(
		ctx,
		{
			// The actors stay awake for the whole ramp.
			env: { LOAD_SLEEP_MS: "3600000" },
			vm: { memoryMb: MEMORY_MB },
		},
		(app) => ramp(ctx, app),
	);
}

async function ramp(ctx: Context, app: string): Promise<RunResult> {
	const client: any = ctx.apps.client(app);
	const coldNodes = await poolNodes(ctx.stack, app);
	const idleBefore = usage(ctx.stack);
	const { loadavg } = await import("node:os");
	const steps: Step[] = [];
	let made = 0;
	let node = "";

	const call = async (
		key: string,
		create: boolean,
		samples: number[],
		errors: string[],
	) => {
		const started = performance.now();
		try {
			const handle = create
				? client.counter.getOrCreate([key])
				: client.counter.get([key]);
			await handle.increment();
			samples.push(performance.now() - started);
		} catch (error) {
			errors.push(describeError(error));
		}
	};

	for (const target of STEPS) {
		const failures: string[] = [];
		// Fill: new actors eight at a time, up to the last timed starts.
		const fillKeys: string[] = [];
		const fillTo = Math.max(made, target - TIMED_STARTS);
		for (; made < fillTo; made++) fillKeys.push(`a${made}`);
		const fillMs: number[] = [];
		const fillErrors: string[] = [];
		await each(fillKeys, FILL_AT_ONCE, (key) =>
			call(key, true, fillMs, fillErrors),
		);

		// Timed starts: a new actor on the running node, one at a time.
		const startMs: number[] = [];
		const startErrors: string[] = [];
		for (; made < target; made++) {
			await call(`a${made}`, true, startMs, startErrors);
		}

		// Timed actions: an actor that is already awake, one at a time.
		const beforeActions = usage(ctx.stack);
		const actionsStarted = Date.now();
		const actionMs: number[] = [];
		const actionErrors: string[] = [];
		for (let index = 0; index < TIMED_ACTIONS; index++) {
			const key = `a${Math.floor(Math.random() * made)}`;
			await call(key, false, actionMs, actionErrors);
		}
		const afterActions = usage(ctx.stack);
		const busyCores =
			(afterActions.cpuSeconds - beforeActions.cpuSeconds) /
			((Date.now() - actionsStarted) / 1000);

		// Sweep: every actor answers, and says which node it is awake in.
		const sweepMs: number[] = [];
		const sweepErrors: string[] = [];
		const nodes = new Set<string>();
		let awake = 0;
		const sweepStarted = Date.now();
		await each(
			Array.from({ length: made }, (_, index) => `a${index}`),
			SWEEP_AT_ONCE,
			async (key) => {
				const started = performance.now();
				try {
					const info = await client.counter.get([key]).info();
					sweepMs.push(performance.now() - started);
					nodes.add(info.node);
					awake = Math.max(awake, Number(info.live));
				} catch (error) {
					sweepErrors.push(describeError(error));
				}
			},
		);
		const sweepTookMs = Date.now() - sweepStarted;

		const heap = await client.counter
			.get(["a0"])
			.memory()
			.catch(() => null);

		// Idle: the actors are awake and nothing calls them.
		const beforeIdle = usage(ctx.stack);
		await sleep(IDLE_MS);
		const afterIdle = usage(ctx.stack);
		const idleCores =
			(afterIdle.cpuSeconds - beforeIdle.cpuSeconds) / (IDLE_MS / 1000);

		const status = await ctx.apps.status(app).catch(() => ({ nodes: [] }));
		const current = status.nodes.find((each) => each.state === "ready")?.id;
		if (!node) node = current ?? "";
		const errors =
			fillErrors.length +
			startErrors.length +
			actionErrors.length +
			sweepErrors.length;
		if (errors > 0) failures.push(`${errors} calls failed`);
		if (current !== node)
			failures.push(`the node changed from ${node} to ${current ?? "none"}`);
		if (nodes.size > 1)
			failures.push(`actors answered from ${nodes.size} nodes`);
		if (awake < made && sweepErrors.length === 0) {
			failures.push(`${awake} of ${made} actors were awake in the node`);
		}

		const step: Step = {
			actors: made,
			fill: timed(fillMs, fillErrors),
			start: timed(startMs, startErrors),
			action: timed(actionMs, actionErrors),
			sweep: {
				...timed(sweepMs, sweepErrors),
				tookMs: sweepTookMs,
				awakeInTheNode: awake,
				nodes: nodes.size,
			},
			sidecarMb: afterIdle.sidecarMb,
			servicesMb: afterIdle.servicesMb,
			heap,
			busyCores: round(busyCores, 2),
			idleCores: round(idleCores, 2),
			node: current ?? "",
			loadAverage: round(loadavg()[0], 1),
			failed: failures.join("; "),
		};
		steps.push(step);
		console.log(
			`  ${made} actors: start p50 ${step.start.p50Ms} ms p99 ${step.start.p99Ms} ms, action p50 ${step.action.p50Ms} ms p95 ${step.action.p95Ms} ms p99 ${step.action.p99Ms} ms, sidecar ${step.sidecarMb} MB, heap ${step.heap?.heapUsedMb ?? "?"} of ${MEMORY_MB} MB, busy ${step.busyCores} idle ${step.idleCores} cores${step.failed ? `, FAILED: ${step.failed}` : ""}`,
		);
		if (step.failed) break;
	}

	// The knee: the first step whose timed starts or actions take twice what
	// the first step's did.
	const base = steps[0];
	const slow = steps.find(
		(step) =>
			!step.failed &&
			(step.action.p50Ms > 2 * base.action.p50Ms ||
				step.start.p50Ms > 2 * base.start.p50Ms),
	);
	const failed = steps.find((step) => step.failed);
	const last = steps.filter((step) => !step.failed).pop();
	const vms = await nodeVms(ctx.stack, app);
	// What the node printed last, for a step that failed: a process that ran
	// out of memory says so on its way out.
	const nodeLog: string[] = [];
	if (failed) {
		try {
			for await (const row of ctx.apps.logs(app)) {
				if (row.source !== "node") continue;
				if (/^slept /.test(row.message)) continue;
				nodeLog.push(
					`${row.node.slice(0, 8)} ${row.stream}: ${row.message.slice(0, 300)}`,
				);
			}
		} catch (error) {
			nodeLog.push(`the app's logs were not read: ${describeError(error)}`);
		}
	}
	const numbers = {
		vmMemoryMb: MEMORY_MB,
		steps,
		sidecarBeforeMb: idleBefore.sidecarMb,
		servicesBeforeMb: idleBefore.servicesMb,
		mostActorsWithoutFailure: last?.actors ?? 0,
		slowsDownAt: slow?.actors ?? null,
		failsAt: failed?.actors ?? null,
		failure: failed?.failed ?? "",
		sidecarMbPerActor:
			last && base !== last
				? round(
						(last.sidecarMb - base.sidecarMb) / (last.actors - base.actors),
						3,
					)
				: null,
		nodeVmsAtTheEnd: vms.length,
		nodeLogTail: nodeLog.slice(-40),
	};
	const checks = [
		check(
			"the app was cold",
			coldNodes.length === 0,
			`${coldNodes.length} nodes before the ramp`,
		),
		check(
			`the first step of ${STEPS[0]} actors runs with no error`,
			Boolean(base) && !base.failed,
			base?.failed || "no error",
		),
		check(
			"every step before the one that failed kept its actors on one node",
			steps.every((step) => step.failed || step.sweep.nodes === 1),
			steps
				.map(
					(step) =>
						`${step.actors}: ${step.sweep.nodes}${step.failed ? " (failed)" : ""}`,
				)
				.join(", "),
		),
	];
	return finish(checks, numbers);
}
