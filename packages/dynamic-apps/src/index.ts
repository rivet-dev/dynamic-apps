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
	/** Where Rivet Services answers HTTP. Only `fetch` needs it. */
	servicesEndpoint?: string;
}

export type Network = "allow" | "deny";

export interface AppConfig {
	/** Plain values every process of the app gets. They can be read back. */
	env: Record<string, string>;
	vm: { memoryMb: number; network: Network };
	scaling: { minNodes: number; maxNodes: number; maxActorsPerNode: number };
}

/** Any part of an app's config. What is left out keeps its value. */
export interface AppConfigInput {
	env?: Record<string, string>;
	vm?: Partial<AppConfig["vm"]>;
	scaling?: Partial<AppConfig["scaling"]>;
}

export interface App {
	id: string;
	config: AppConfig;
	/** The release that serves the app, once one has been built. */
	activeRelease: string | null;
	/** Rises each time the app's nodes are replaced. */
	generation: number;
	createdAt: number;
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
	/** `empty` has no release, `idle` no node, `starting` no node ready yet. */
	state: "empty" | "idle" | "starting" | "running";
	activeRelease: string | null;
	generation: number;
	nodes: Array<{
		id: string;
		state: "booting" | "ready" | "draining";
		release: string;
		ageMs: number;
	}>;
	/** Actors on the app's nodes right now. */
	actors: number;
}

export interface LogRow {
	seq: number;
	tsMs: number;
	/** `build`, `node` or `http`. */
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
	create(id: string, config?: AppConfigInput): Promise<App>;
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
	/** Sends an HTTP request to the app. Check who is asking first. */
	fetch(id: string, request: Request): Promise<Response>;
	/** A token a browser can use to reach one actor of the app. */
	actorToken(id: string, input: ActorTokenInput): Promise<ActorToken>;
	/** A RivetKit client for the app's actors, for use on the server. */
	client(id: string): ReturnType<typeof createClient>;
	status(id: string): Promise<AppStatus>;
	logs(id: string, options?: LogsOptions): AsyncIterable<LogRow>;
}

const DEPLOY_TIMEOUT_MS = 10 * 60 * 1000;
const DEPLOY_POLL_MS = 1000;
/** How long one read of a followed log waits for a new row. */
const LOGS_WAIT_MS = 25_000;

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

	async function releases(id: string): Promise<Release[]> {
		return call(id, "releases");
	}

	return {
		create: (id, config = {}) => call(id, "create", config, true),
		update: (id, config) => call(id, "update", config),
		get: (id) => call(id, "get"),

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
			if (!options.servicesEndpoint) {
				throw new DynamicAppsError(
					"services_endpoint_missing",
					"set servicesEndpoint to use fetch",
				);
			}
			const url = new URL(request.url);
			const headers = new Headers(request.headers);
			// The app never sees a credential: Rivet Services takes this header.
			headers.set("Authorization", `Bearer ${options.token}`);
			const body =
				request.method === "GET" || request.method === "HEAD"
					? undefined
					: await request.arrayBuffer();
			return transport.fetch(
				`${options.servicesEndpoint.replace(/\/+$/, "")}/dynamic-apps/v1/apps/${encodeURIComponent(id)}/fetch${url.pathname}${url.search}`,
				{ method: request.method, headers, body, redirect: "manual" },
			);
		},

		actorToken: (id, input) => call(id, "actorToken", input),

		client: (id) =>
			createClient({
				endpoint: options.endpoint,
				token: options.token,
				namespace: `dynamic-app-${id}`,
				poolName: APP_POOL,
			}),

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
