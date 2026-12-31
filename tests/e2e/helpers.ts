import { createHash, createHmac } from "node:crypto";
import { request as httpRequest } from "node:http";
import { Readable } from "node:stream";
import { createClient } from "rivetkit/client";
import { inject } from "vitest";
import { APPS_DOMAIN, type Stack, waitFor } from "./stack.ts";

export { waitFor };

export const stack: Stack = inject("stack");

/** An actor handle or accessor whose actions are not typed. */
export type Loose = any;

/** The actors Services hosts: namespace `default`, pool `services`. */
export const services: Loose = createClient({
	endpoint: stack.endpoint,
	token: stack.token,
	namespace: "default",
	poolName: "services",
	disableMetadataLookup: true,
});

/** A name no earlier run used. */
export function unique(prefix: string): string {
	return `${prefix}-${Date.now().toString(36)}${Math.floor(Math.random() * 1296).toString(36)}`;
}

/** Calls the Engine's API with the admin token. */
export async function engine(
	path: string,
	init: { method?: string; body?: unknown; token?: string } = {},
): Promise<{ status: number; body: any }> {
	const response = await fetch(`${stack.endpoint}${path}`, {
		method: init.method ?? "GET",
		headers: {
			Authorization: `Bearer ${init.token ?? stack.token}`,
			"Content-Type": "application/json",
		},
		body: init.body === undefined ? undefined : JSON.stringify(init.body),
	});
	const text = await response.text();
	let body: unknown = text;
	try {
		body = JSON.parse(text);
	} catch {
		// Not JSON.
	}
	return { status: response.status, body };
}

/** Runs every step even when one fails, so a failed cleanup never hides a test's own error. */
export async function cleanUp(
	...steps: Array<() => Promise<unknown>>
): Promise<void> {
	for (const step of steps) {
		try {
			await step();
		} catch (error) {
			console.warn("cleanup failed:", error);
		}
	}
}

/** A client for the actors of the app in this namespace. */
export function appClient(namespace: string, token = stack.token): Loose {
	return createClient({
		endpoint: stack.endpoint,
		token,
		namespace,
		poolName: "default",
		disableMetadataLookup: true,
	});
}

export type Source = Record<string, string | Uint8Array>;

/** The id Dynamic Apps gives the release these files build. */
export function releaseId(files: Source): string {
	const hash = createHash("sha256");
	const field = (bytes: Uint8Array) => {
		const length = Buffer.alloc(8);
		length.writeBigUInt64BE(BigInt(bytes.length));
		hash.update(length).update(bytes);
	};
	field(Buffer.from("dynamic-apps-builder-2"));
	const paths = Object.keys(files).sort((a, b) =>
		Buffer.compare(Buffer.from(a), Buffer.from(b)),
	);
	for (const path of paths) {
		field(Buffer.from(path));
		field(Buffer.from(files[path]));
	}
	return hash.digest("hex").slice(0, 16);
}

/** A RivetKit app as a person writes one: actors and `registry.start()`. */
export function vanillaApp(extra: Source = {}): Source {
	return {
		"package.json": JSON.stringify({
			name: "e2e-app",
			private: true,
			type: "module",
			dependencies: { rivetkit: "3.1.2" },
		}),
		"src/index.ts": `import { actor, setup } from "rivetkit";

const counter = actor({
	state: { count: 0 },
	actions: {
		increment: (c, by: number = 1): number => {
			c.state.count += by;
			return c.state.count;
		},
	},
});

export const registry = setup({ use: { counter } });
registry.start();
`,
		...extra,
	};
}

/** Starts the build of `files` for `appId` and waits for it to end. */
export async function buildRelease(
	appId: string,
	files: Source,
	timeoutMs = 420_000,
): Promise<{ id: string; release: Loose }> {
	const id = releaseId(files);
	const actor = services["dynamicApps.release"].getOrCreate([appId, id]);
	const started = await actor.build({ files });
	if (started.status !== "building") {
		throw new Error(`the build did not start: ${JSON.stringify(started)}`);
	}
	const release = await waitFor(
		"the build to end",
		timeoutMs,
		async () => {
			const release = await actor.get();
			return release.status !== "building" && release;
		},
		1000,
	);
	return { id, release };
}

/**
 * Where a VM downloads a built release from: its object in the release
 * store's S3 bucket, behind a URL signed the way Services signs one.
 */
export function releaseUrl(digest: string, expiresSeconds = 3600): string {
	const setting = (name: string) =>
		process.env[`DYNAMIC_APPS_TEMP_S3_${name}`] ?? "";
	const url = new URL(
		`${setting("ENDPOINT")}/${setting("BUCKET")}/${digest.replace("sha256:", "")}.aospkg`,
	);
	// 20261207T213000Z
	const time = new Date().toISOString().replace(/[-:]|\.\d{3}/g, "");
	const scope = `${time.slice(0, 8)}/${setting("REGION")}/s3/aws4_request`;
	const query = [
		["X-Amz-Algorithm", "AWS4-HMAC-SHA256"],
		["X-Amz-Credential", `${setting("ACCESS_KEY_ID")}/${scope}`],
		["X-Amz-Date", time],
		["X-Amz-Expires", String(expiresSeconds)],
		["X-Amz-SignedHeaders", "host"],
	]
		.map(([name, value]) => `${name}=${encodeURIComponent(value)}`)
		.join("&");
	const request = `GET\n${url.pathname}\n${query}\nhost:${url.host}\n\nhost\nUNSIGNED-PAYLOAD`;
	const hmac = (key: string | Buffer, data: string) =>
		createHmac("sha256", key).update(data).digest();
	const key = scope
		.split("/")
		.reduce<string | Buffer>(
			(key, part) => hmac(key, part),
			`AWS4${setting("SECRET_ACCESS_KEY")}`,
		);
	const signature = hmac(
		key,
		`AWS4-HMAC-SHA256\n${time}\n${scope}\n${createHash("sha256").update(request).digest("hex")}`,
	).toString("hex");
	return `${url.origin}${url.pathname}?${query}&X-Amz-Signature=${signature}`;
}

/** A VM with the release mounted. Its files are under the returned `root`. */
export function vmWithRelease(
	id: string,
	digest: string,
	config: Record<string, unknown> = {},
): { vm: Loose; root: string } {
	const vm = services.agentOS.getOrCreate([unique("e2e-vm")], {
		createWithInput: {
			config: { software: [{ url: releaseUrl(digest), digest }], ...config },
		},
	});
	return { vm, root: `/opt/agentos/pkgs/dynamic-app/${id}` };
}

/** 64-bit numbers arrive as `bigint`. None of the ones compared here passes 2^53. */
export function plain<T = any>(value: unknown): T {
	if (typeof value === "bigint") return Number(value) as T;
	if (Array.isArray(value)) return value.map((item) => plain(item)) as T;
	if (value !== null && typeof value === "object") {
		return Object.fromEntries(
			Object.entries(value).map(([key, item]) => [key, plain(item)]),
		) as T;
	}
	return value as T;
}

/**
 * The app the tests deploy: one actor with state, an event and a sleep hook,
 * and an HTTP server. Written as a person writes a RivetKit app.
 */
export function testApp(version = "v1"): Source {
	return {
		"package.json": JSON.stringify({
			name: "e2e-app",
			private: true,
			type: "module",
			dependencies: { rivetkit: "3.1.2" },
		}),
		"src/index.ts": `import { randomUUID } from "node:crypto";
import { actor, setup } from "rivetkit";

const VERSION = "__VERSION__";
// One per process, so a test can tell two nodes apart.
const PROCESS = randomUUID();

if (VERSION === "stubborn") {
	// Stays up whatever asks it to stop.
	process.on("SIGTERM", () => console.log("ignoring SIGTERM"));
	process.exit = (() => {}) as never;
}

const counter = actor({
	state: { count: 0, slept: 0 },
	options: { sleepTimeout: 10_000 },
	onSleep: (c) => {
		c.state.slept += 1;
		console.log("sleep hook ran for " + JSON.stringify(c.key));
	},
	actions: {
		increment: (c, by: number = 1): number => {
			c.state.count += by;
			c.broadcast("count", c.state.count);
			return c.state.count;
		},
		info: (c) => ({
			count: c.state.count,
			slept: c.state.slept,
			version: VERSION,
			node: process.env.RIVET_ENVOY_KEY,
		}),
	},
});

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

export const registry = setup({
	use: { counter },
	async fetch(request, ctx) {
		const url = new URL(request.url);
		const ms = Number(url.searchParams.get("ms"));
		switch (url.pathname) {
			case "/sse": {
				const encoder = new TextEncoder();
				const body = new ReadableStream<Uint8Array>({
					async start(controller) {
						for (let sent = 0; sent < 5; sent++) {
							if (sent > 0) await sleep(400);
							controller.enqueue(encoder.encode("data: " + sent + "\\n\\n"));
						}
						controller.close();
					},
				});
				return new Response(body, {
					headers: { "content-type": "text/event-stream" },
				});
			}
			case "/count": {
				const key = url.searchParams.get("key") ?? "http";
				const counter = url.searchParams.has("existing")
					? ctx.client.counter.get([key])
					: ctx.client.counter.getOrCreate([key]);
				return Response.json({ count: await counter.increment(1) });
			}
			case "/echo":
				return Response.json(
					{
						method: request.method,
						url: url.pathname + url.search,
						headers: Object.fromEntries(request.headers),
						body: await request.text(),
						env: process.env.LOG_LEVEL ?? null,
					},
					{ status: 201, headers: { "x-app-version": VERSION } },
				);
			case "/upload": {
				let bytes = 0;
				for await (const chunk of request.body ?? []) bytes += chunk.byteLength;
				return Response.json({ bytes });
			}
			case "/slow":
				await sleep(ms);
				return Response.json({ process: PROCESS });
			case "/later":
				ctx.waitUntil(
					sleep(ms).then(() => console.log("finished later on " + PROCESS)),
				);
				return new Response("accepted", { status: 202 });
			case "/node":
				return Response.json({
					process: PROCESS,
					version: VERSION,
					node: process.env.RIVET_ENVOY_KEY,
				});
			default:
				return new Response("hello from " + VERSION);
		}
	},
});
registry.start();
`.replace("__VERSION__", version),
	};
}

/** The app whose release actors hold the test app, built once for a run. */
export const SEED_APP = "e2e-seed";

/**
 * Builds the test app once for the whole run and returns its release id.
 * Tests take the release by promotion, which needs no build.
 */
export function seed(version = "v1"): Promise<string> {
	return seedFiles(testApp(version));
}

/** Builds these files once for the whole run and returns their release id. */
export async function seedFiles(files: Source): Promise<string> {
	const id = releaseId(files);
	const actor = services["dynamicApps.release"].getOrCreate([SEED_APP, id]);
	const deadline = Date.now() + 480_000;
	let asked = false;
	for (;;) {
		const release = await actor.get();
		if (release.status === "built") return id;
		if (release.status === "queued") await actor.build({ files });
		if (release.status === "failed") {
			// One more try: a build fails when the machine is too busy to
			// boot its VM in time.
			if (asked) {
				throw new Error(`the test app did not build: ${release.message}`);
			}
			asked = true;
			await actor.build({ files });
		}
		if (Date.now() > deadline) throw new Error("the test app did not build");
		await new Promise((resolve) => setTimeout(resolve, 1000));
	}
}

export interface TestApp {
	id: string;
	/** The app's `dynamicApps.app` actor. */
	app: Loose;
	namespace: string;
	/** The id of the release that serves. */
	release: string;
}

/** Makes an app whose active release is the test app. */
export async function createApp(
	config: Record<string, unknown> = {},
	version = "v1",
): Promise<TestApp> {
	const id = unique("e2e");
	const app = services["dynamicApps.app"].getOrCreate([id]);
	await app.create(config);
	const release = await seed(version);
	const deployed = await app.deploy({ from: { app: SEED_APP, release } });
	if (deployed.status !== "active") {
		throw new Error(
			`the release is not active: ${JSON.stringify(plain(deployed))}`,
		);
	}
	return { id, app, namespace: `dynamic-app-${id}`, release };
}

/**
 * Waits until what actors answered is also saved. RivetKit saves an actor's
 * state up to a second after it changed, and a preview copies what is saved.
 */
export function stateSaved(): Promise<void> {
	return new Promise((resolve) => setTimeout(resolve, 2000));
}

/** The app's public URL, which the tests reach without DNS. */
export function appUrl(id: string): string {
	return `http://${id}.${APPS_DOMAIN}:${stack.port}`;
}

/**
 * Sends an HTTP request to the app as anyone may: no token, and the app named
 * only by its hostname. `fetch` cannot set `Host`, so this connects by hand.
 */
export function fetchApp(
	id: string,
	path: string,
	init: {
		method?: string;
		headers?: Record<string, string>;
		body?: string;
	} = {},
): Promise<Response> {
	return new Promise((resolve, reject) => {
		const request = httpRequest(
			{
				host: "127.0.0.1",
				port: stack.port,
				path,
				method: init.method ?? "GET",
				headers: { ...init.headers, host: new URL(appUrl(id)).host },
				agent: false,
			},
			(message) => {
				const headers = new Headers();
				for (const [name, values] of Object.entries(message.headersDistinct)) {
					for (const value of values ?? []) headers.append(name, value);
				}
				resolve(
					new Response(Readable.toWeb(message) as ReadableStream, {
						status: message.statusCode,
						headers,
					}),
				);
			},
		);
		request.on("error", reject);
		request.end(init.body);
	});
}

/** The nodes the Engine lists for the app's pool. */
export async function poolNodes(namespace: string): Promise<any[]> {
	const { body } = await engine(`/pools/default/nodes?namespace=${namespace}`);
	return body.nodes ?? [];
}

/** The keys of the `agentOS` actors that are the VMs of the app's nodes. */
export async function nodeVms(appId: string): Promise<string[]> {
	const keys: string[] = [];
	let cursor: string | undefined;
	do {
		const query = new URLSearchParams({
			namespace: "default",
			name: "agentOS",
		});
		if (cursor) query.set("cursor", cursor);
		const { body } = await engine(`/actors?${query}`);
		for (const actor of body.actors ?? []) {
			const key = String(actor.key ?? "");
			if (
				key.startsWith(`dynamic-apps/${appId}/`) &&
				actor.destroy_ts == null
			) {
				keys.push(key);
			}
		}
		cursor = body.pagination?.cursor ?? undefined;
	} while (cursor);
	return keys;
}

/** The app's status, with plain numbers. */
export async function appStatus(app: Loose): Promise<any> {
	return plain(await app.status());
}
