// Runs one load test: `pnpm load <name> [runs]`. Starts its own Engine and
// Services (the binaries the e2e tests name), runs the test the given number
// of times (three by default) and writes results/<name>-<time>.json.
import { mkdirSync, writeFileSync } from "node:fs";
import { loadavg } from "node:os";
import { join } from "node:path";
import {
	nodeVms,
	type RunResult,
	round,
	scrape,
	startStack,
	usage,
	writeResults,
} from "./lib.ts";
import * as lt1 from "./lt1.ts";
import * as lt2 from "./lt2.ts";
import * as lt3 from "./lt3.ts";
import * as lt4 from "./lt4.ts";
import * as lt5 from "./lt5.ts";
import * as lt6 from "./lt6.ts";

const TESTS: Record<
	string,
	{
		servicesEnv?: Record<string, string>;
		run: (ctx: any) => Promise<RunResult>;
	}
> = {
	// 200 creations into a cold app, which all land on its one node.
	lt1: { run: (ctx) => lt1.run(ctx, 200) },
	// 300 creations: more than the eight nodes of 32 of the multi-node design held.
	"lt1-300": { run: (ctx) => lt1.run(ctx, 300) },
	lt2: { run: (ctx) => lt2.run(ctx) },
	"lt3-stateless": { run: (ctx) => lt3.run(ctx, "stateless") },
	"lt3-node": { run: (ctx) => lt3.run(ctx, "node") },
	lt4: { servicesEnv: lt4.SERVICES_ENV, run: (ctx) => lt4.run(ctx) },
	// How many awake actors one node runs before it slows down or fails.
	lt5: { run: (ctx) => lt5.run(ctx) },
	// A ramp of awake actors past what one node runs, onto more nodes.
	lt6: { run: (ctx) => lt6.run(ctx) },
};

const [name, runsArg] = process.argv.slice(2);
const test = TESTS[name];
if (!test) {
	console.error(`usage: pnpm load <${Object.keys(TESTS).join("|")}> [runs]`);
	process.exit(2);
}
const runs = Number(runsArg ?? 3);
const stamp = new Date().toISOString().replace(/[-:]/g, "").slice(0, 15);

// The stack's logs and the Engine's metrics after each run are kept beside
// the results, as evidence for a failure.
const logs = join(import.meta.dirname, "results", `${name}-${stamp}-logs`);
mkdirSync(logs, { recursive: true });

const { ctx, stop } = await startStack({ servicesEnv: test.servicesEnv });
const results: RunResult[] = [];
let failure: unknown;
try {
	for (let run = 1; run <= runs; run++) {
		console.log(`${name}: run ${run} of ${runs}`);
		// The machine's one-minute load average, since a busy machine slows
		// every boot.
		const loadBefore = loadavg()[0];
		// What earlier runs left in the Services process: a live sidecar keeps
		// its downloaded software, so the next boot is faster.
		const before = {
			nodeVmsLeftByEarlierRuns: (await nodeVms(ctx.stack)).length,
			sidecarMb: usage(ctx.stack).sidecarMb,
		};
		const result = await test.run(ctx);
		result.numbers.before = before;
		result.numbers.loadAverage = [round(loadBefore, 1), round(loadavg()[0], 1)];
		results.push(result);
		writeFileSync(
			join(logs, `engine-metrics-run${run}.prom`),
			await scrape(ctx.stack).catch((error) => String(error)),
		);
		for (const check of result.checks) {
			console.log(
				`  ${check.pass ? "pass" : "FAIL"}  ${check.name}: ${check.detail}`,
			);
		}
	}
} catch (error) {
	failure = error;
	console.error(`${name}: run ${results.length + 1} did not finish:`, error);
} finally {
	const path = writeResults(name, stamp, ctx, results);
	stop(logs);
	console.log(`${name}: ${path}`);
}
const passed = !failure && results.every((result) => result.pass);
console.log(`${name}: ${passed ? "pass" : "FAIL"}`);
process.exit(passed ? 0 : 1);
