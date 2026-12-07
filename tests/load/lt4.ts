// LT4: scale to zero and back, five times. The Engine runs with a scale-down
// delay of 10 s. Each cycle starts 10 actors, lets them sleep, waits for the
// app to have no node, then calls one actor.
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

export const SCALE_DOWN_DELAY_MS = 10_000;
/** The Engine setting the test needs. */
export const ENGINE_ENV = {
	RIVET__PEGBOARD__DESIRED_NODES_SCALE_DOWN_DELAY: String(SCALE_DOWN_DELAY_MS),
};
const CYCLES = 5;
const ACTORS = 10;
const ACTOR_SLEEP_MS = 5000;
/** How long the app is watched at zero for a request that should not come. */
const QUIET_MS = 2 * SCALE_DOWN_DELAY_MS;

interface Cycle {
	cycle: number;
	startActorsMs: number;
	lastAsleepToZeroRequestMs: number;
	zeroRequestToVmsGoneMs: number;
	/** Every request for zero until the nodes were gone, in ms after the last sleep. */
	zeroRequests: number[];
	drainNamed: number;
	requests: Array<{ ms: number; desiredNodes: number; status: number }>;
	requestsAtZero: number;
	leftoverNodes: number;
	leftoverVms: number;
	coldCallMs: number;
	coldError: string;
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

		// The Engine asks for zero once nothing has run for the delay.
		const zero = await waitFor(
			"the request for zero nodes",
			SCALE_DOWN_DELAY_MS + 60_000,
			() => asked(lastAsleep).find((request) => request.desiredNodes === 0),
			100,
		);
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

		// The pool sits at zero. Nothing should ask anything of it.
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

		// Requests for zero between the last sleep and the nodes going.
		const zeros = asked(lastAsleep, gone).filter(
			(request) => request.desiredNodes === 0,
		);
		const early = asked(called, lastAsleep + SCALE_DOWN_DELAY_MS).filter(
			(request) => request.desiredNodes === 0,
		);
		const inWindow = zeros.filter(
			(request) => request.atMs <= lastAsleep + SCALE_DOWN_DELAY_MS + 5000,
		);
		cycles.push({
			cycle,
			startActorsMs: called - cycleStarted,
			lastAsleepToZeroRequestMs: zero.atMs - lastAsleep,
			zeroRequestToVmsGoneMs: gone - zero.atMs,
			zeroRequests: zeros.map((request) => request.atMs - lastAsleep),
			drainNamed: zero.drain.length,
			requests: asked(cycleStarted, coldStarted).map((request) => ({
				ms: request.atMs - cycleStarted,
				desiredNodes: request.desiredNodes,
				status: request.status,
			})),
			requestsAtZero: atZero.length,
			leftoverNodes: status.nodes.length + nodes.length,
			leftoverVms: vms.length,
			coldCallMs: coldMs,
			coldError,
		});
		if (early.length > 0)
			problems.push(`cycle ${cycle}: a 0 request before the delay ended`);
		if (inWindow.length !== 1) {
			problems.push(
				`cycle ${cycle}: ${inWindow.length} 0 requests within the delay plus 5 s`,
			);
		}
		if (gone - zero.atMs > 35_000)
			problems.push(`cycle ${cycle}: VMs took over 35 s to go`);
		if (coldMs < 0 || coldMs > B_MS + 3000) {
			problems.push(`cycle ${cycle}: cold call ${coldMs} ms ${coldError}`);
		}
		if (status.nodes.length + nodes.length + vms.length > 0) {
			problems.push(`cycle ${cycle}: nodes or VMs left at zero`);
		}
		if (atZero.length > 0)
			problems.push(`cycle ${cycle}: ${atZero.length} requests at zero`);
	}

	const of = (pick: (cycle: Cycle) => number) => cycles.map(pick);
	const checks = [
		check(
			"no 0 request before the delay ends",
			!problems.some((problem) => problem.includes("before the delay")),
			`asleep to 0 request: ${of((cycle) => cycle.lastAsleepToZeroRequestMs).join(", ")} ms`,
		),
		check(
			"exactly one 0 request within the delay plus 5 s",
			!problems.some((problem) => problem.includes("within the delay")),
			`0 requests after the last sleep, ms: ${cycles.map((cycle) => `[${cycle.zeroRequests.join(", ")}]`).join(" ")}`,
		),
		check(
			"all VMs gone within 35 s of it",
			!problems.some((problem) => problem.includes("35 s")),
			`${of((cycle) => cycle.zeroRequestToVmsGoneMs).join(", ")} ms`,
		),
		check(
			"every cold call succeeds within B + 3 s",
			!problems.some((problem) => problem.includes("cold call")),
			`${of((cycle) => cycle.coldCallMs).join(", ")} ms against ${B_MS + 3000} ms`,
		),
		check(
			"0 leftover agentOS actors and nodes after each cycle",
			!problems.some((problem) => problem.includes("left at zero")),
			`nodes ${of((cycle) => cycle.leftoverNodes).join(", ")}; VMs ${of((cycle) => cycle.leftoverVms).join(", ")}`,
		),
		check(
			"no request while the pool sits at zero",
			!problems.some((problem) => problem.includes("requests at zero")),
			`${of((cycle) => cycle.requestsAtZero).join(", ")} in ${QUIET_MS / 1000} s each`,
		),
	];
	return finish(checks, { cycles, problems });
}
