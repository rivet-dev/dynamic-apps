import { createClient } from "rivetkit/client";

const APP_ACTOR = "dynamicApps.app";
const LOGS_ACTOR = "dynamicApps.logs";
/** The pool Rivet Services runs its actors in. */
const SERVICES_POOL = "services";
/** The pool an app's own actors run in. */
const APP_POOL = "default";

export interface DynamicAppsOptions {
	/** The Rivet Engine, such as `https://api.rivet.dev`. */
	endpoint: string;
	/** A token for the namespace Rivet Services runs in. Keep it on the server. */
	token: string;
	/** The namespace Rivet Services runs in. Default `default`. */
	namespace?: string;
}

export type Network = "allow" | "deny";

export interface AppConfig {
	/** Plain values every process of the app gets. They can be read back. */
	env: Record<string, string>;
	vm: { memoryMb: number; network: Network };
}

/** Any part of an app's config. What is left out keeps its value. */
export interface AppConfigInput {
	env?: Record<string, string>;
	vm?: Partial<AppConfig["vm"]>;
}

export interface CreateInput extends AppConfigInput {
	/**
	 * Experimental. Makes the app a preview: it starts with a copy of the
	 * actors and data of another app, or of a namespace Rivet Services is set
	 * up to allow. What the preview writes never reaches the original. From an
	 * app it also takes the `vm` settings, and not `env`. A preview deletes
	 * itself a week after its last deploy.
	 */
	experimentalForkFrom?:
		| { app: string }
		| {
				namespace: string;
				/** The pool the namespace's actors use. Default `default`. */
				pool?: string;
		  };
}

export interface App {
	id: string;
	config: AppConfig;
	/** The release that serves the app, once one has been built. */
	activeRelease: string | null;
	/** Rises each time the app's node is replaced. */
	generation: number;
	createdAt: number;
	/**
	 * Where the app answers HTTP, for anyone. `null` when Rivet Services has
	 * no domain for apps.
	 */
	url: string | null;
	/** The namespace and the pool of the app's actors. */
	namespace: string;
	pool: string;
	/** Experimental. Set for a preview. */
	experimentalPreview?: {
		/** The namespace the preview was forked from. */
		forkedFrom: string;
		expiresAt: number;
	};
}

export interface Release {
	id: string;
	/** `active` is the built release that serves the app. */
	status: "building" | "built" | "active" | "failed";
	sizeBytes?: number;
	/** Why the build failed. */
	error?: { code: string; message: string };
	createdAt: number;
}

/** An app's files by path, or a built release of another app to reuse. */
export type DeployInput =
	| { source: Record<string, string | Uint8Array> }
	| { from: { app: string; release: string } };

export interface ActorTokenInput {
	actor: { name: string; key: string[] };
	/** Default 900, at most 86,400. */
	ttlSeconds?: number;
}

export interface ActorToken {
	token: string;
	actorId: string;
	/** The app's namespace, which a client needs with the token. */
	namespace: string;
	expiresAt: number;
}

export interface AppStatus {
	/** `empty` has no release, `idle` no node, `starting` a node not ready yet. */
	state: "empty" | "idle" | "starting" | "running";
	activeRelease: string | null;
	generation: number;
	/** The app's node. Two while a new node replaces the old one. */
	nodes: Array<{
		id: string;
		state: "booting" | "ready" | "draining";
		release: string;
		ageMs: number;
	}>;
}

export interface LogRow {
	seq: number;
	tsMs: number;
	/** `build` or `node`. */
	source: string;
	stream: string;
	node: string;
	release: string;
	message: string;
}

export interface LogsOptions {
	/** Keep waiting for new rows. Default false: stop at the newest row. */
	follow?: boolean;
	/** Start after this row. Default 0, the oldest row kept. */
	afterSeq?: number;
	/** Stops a follow. */
	signal?: AbortSignal;
}

/** An error Dynamic Apps reports, with a code to branch on. */
export class DynamicAppsError extends Error {
	readonly code: string;

	constructor(code: string, message: string) {
		super(message);
		this.name = "DynamicAppsError";
		this.code = code;
	}
}

/**
 * How the SDK reaches Rivet. `createDynamicApps` builds one from its options;
 * tests pass their own.
 */
export interface Transport {
	/**
	 * Calls an action on an actor in Rivet Services. With `create` the actor is
	 * created when it does not exist.
	 */
	action(
		actor: { name: string; key: string[]; create?: boolean },
		action: string,
		input?: unknown,
	): Promise<unknown>;
	fetch(url: string, init: RequestInit): Promise<Response>;
}

export interface DynamicApps {
	create(id: string, input?: CreateInput): Promise<App>;
	update(id: string, config: AppConfigInput): Promise<App>;
	get(id: string): Promise<App>;
	/** The ids of every app. */
	list(): Promise<string[]>;
	delete(id: string): Promise<void>;
	/** Builds or reuses a release, makes it active, and returns it. */
	deploy(id: string, input: DeployInput): Promise<Release>;
	releases(id: string): Promise<Release[]>;
	/** Makes a built release the one that serves the app. */
	activate(id: string, releaseId: string): Promise<Release>;
	/**
	 * Sends an HTTP request to the app, as a request to its `url` does. It
	 * needs no DNS for the app's domain.
	 */
	fetch(id: string, request: Request): Promise<Response>;
	/** A token a browser can use to reach one actor of the app. */
	actorToken(id: string, input: ActorTokenInput): Promise<ActorToken>;
	/**
	 * A RivetKit client for the app's actors, for use on the server. Pass what
	 * `get` or `create` returned when the id belonged to a deleted app before,
	 * because the app's namespace then has another name.
	 */
	client(app: string | App): ReturnType<typeof createClient>;
	status(id: string): Promise<AppStatus>;
	logs(id: string, options?: LogsOptions): AsyncIterable<LogRow>;
}

const DEPLOY_TIMEOUT_MS = 10 * 60 * 1000;
const DEPLOY_POLL_MS = 1000;
/** How long one read of a followed log waits for a new row. */
const LOGS_WAIT_MS = 25_000;
/** How long `fetch` remembers where an app is. */
const LOCATION_KEEP_MS = 60_000;
/**
 * Headers of the request `fetch` takes that are not sent on. Rivet looks at
 * `host` first, so one that came from a visitor could name another app. The
 * others are about the visitor's connection, not this one.
 */
const DROPPED_HEADERS = [
	"host",
	"connection",
	"content-length",
	"expect",
	"keep-alive",
	"te",
	"trailer",
	"transfer-encoding",
	"upgrade",
	"x-rivet-target",
	"x-rivet-namespace",
	"x-rivet-pool",
];

function rivetTransport(options: DynamicAppsOptions): Transport {
	const client: any = createClient({
		endpoint: options.endpoint,
		token: options.token,
		namespace: options.namespace ?? "default",
		poolName: SERVICES_POOL,
	});
	return {
		action: (actor, action, input) => {
			const accessor = client[actor.name];
			const handle = actor.create
				? accessor.getOrCreate(actor.key)
				: accessor.get(actor.key);
			return handle.action({ name: action, args: [input ?? {}] });
		},
		fetch: (url, init) => fetch(url, init),
	};
}

/** 64-bit numbers arrive as `bigint`. None of ours passes 2^53. */
function plain<T>(value: unknown): T {
	if (typeof value === "bigint") return Number(value) as T;
	if (Array.isArray(value)) return value.map(plain) as T;
	if (value !== null && typeof value === "object") {
		if (value instanceof Uint8Array) return value as T;
		return Object.fromEntries(
			Object.entries(value).map(([key, item]) => [key, plain(item)]),
		) as T;
	}
	return value as T;
}

export function createDynamicApps(
	options: DynamicAppsOptions,
	transport: Transport = rivetTransport(options),
): DynamicApps {
	const namespace = options.namespace ?? "default";
	const endpoint = options.endpoint.replace(/\/+$/, "");

	async function call<T>(
		id: string,
		action: string,
		input?: unknown,
		create = false,
	): Promise<T> {
		try {
			return plain<T>(
				await transport.action(
					{ name: APP_ACTOR, key: [id], create },
					action,
					input,
				),
			);
		} catch (error) {
			throw toError(error, id);
		}
	}

	const locations = new Map<string, { app: App; at: number }>();

	function remember(app: App): App {
		locations.set(app.id, { app, at: Date.now() });
		return app;
	}

	async function locate(id: string): Promise<App> {
		const known = locations.get(id);
		if (known && Date.now() - known.at < LOCATION_KEEP_MS) return known.app;
		return remember(await call<App>(id, "get"));
	}

	async function releases(id: string): Promise<Release[]> {
		return call(id, "releases");
	}

	return {
		async create(id, { experimentalForkFrom: fork, ...config } = {}) {
			const input: Record<string, unknown> = { ...config };
			if (fork && "app" in fork) {
				const source = await call<App>(fork.app, "get");
				const { namespace, pool } = source;
				input.experimentalForkFrom = { namespace, pool };
				// Its code needs the same VM. `env` may hold values that only
				// the original should have, so that is the caller's to pass.
				input.vm = { ...source.config.vm, ...config.vm };
			} else if (fork) {
				input.experimentalForkFrom = fork;
			}
			return remember(await call<App>(id, "create", input, true));
		},
		update: async (id, config) =>
			remember(await call<App>(id, "update", config)),
		get: async (id) => remember(await call<App>(id, "get")),

		async list() {
			const ids: string[] = [];
			let cursor: string | undefined;
			do {
				const query = new URLSearchParams({ namespace, name: APP_ACTOR });
				if (cursor) query.set("cursor", cursor);
				const response = await transport.fetch(`${endpoint}/actors?${query}`, {
					headers: { Authorization: `Bearer ${options.token}` },
				});
				if (!response.ok) {
					throw new DynamicAppsError(
						"list_failed",
						`listing apps failed with status ${response.status}`,
					);
				}
				const page = (await response.json()) as {
					actors?: Array<{ key: string }>;
					pagination?: { cursor?: string | null };
				};
				for (const actor of page.actors ?? []) ids.push(actor.key);
				cursor = page.pagination?.cursor ?? undefined;
			} while (cursor);
			return ids;
		},

		async delete(id) {
			locations.delete(id);
			await call(id, "delete");
		},

		async deploy(id, input) {
			const started = await call<{ id: string }>(id, "deploy", input);
			const deadline = Date.now() + DEPLOY_TIMEOUT_MS;
			for (;;) {
				const release = (await releases(id)).find(
					(release) => release.id === started.id,
				);
				if (release?.status === "active") return release;
				if (release?.status === "failed") {
					throw new DynamicAppsError(
						release.error?.code ?? "build_failed",
						release.error?.message ?? "the build failed",
					);
				}
				if (Date.now() > deadline) {
					throw new DynamicAppsError(
						"deploy_timeout",
						`release ${started.id} was not active after 10 minutes`,
					);
				}
				await new Promise((resolve) => setTimeout(resolve, DEPLOY_POLL_MS));
			}
		},

		releases,
		activate: (id, releaseId) => call(id, "activate", { id: releaseId }),

		async fetch(id, request) {
			const app = await locate(id);
			if (!app.url) {
				throw new DynamicAppsError(
					"http_not_configured",
					"Rivet Services has no domain for apps; set DYNAMIC_APPS_HTTP_URL",
				);
			}
			const url = new URL(request.url);
			const headers = new Headers(request.headers);
			for (const name of DROPPED_HEADERS) headers.delete(name);
			// Node unpacks a compressed response and leaves its
			// `content-encoding`, which breaks the response when it is passed on.
			headers.set("accept-encoding", "identity");
			const target = `${endpoint}/fetch/${encodeURIComponent(app.namespace)}/${encodeURIComponent(app.pool)}${url.pathname}${url.search}`;
			return transport.fetch(target, {
				method: request.method,
				headers,
				redirect: "manual",
				signal: request.signal,
				// The body is sent as it is read, which needs `duplex`.
				...(request.body && { body: request.body, duplex: "half" }),
			});
		},

		actorToken: (id, input) => call(id, "actorToken", input),

		client(app) {
			const known = typeof app === "string" ? locations.get(app)?.app : app;
			return createClient({
				endpoint: options.endpoint,
				token: options.token,
				namespace: known?.namespace ?? `dynamic-app-${app}`,
				poolName: known?.pool ?? APP_POOL,
			});
		},

		status: (id) => call(id, "status"),

		async *logs(id, options = {}) {
			let afterSeq = options.afterSeq ?? 0;
			const { signal } = options;
			// Ends a read that is waiting for a row when the caller aborts.
			const aborted = new Promise<undefined>((resolve) => {
				signal?.addEventListener("abort", () => resolve(undefined), {
					once: true,
				});
			});
			while (!signal?.aborted) {
				const page = await Promise.race([
					transport.action(
						{ name: LOGS_ACTOR, key: [id], create: true },
						"read",
						{ afterSeq, waitMs: options.follow ? LOGS_WAIT_MS : 0 },
					),
					aborted,
				]);
				if (page === undefined) return;
				const { rows } = plain<{ rows: LogRow[] }>(page);
				for (const row of rows) {
					afterSeq = row.seq;
					yield row;
				}
				if (rows.length === 0 && !options.follow) return;
			}
		},
	};
}

/** Turns what the transport threw into an error with a code. */
function toError(error: unknown, id: string): Error {
	const { group, code, message } = (error ?? {}) as Record<string, unknown>;
	if (typeof code !== "string") {
		return error instanceof Error ? error : new Error(String(error));
	}
	// An app that was never created has no actor.
	if (group === "actor" && code === "not_found") {
		return new DynamicAppsError("app_not_found", `app ${id} does not exist`);
	}
	return new DynamicAppsError(code, String(message ?? code));
}
