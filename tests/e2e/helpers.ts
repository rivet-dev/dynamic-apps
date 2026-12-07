import { createHash } from "node:crypto";
import { createClient } from "rivetkit/client";
import { inject } from "vitest";
import type { Stack } from "./stack.ts";

import { waitFor } from "./stack.ts";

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
	field(Buffer.from("dynamic-apps-builder-1"));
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

/** Where a VM downloads a built release from. */
export function artifactUrl(digest: string): string {
	return `${stack.servicesUrl}/agentos/v1/temp-artifacts/${digest}`;
}

/** A VM with the release mounted. Its files are under the returned `root`. */
export function vmWithRelease(
	id: string,
	digest: string,
	config: Record<string, unknown> = {},
): { vm: Loose; root: string } {
	const vm = services.agentOS.getOrCreate([unique("e2e-vm")], {
		createWithInput: {
			config: { software: [{ url: artifactUrl(digest), digest }], ...config },
		},
	});
	return { vm, root: `/opt/agentos/pkgs/dynamic-app/${id}` };
}
