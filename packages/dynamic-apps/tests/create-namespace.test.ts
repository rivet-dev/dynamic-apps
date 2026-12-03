import { createHash, randomUUID } from "node:crypto";
import { createRequire } from "node:module";
import type { DatabaseSync, SQLInputValue } from "node:sqlite";
import {
	DIRECT_ENTRYPOINT,
	DIRECT_RUNTIME_FORMAT,
} from "@rivet-dev/dynamic-apps-core/internal";
import type { RawAccess } from "rivetkit/db";
import { afterEach, describe, expect, test } from "vitest";
import {
	type AppState,
	ARTIFACT_CHUNK_BYTES,
	createAppsActors,
	migrateAppsTables,
} from "../src/actors.js";
import { appRunnerPool } from "../src/runtime.js";

const { DatabaseSync: SqliteDatabase } = createRequire(import.meta.url)(
	"node:sqlite",
) as typeof import("node:sqlite");

const CONTROL_ENDPOINT = "http://control-plane.example.test";
const HOST_NAMESPACE = "host-namespace";

describe("createNamespace during release publish", () => {
	afterEach(() => {
		restoreControlPlane();
	});

	test("does not provision a namespace when committing createNamespace: false", async () => {
		const appId = `plain-${randomUUID()}`;
		const published = await publishRelease(appId, false);
		expect(published.begin.uploadRequired).toBe(true);
		expect(published.deployment).toMatchObject({
			appId,
			endpoint: CONTROL_ENDPOINT,
			namespace: HOST_NAMESPACE,
			pool: appRunnerPool(appId),
			usesRivetKit: false,
		});
		expect(published.deployment).not.toHaveProperty("token");
		expect(published.calls).toEqual([]);
	});

	test("provisions a namespace when createNamespace is omitted", async () => {
		const published = await publishRelease(
			`default-${randomUUID()}`,
			undefined,
		);
		expect(published.deployment.namespace).not.toBe(HOST_NAMESPACE);
		expect(published.deployment.endpoint).toBe(CONTROL_ENDPOINT);
		// Begin and commit each provision, so both lookup and create run twice.
		expect(published.calls).toEqual([
			{ method: "GET", pathname: "/namespaces" },
			{ method: "POST", pathname: "/namespaces" },
			{ method: "GET", pathname: "/namespaces" },
			{ method: "POST", pathname: "/namespaces" },
		]);
	});

	test("rejects createNamespace: false for an app that uses RivetKit", async () => {
		const appId = `rivet-${randomUUID()}`;
		const { actor, control } = await openActor(appId);
		const input = releaseMetadata(appId, new Uint8Array([1]));
		input.usesRivetKit = true;
		input.createNamespace = false;
		try {
			await expect(
				publishActions().beginReleasePublish(actor, input),
			).rejects.toMatchObject({
				code: "dynamic_apps_publish_invalid",
				message:
					"apps that use rivetkit require a namespace; remove createNamespace: false",
			});
			expect(control.calls).toEqual([]);
		} finally {
			await actor.db.close();
		}
	});
});

interface ControlCall {
	method: string;
	pathname: string;
}

interface ReleaseMetadata {
	appId: string;
	buildId: string;
	format: typeof DIRECT_RUNTIME_FORMAT;
	entrypoint: typeof DIRECT_ENTRYPOINT;
	artifactHash: string;
	artifactBytes: number;
	usesRivetKit: boolean;
	createNamespace?: boolean;
	createdAt: number;
}

interface BeginResult {
	release: string;
	sequence: number;
	uploadRequired: boolean;
	chunkBytes: number;
}

interface ActorContext {
	actorId: string;
	key: string[];
	region: string;
	state: AppState;
	db: RawAccess;
	keepAwake<T>(promise: Promise<T>): Promise<T>;
	broadcast(): void;
	log: {
		info(): void;
		error(): void;
	};
}

interface PublishActions {
	beginReleasePublish(
		c: ActorContext,
		input: ReleaseMetadata,
	): Promise<BeginResult>;
	writeReleaseChunk(
		c: ActorContext,
		input: {
			release: string;
			sequence: number;
			index: number;
			content: Uint8Array;
		},
	): Promise<void>;
	commitReleasePublish(
		c: ActorContext,
		input: { release: string; sequence: number; chunks: number },
	): Promise<{
		appId: string;
		release: string;
		endpoint: string;
		namespace: string;
		pool: string;
		token?: string;
		appActorId: string;
		usesRivetKit: boolean;
	}>;
}

function publishActions(): PublishActions {
	const definition = createAppsActors().dynamicAppsApp as unknown as {
		config: { actions: PublishActions };
	};
	return definition.config.actions;
}

function releaseMetadata(appId: string, bytes: Uint8Array): ReleaseMetadata {
	return {
		appId,
		buildId: "ab".repeat(32),
		format: DIRECT_RUNTIME_FORMAT,
		entrypoint: DIRECT_ENTRYPOINT,
		artifactHash: createHash("sha256").update(bytes).digest("hex"),
		artifactBytes: bytes.byteLength,
		usesRivetKit: false,
		createdAt: 1_700_000_000_000,
	};
}

async function publishRelease(
	appId: string,
	createNamespace: boolean | undefined,
) {
	const bytes = Uint8Array.from({ length: 8 }, (_, index) => index + 1);
	const { actor, control } = await openActor(appId);
	const actions = publishActions();
	try {
		const input = releaseMetadata(appId, bytes);
		if (createNamespace !== undefined) input.createNamespace = createNamespace;
		const begin = await actions.beginReleasePublish(actor, input);
		reloadState(actor);
		expect(begin.chunkBytes).toBe(ARTIFACT_CHUNK_BYTES);
		if (begin.uploadRequired) {
			await actions.writeReleaseChunk(actor, {
				release: begin.release,
				sequence: begin.sequence,
				index: 0,
				content: bytes,
			});
			reloadState(actor);
		}
		const deployment = await actions.commitReleasePublish(actor, {
			release: begin.release,
			sequence: begin.sequence,
			chunks: 1,
		});
		return { begin, deployment, calls: control.calls };
	} finally {
		await actor.db.close();
	}
}

async function openActor(appId: string) {
	const db = openDatabase();
	await migrateAppsTables(db);
	const actor: ActorContext = {
		actorId: `actor-${appId}`,
		key: [appId],
		region: "default",
		state: {
			activeRelease: null,
			namespace: null,
			revision: 0,
			cloudNamespace: null,
			runnerToken: null,
			publicToken: null,
			publishSequence: 0,
			latestPublishSequence: 0,
			createNamespace: true,
		},
		db,
		keepAwake: (promise) => promise,
		broadcast() {},
		log: {
			info() {},
			error() {},
		},
	};
	return { actor, control: installControlPlaneMock() };
}

function reloadState(actor: ActorContext) {
	actor.state = JSON.parse(JSON.stringify(actor.state)) as AppState;
}

function sqlValue(value: unknown): SQLInputValue {
	if (value == null) return null;
	if (
		typeof value === "number" ||
		typeof value === "string" ||
		typeof value === "bigint"
	) {
		return value;
	}
	if (value instanceof Uint8Array) return Buffer.from(value);
	throw new TypeError("unsupported SQL value");
}

function openDatabase(): RawAccess {
	const sqlite: DatabaseSync = new SqliteDatabase(":memory:");
	const db = {
		async execute(query: string, ...args: unknown[]) {
			const keyword = /^\s*(\w+)/.exec(query)?.[1]?.toLowerCase();
			if (
				args.length === 0 &&
				keyword !== "select" &&
				keyword !== "pragma" &&
				keyword !== "with"
			) {
				sqlite.exec(query);
				return [];
			}
			const prepared = sqlite.prepare(query);
			const bound = args.map(sqlValue);
			if (prepared.columns().length === 0) {
				prepared.run(...bound);
				return [];
			}
			return prepared.all(...bound);
		},
		async transaction(callback) {
			sqlite.exec("BEGIN");
			try {
				const result = await callback(db);
				sqlite.exec("COMMIT");
				return result;
			} catch (error) {
				sqlite.exec("ROLLBACK");
				throw error;
			}
		},
		async close() {
			sqlite.close();
		},
	} as RawAccess;
	return db;
}

let restoreControlPlane = () => {};

function installControlPlaneMock(): { calls: ControlCall[] } {
	restoreControlPlane();
	const calls: ControlCall[] = [];
	const originalFetch = globalThis.fetch;
	const previous = {
		RIVET_ENGINE: process.env.RIVET_ENGINE,
		RIVET_ENDPOINT: process.env.RIVET_ENDPOINT,
		RIVET_NAMESPACE: process.env.RIVET_NAMESPACE,
		RIVET_TOKEN: process.env.RIVET_TOKEN,
		RIVET_CLOUD_TOKEN: process.env.RIVET_CLOUD_TOKEN,
		DYNAMIC_APPS_CONTROL_TOKEN: process.env.DYNAMIC_APPS_CONTROL_TOKEN,
	};
	delete process.env.RIVET_ENGINE;
	delete process.env.RIVET_TOKEN;
	delete process.env.RIVET_CLOUD_TOKEN;
	delete process.env.DYNAMIC_APPS_CONTROL_TOKEN;
	process.env.RIVET_ENDPOINT = CONTROL_ENDPOINT;
	process.env.RIVET_NAMESPACE = HOST_NAMESPACE;
	globalThis.fetch = async (input, init) => {
		const url =
			input instanceof URL
				? input
				: new URL(typeof input === "string" ? input : input.url);
		const method = (
			init?.method ?? (input instanceof Request ? input.method : "GET")
		).toUpperCase();
		if (url.origin === CONTROL_ENDPOINT) {
			calls.push({ method, pathname: url.pathname });
			if (url.pathname === "/namespaces" && method === "GET") {
				return Response.json({ namespaces: [] });
			}
			if (url.pathname === "/namespaces" && method === "POST") {
				return Response.json({ name: "provisioned-anyway" });
			}
			return new Response("unexpected control request", { status: 500 });
		}
		return originalFetch(input, init);
	};
	restoreControlPlane = () => {
		globalThis.fetch = originalFetch;
		for (const [key, value] of Object.entries(previous)) {
			if (value === undefined) delete process.env[key];
			else process.env[key] = value;
		}
		restoreControlPlane = () => {};
	};
	return { calls };
}
