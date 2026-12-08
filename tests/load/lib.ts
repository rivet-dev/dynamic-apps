// What the load tests share: the stack under test, the proxy that records the
// Engine's scale-up requests, and the measurements.
import {
	copyFileSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import {
	createDynamicApps,
	type DynamicApps,
} from "../../packages/dynamic-apps/src/index.ts";
import {
	describeStack,
	killStack,
	readLog,
	type Stack,
	servicesPid,
	startEngine,
	startServices,
	waitFor,
} from "../e2e/stack.ts";
import { serveTarballs } from "../e2e/tarballs.ts";
import { loadApp } from "./app.ts";

export { readLog, sleep, waitFor };

/**
 * The spike's quiet values (SP3 and SP5): the node boot time B and the warm
 * first-byte time W. Thresholds use the upper value of each range.
 */
/**
 * Extra environment for Services, as a JSON object in
 * DYNAMIC_APPS_LOAD_SERVICES_ENV. A run that sets it is a variant, and its
 * results say so.
 */
const SERVICES_ENV: Record<string, string> = JSON.parse(
	process.env.DYNAMIC_APPS_LOAD_SERVICES_ENV ?? "{}",
);

export const B_MS = 708;
export const W_MS = 22;
export const SPIKE = { bMs: [515, 708], wMs: [17, 22] };

/**
 * One scale-up request the Engine sent: for an actor that found no node or,
 * with `reason` `load`, from a node that reached the pool's actor hint.
 */
export interface Asked {
	atMs: number;
	/** When Services answered: once the node has connected, or at once for a load request. */
	answeredMs: number;
	app: string;
	/** What Services answered. */
	status: number;
	/** `load` for a load request. A request for an actor with no node has none. */
	reason?: string;
	/** A load request's node, and how many actors it held. */
	node?: string;
	actorCount?: number;
}

export interface Context {
	stack: Stack;
	apps: DynamicApps;
	/** Every scale-up request since the stack started. */
	asked: Asked[];
	/** The app whose built release the tests' apps take by promotion. */
	seed: { app: string; release: string };
	/** How the stack was built and run, for the results file. */
	environment: Record<string, unknown>;
}

export interface Check {
	name: string;
	pass: boolean;
	detail: string;
}

export interface RunResult {
	pass: boolean;
	checks: Check[];
	numbers: Record<string, unknown>;
}

export function check(name: string, pass: boolean, detail: string): Check {
	return { name, pass, detail };
}

export function finish(
	checks: Check[],
	numbers: Record<string, unknown>,
): RunResult {
	return { pass: checks.every((check) => check.pass), checks, numbers };
}

/** A name no earlier run used. */
export function unique(prefix: string): string {
	return `${prefix}-${Date.now().toString(36)}${Math.floor(Math.random() * 1296).toString(36)}`;
}

/** The value at `p` percent of the sorted samples, by nearest rank. */
export function percentile(samples: number[], p: number): number {
	if (samples.length === 0) return Number.NaN;
	const sorted = [...samples].sort((a, b) => a - b);
	const rank = Math.ceil((p / 100) * sorted.length);
	return sorted[Math.min(sorted.length, Math.max(1, rank)) - 1];
}

export function round(value: number, digits = 1): number {
	const scale = 10 ** digits;
	return Math.round(value * scale) / scale;
}

/** The latencies of a set of calls, and how many failed with each error. */
export interface Timed {
	count: number;
	errors: Record<string, number>;
	p50Ms: number;
	p95Ms: number;
	p99Ms: number;
	maxMs: number;
}

export function timed(samples: number[], errors: string[]): Timed {
	const counted: Record<string, number> = {};
	for (const error of errors) counted[error] = (counted[error] ?? 0) + 1;
	return {
		count: samples.length,
		errors: counted,
		p50Ms: round(percentile(samples, 50)),
		p95Ms: round(percentile(samples, 95)),
		p99Ms: round(percentile(samples, 99)),
		maxMs: round(samples.reduce((most, ms) => Math.max(most, ms), 0)),
	};
}

/** Runs `task` on every item, at most `atOnce` at a time. */
export async function each<T>(
	items: T[],
	atOnce: number,
	task: (item: T) => Promise<void>,
): Promise<void> {
	let next = 0;
	await Promise.all(
		Array.from({ length: Math.min(atOnce, items.length) }, async () => {
			while (next < items.length) await task(items[next++]);
		}),
	);
}

/**
 * Records every request for the Engine's scale-up route and passes it on to
 * Services. Every pool's `scale_up` URL points here.
 */
async function startProxy(
	port: number,
	target: string,
	asked: Asked[],
): Promise<{ url: string; close: () => void }> {
	const server = createServer(async (request, response) => {
		const atMs = Date.now();
		const chunks: Buffer[] = [];
		for await (const chunk of request) chunks.push(chunk);
		const body = Buffer.concat(chunks);
		let status = 502;
		let answer = Buffer.alloc(0);
		try {
			const forwarded = await fetch(`${target}${request.url}`, {
				method: request.method,
				headers: {
					"content-type": request.headers["content-type"] ?? "application/json",
				},
				body: body.length > 0 ? body : undefined,
			});
			status = forwarded.status;
			answer = Buffer.from(await forwarded.arrayBuffer());
		} catch (error) {
			console.warn("the proxy could not reach Services:", error);
			answer = Buffer.from(String(error));
		}
		const app = /\/apps\/([^/]+)\/scale-up/.exec(request.url ?? "");
		if (app) {
			let sent: Record<string, unknown> = {};
			try {
				sent = JSON.parse(body.toString());
			} catch {
				// Not JSON: the proxy passes it on as it is.
			}
			asked.push({
				atMs,
				answeredMs: Date.now(),
				app: app[1],
				status,
				reason: typeof sent.reason === "string" ? sent.reason : undefined,
				node: typeof sent.node === "string" ? sent.node : undefined,
				actorCount:
					typeof sent.actor_count === "number" ? sent.actor_count : undefined,
			});
		}
		response.writeHead(status).end(answer);
	});
	await new Promise<void>((resolve, reject) => {
		server.once("error", reject);
		server.listen(port, "127.0.0.1", resolve);
	});
	return {
		url: `http://127.0.0.1:${port}`,
		close: () => {
			server.close();
			server.closeAllConnections();
		},
	};
}

/** Calls the Engine's API with the admin token. */
export async function engine(
	stack: Stack,
	path: string,
): Promise<{ status: number; body: any }> {
	const response = await fetch(`${stack.endpoint}${path}`, {
		headers: { Authorization: `Bearer ${stack.token}` },
	});
	const text = await response.text();
	try {
		return { status: response.status, body: JSON.parse(text) };
	} catch {
		return { status: response.status, body: text };
	}
}

/** The keys of the nodes the Engine lists for the app's pool. */
export async function poolNodes(stack: Stack, app: string): Promise<string[]> {
	const { body } = await engine(
		stack,
		`/pools/default/nodes?namespace=dynamic-app-${app}`,
	);
	return (body.nodes ?? []).map((node: { key: string }) => node.key);
}

/** The keys of the `agentOS` actors that are VMs of this app's nodes. */
export async function nodeVms(stack: Stack, app = ""): Promise<string[]> {
	const keys: string[] = [];
	let cursor: string | undefined;
	do {
		const query = new URLSearchParams({
			namespace: "default",
			name: "agentOS",
		});
		if (cursor) query.set("cursor", cursor);
		const { body } = await engine(stack, `/actors?${query}`);
		for (const actor of body.actors ?? []) {
			const key = String(actor.key ?? "");
			// With no app named, the node VMs of every app.
			const prefix = app ? `dynamic-apps/${app}/` : "dynamic-apps/";
			if (key.startsWith(prefix) && actor.destroy_ts == null) {
				keys.push(key);
			}
		}
		cursor = body.pagination?.cursor ?? undefined;
	} while (cursor);
	return keys;
}

/** The actors of the app's own namespace, as the Engine lists them. */
export async function appActors(stack: Stack, app: string): Promise<any[]> {
	const actors: any[] = [];
	let cursor: string | undefined;
	do {
		const query = new URLSearchParams({
			namespace: `dynamic-app-${app}`,
			name: "counter",
			limit: "100",
		});
		if (cursor) query.set("cursor", cursor);
		const { body } = await engine(stack, `/actors?${query}`);
		actors.push(...(body.actors ?? []));
		cursor = body.pagination?.cursor ?? undefined;
	} while (cursor);
	return actors;
}

/** The Engine's Prometheus text. */
export async function scrape(stack: Stack): Promise<string> {
	const response = await fetch(`http://127.0.0.1:${stack.port + 10}/metrics`);
	return response.text();
}

/** The sum of a metric's series whose labels pass `match`. */
export function metric(
	text: string,
	name: string,
	match: (labels: string) => boolean = () => true,
): number {
	let total = 0;
	for (const line of text.split("\n")) {
		if (!line.startsWith(name)) continue;
		const rest = line.slice(name.length);
		if (rest[0] !== "{" && rest[0] !== " ") continue;
		const labels = rest[0] === "{" ? rest.slice(0, rest.indexOf("}") + 1) : "";
		if (!match(labels)) continue;
		total += Number(line.slice(line.lastIndexOf(" ") + 1));
	}
	return total;
}

function childrenOf(pid: number): number[] {
	const children: number[] = [];
	for (const entry of readdirSync("/proc")) {
		if (!/^\d+$/.test(entry)) continue;
		try {
			const stat = readFileSync(`/proc/${entry}/stat`, "utf8");
			const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
			if (Number(fields[1]) === pid) children.push(Number(entry));
		} catch {
			// It exited during the scan.
		}
	}
	return children;
}

/** What `/proc` says about a process, or nothing when it has just exited. */
function procFile(pid: number, name: string): string {
	try {
		return readFileSync(`/proc/${pid}/${name}`, "utf8");
	} catch {
		// The sidecar ends with its last VM, between the scan and this read.
		return "";
	}
}

function residentMb(pid: number): number {
	const status = procFile(pid, "status");
	return Number(/VmRSS:\s+(\d+) kB/.exec(status)?.[1] ?? 0) / 1024;
}

function cpuSeconds(pid: number): number {
	const stat = procFile(pid, "stat");
	if (!stat) return 0;
	const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
	// utime and stime, in ticks of 10 ms.
	return (Number(fields[11]) + Number(fields[12])) / 100;
}

export interface Usage {
	atMs: number;
	/** Resident memory of the Services process and of its one sidecar, which hosts every VM. */
	servicesMb: number;
	sidecarMb: number;
	totalMb: number;
	/** CPU time used so far by both. */
	cpuSeconds: number;
}

/** Memory and CPU of Services and the sidecar it runs VMs in. */
export function usage(stack: Stack): Usage {
	const pid = servicesPid(stack);
	const sidecars = childrenOf(pid);
	const servicesMb = residentMb(pid);
	const sidecarMb = sidecars.reduce((sum, child) => sum + residentMb(child), 0);
	return {
		atMs: Date.now(),
		servicesMb: round(servicesMb),
		sidecarMb: round(sidecarMb),
		totalMb: round(servicesMb + sidecarMb),
		cpuSeconds: round(
			[pid, ...sidecars].reduce((sum, each) => sum + cpuSeconds(each), 0),
			2,
		),
	};
}

/** Sends an HTTP request to the app through `apps.fetch`. */
export function fetchApp(
	ctx: Context,
	app: string,
	path: string,
): Promise<Response> {
	return ctx.apps.fetch(app, new Request(`http://app${path}`));
}

/** Makes an app whose active release is the load app, with no build. */
export async function createApp(
	ctx: Context,
	config: Record<string, unknown> = {},
): Promise<string> {
	const id = unique("lt");
	await ctx.apps.create(id, config);
	const release = await ctx.apps.deploy(id, { from: ctx.seed });
	if (release.status !== "active") {
		throw new Error(`the release is not active: ${JSON.stringify(release)}`);
	}
	return id;
}

/** Deletes the app and waits until none of its VMs is left. Returns how that went. */
export async function deleteApp(ctx: Context, app: string): Promise<string> {
	const started = Date.now();
	try {
		await ctx.apps.delete(app);
		await waitFor(
			"the app's VMs to go",
			90_000,
			async () => (await nodeVms(ctx.stack, app)).length === 0,
			1000,
		);
		return `deleted in ${Date.now() - started} ms`;
	} catch (error) {
		const left = await nodeVms(ctx.stack, app).catch(() => []);
		return `delete failed after ${Date.now() - started} ms: ${describeError(error)}; ${left.length} VMs left`;
	}
}

/** Runs `body` against a new app and deletes the app after it. */
export async function withApp(
	ctx: Context,
	config: Record<string, unknown>,
	body: (app: string) => Promise<RunResult>,
): Promise<RunResult> {
	const app = await createApp(ctx, config);
	let result: RunResult | undefined;
	try {
		result = await body(app);
		return result;
	} finally {
		const cleanup = await deleteApp(ctx, app);
		if (result) result.numbers.cleanup = cleanup;
		else console.warn(`${app}: ${cleanup}`);
	}
}

/** What an error from a client call says, in a form to count. */
export function describeError(error: unknown): string {
	const any = error as { group?: string; code?: string; message?: string };
	if (any?.group && any?.code) return `${any.group}.${any.code}`;
	return String(any?.message ?? error).slice(0, 200);
}

export interface StackOptions {
	/** Extra environment for the Engine. */
	engineEnv?: Record<string, string>;
	/** Extra environment for Services. */
	servicesEnv?: Record<string, string>;
	/** The app the tests' apps take by promotion. The load app by default. */
	source?: Record<string, string>;
}

/**
 * Starts an Engine, a Services process and the recording proxy, and builds
 * the load app once. The binaries are the ones the e2e tests name.
 */
export async function startStack(
	options: StackOptions = {},
): Promise<{ ctx: Context; stop: (logs: string) => void }> {
	// Its own ports, so a run beside the e2e tests does not meet them.
	process.env.DYNAMIC_APPS_E2E_PORT ??= "28420";
	const dir = realpathSync(mkdtempSync(join(tmpdir(), "dynamic-apps-load-")));
	const stack = describeStack(dir);
	killStack(stack.port);
	const asked: Asked[] = [];
	const closers: Array<() => void> = [];
	const stop = (logs: string) => {
		killStack(stack.port);
		for (const close of closers) close();
		mkdirSync(logs, { recursive: true });
		for (const name of ["engine.log", "services.log"]) {
			try {
				copyFileSync(join(dir, name), join(logs, name));
			} catch {
				// The process never started.
			}
		}
		if (process.env.DYNAMIC_APPS_E2E_KEEP !== "1") {
			rmSync(dir, { recursive: true, force: true });
		}
	};
	try {
		const tarballs = await serveTarballs(join(dir, "tarballs"), stack.port + 3);
		closers.push(tarballs.close);
		stack.npmOverrides = tarballs.overrides;
		Object.assign(process.env, options.engineEnv ?? {});
		await startEngine(stack);
		const proxy = await startProxy(stack.port + 4, stack.servicesUrl, asked);
		closers.push(proxy.close);
		const servicesEnv = { ...options.servicesEnv, ...SERVICES_ENV };
		await startServices(stack, {
			DYNAMIC_APPS_SERVICES_URL: proxy.url,
			...servicesEnv,
		});
		const apps = createDynamicApps({
			endpoint: stack.endpoint,
			token: stack.token,
			servicesEndpoint: stack.servicesUrl,
		});
		const ctx: Context = {
			stack,
			apps,
			asked,
			seed: { app: "", release: "" },
			environment: {
				engineBinary: process.env.DYNAMIC_APPS_E2E_ENGINE_BINARY,
				servicesBinary: process.env.DYNAMIC_APPS_E2E_SERVICES_BINARY,
				build: process.env.DYNAMIC_APPS_LOAD_BUILD ?? "not stated",
				engineEnv: options.engineEnv ?? {},
				servicesEnv,
				spike: SPIKE,
			},
		};
		const started = Date.now();
		ctx.seed = await seed(ctx, options.source ?? loadApp());
		ctx.environment.seedBuildMs = Date.now() - started;
		return { ctx, stop };
	} catch (error) {
		stop(join(import.meta.dirname, "results", "failed-start"));
		throw error;
	}
}

/** Builds `source` as a new app once. A build fails when the machine is too busy, so it gets a second try. */
export async function seed(
	ctx: Context,
	source: Record<string, string>,
): Promise<{ app: string; release: string }> {
	let last: unknown;
	for (let attempt = 0; attempt < 2; attempt++) {
		const app = unique("lt-seed");
		try {
			await ctx.apps.create(app);
			const release = await ctx.apps.deploy(app, { source });
			return { app, release: release.id };
		} catch (error) {
			last = error;
			console.warn("the load app did not build:", error);
		}
	}
	throw last;
}

/** Writes one test's runs to `results/<name>-<time>.json` and returns the path. */
export function writeResults(
	name: string,
	stamp: string,
	ctx: Context,
	runs: RunResult[],
): string {
	const dir = join(import.meta.dirname, "results");
	mkdirSync(dir, { recursive: true });
	const path = join(dir, `${name}-${stamp}.json`);
	writeFileSync(
		path,
		`${JSON.stringify(
			{
				test: name,
				at: new Date().toISOString(),
				pass: runs.length > 0 && runs.every((run) => run.pass),
				environment: ctx.environment,
				runs,
			},
			null,
			"\t",
		)}\n`,
	);
	return path;
}
