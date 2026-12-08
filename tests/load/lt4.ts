// LT4: scale to zero and back, five times. Services runs with a node idle
// exit of 10 s. Each cycle starts 10 actors, lets them sleep, waits for the
// node to leave by itself and for the app to have no VM, then calls one actor.
import {
	B_MS,
	type Context,
	check,
	describeError,
	finish,
	nodeVms,
	poolNodes,
	type RunResult,
	sleep,
	waitFor,
	withApp,
} from "./lib.ts";

export const NODE_IDLE_EXIT_MS = 10_000;
/** The Services setting the test needs. */
export const SERVICES_ENV = {
	DYNAMIC_APPS_NODE_IDLE_EXIT_MS: String(NODE_IDLE_EXIT_MS),
};
const CYCLES = 5;
const ACTORS = 10;
const ACTOR_SLEEP_MS = 5000;
/** How long the app is watched at zero for a request that should not come. */
const QUIET_MS = 2 * NODE_IDLE_EXIT_MS;

interface Cycle {
	cycle: number;
	startActorsMs: number;
	/** From the last actor's sleep hook to the node leaving the Engine's list. */
	lastAsleepToNodeLeftMs: number;
	/** From there to the app having no node and no VM. */
	nodeLeftToVmsGoneMs: number;
	/** The scale-up requests of the cycle's first ten calls and of its cold call. */
	scaleUpRequests: Array<{ ms: number; tookMs: number; status: number }>;
	requestsAtZero: number;
	leftoverNodes: number;
	leftoverVms: number;
	coldCallMs: number;
	coldError: string;
	coldScaleUpRequests: number;
	coldScaleUpStatuses: number[];
}

export function run(ctx: Context): Promise<RunResult> {
	return withApp(
		ctx,
		{ env: { LOAD_SLEEP_MS: String(ACTOR_SLEEP_MS) } },
		(app) => zeroAndBack(ctx, app),
	);
}

async function zeroAndBack(ctx: Context, app: string): Promise<RunResult> {
	const client: any = ctx.apps.client(app);
	const keys = Array.from({ length: ACTORS }, (_, index) => `a${index}`);
	const asked = (fromMs: number, toMs = Number.POSITIVE_INFINITY) =>
		ctx.asked.filter(
			(request) =>
				request.app === app && request.atMs >= fromMs && request.atMs < toMs,
		);
	let logSeq = 0;
	const cycles: Cycle[] = [];
	const problems: string[] = [];

	for (let cycle = 1; cycle <= CYCLES; cycle++) {
		const cycleStarted = Date.now();
		await Promise.all(
			keys.map((key) => client.counter.getOrCreate([key]).increment()),
		);
		const called = Date.now();

		// Each actor's sleep hook prints the time it ran.
		const slept = new Map<string, number>();
		await waitFor(
			"the ten actors to sleep",
			60_000,
			async () => {
				for await (const row of ctx.apps.logs(app, { afterSeq: logSeq })) {
					logSeq = row.seq;
					const hook = /^slept (\S+) (\d+)$/.exec(row.message);
					if (hook && Number(hook[2]) >= called)
						slept.set(hook[1], Number(hook[2]));
				}
				return slept.size === ACTORS;
			},
			500,
		);
		const lastAsleep = Math.max(...slept.values());

		// The node leaves the pool by itself once it has run no actor for
		// its idle exit time. Nothing asks it to.
		const left = await waitFor(
			"the node to leave the pool",
			NODE_IDLE_EXIT_MS + 60_000,
			async () => (await poolNodes(ctx.stack, app)).length === 0 && Date.now(),
			100,
		);
		// The app finds the node's process gone and drops its VM.
		const gone = await waitFor(
			"every VM to go",
			120_000,
			async () => {
				const [status, nodes, vms] = await Promise.all([
					ctx.apps.status(app),
					poolNodes(ctx.stack, app),
					nodeVms(ctx.stack, app),
				]);
				return (
					status.nodes.length === 0 &&
					nodes.length === 0 &&
					vms.length === 0 &&
					Date.now()
				);
			},
			250,
		);

		// The app sits at zero. Nothing should ask anything of it.
		await sleep(QUIET_MS);
		const [status, nodes, vms] = await Promise.all([
			ctx.apps.status(app),
			poolNodes(ctx.stack, app),
			nodeVms(ctx.stack, app),
		]);
		const coldStarted = Date.now();
		const atZero = asked(gone, coldStarted);
		let coldMs = -1;
		let coldError = "";
		try {
			await client.counter.getOrCreate([keys[0]]).increment();
			coldMs = Date.now() - coldStarted;
		} catch (error) {
			coldError = describeError(error);
		}
		const coldAsked = asked(coldStarted);

		cycles.push({
			cycle,
			startActorsMs: called - cycleStarted,
			lastAsleepToNodeLeftMs: left - lastAsleep,
			nodeLeftToVmsGoneMs: gone - left,
			scaleUpRequests: asked(cycleStarted).map((request) => ({
				ms: request.atMs - cycleStarted,
				tookMs: request.answeredMs - request.atMs,
				status: request.status,
			})),
			requestsAtZero: atZero.length,
			leftoverNodes: status.nodes.length + nodes.length,
			leftoverVms: vms.length,
			coldCallMs: coldMs,
			coldError,
			coldScaleUpRequests: coldAsked.length,
			coldScaleUpStatuses: coldAsked.map((request) => request.status),
		});
		// The hook prints its own clock, and the node is looked for every
		// 100 ms, so half a second either way is the same moment.
		if (left - lastAsleep < NODE_IDLE_EXIT_MS - 500)
			problems.push(`cycle ${cycle}: the node left before its idle exit time`);
		if (left - lastAsleep > NODE_IDLE_EXIT_MS + 5000) {
			problems.push(
				`cycle ${cycle}: the node left ${left - lastAsleep} ms after the last sleep`,
			);
		}
		if (gone - left > 35_000)
			problems.push(`cycle ${cycle}: VMs took over 35 s to go`);
		if (coldMs < 0 || coldMs > B_MS + 3000) {
			problems.push(`cycle ${cycle}: cold call ${coldMs} ms ${coldError}`);
		}
		if (status.nodes.length + nodes.length + vms.length > 0) {
			problems.push(`cycle ${cycle}: nodes or VMs left at zero`);
		}
		if (atZero.length > 0)
			problems.push(`cycle ${cycle}: ${atZero.length} requests at zero`);
		if (
			coldAsked.length === 0 ||
			coldAsked.some((request) => request.status !== 200)
		) {
			problems.push(
				`cycle ${cycle}: cold call scale-up requests ${JSON.stringify(coldAsked.map((request) => request.status))}`,
			);
		}
	}

	const of = (pick: (cycle: Cycle) => number) => cycles.map(pick);
	const checks = [
		check(
			"the node does not leave before its idle exit time",
			!problems.some((problem) => problem.includes("before its idle exit")),
			`asleep to node left: ${of((cycle) => cycle.lastAsleepToNodeLeftMs).join(", ")} ms against ${NODE_IDLE_EXIT_MS} ms`,
		),
		check(
			"the node leaves within its idle exit time plus 5 s",
			!problems.some((problem) => problem.includes("after the last sleep")),
			`${of((cycle) => cycle.lastAsleepToNodeLeftMs).join(", ")} ms`,
		),
		check(
			"all VMs gone within 35 s of it",
			!problems.some((problem) => problem.includes("35 s")),
			`${of((cycle) => cycle.nodeLeftToVmsGoneMs).join(", ")} ms`,
		),
		check(
			"every cold call succeeds within B + 3 s",
			!problems.some((problem) => problem.includes("cold call ")),
			`${of((cycle) => cycle.coldCallMs).join(", ")} ms against ${B_MS + 3000} ms`,
		),
		check(
			"every cold call's scale-up request is answered 200",
			!problems.some((problem) => problem.includes("scale-up requests")),
			`requests per cold call: ${of((cycle) => cycle.coldScaleUpRequests).join(", ")}`,
		),
		check(
			"0 leftover agentOS actors and nodes after each cycle",
			!problems.some((problem) => problem.includes("left at zero")),
			`nodes ${of((cycle) => cycle.leftoverNodes).join(", ")}; VMs ${of((cycle) => cycle.leftoverVms).join(", ")}`,
		),
		check(
			"no request while the app sits at zero",
			!problems.some((problem) => problem.includes("requests at zero")),
			`${of((cycle) => cycle.requestsAtZero).join(", ")} in ${QUIET_MS / 1000} s each`,
		),
	];
	return finish(checks, { cycles, problems });
}
