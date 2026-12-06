import { afterEach, describe, expect, test } from "vitest";
import { provisionAppNamespace } from "../src/control-plane.js";

const ENGINE = "http://engine.test";
const CONNECTION = {
	endpoint: ENGINE,
	namespace: "host",
	token: "control-token",
};

const ENGINE_3_REJECTION =
	"Failed to deserialize the JSON body into the target type: display_name: unknown field `display_name`, expected `name` at line 1 column 40";

interface RecordedRequest {
	url: string;
	method: string;
	body?: string;
}

const originalFetch = globalThis.fetch;
let cloudToken: string | undefined;

function jsonResponse(status: number, body: unknown): Response {
	return new Response(JSON.stringify(body), {
		status,
		headers: { "content-type": "application/json" },
	});
}

function textResponse(status: number, body: string): Response {
	return new Response(body, {
		status,
		headers: { "content-type": "text/plain" },
	});
}

function installFetch(
	handler: (request: RecordedRequest) => Response | Promise<Response>,
): RecordedRequest[] {
	const calls: RecordedRequest[] = [];
	globalThis.fetch = async (input, init) => {
		const url = input instanceof URL ? input.toString() : String(input);
		const method = init?.method ?? "GET";
		const body = typeof init?.body === "string" ? init.body : undefined;
		const request = { url, method, ...(body !== undefined ? { body } : {}) };
		calls.push(request);
		return handler(request);
	};
	return calls;
}

function createPosts(calls: RecordedRequest[]): RecordedRequest[] {
	return calls.filter(
		(call) =>
			call.method === "POST" && new URL(call.url).pathname === "/namespaces",
	);
}

afterEach(() => {
	globalThis.fetch = originalFetch;
	if (cloudToken === undefined) delete process.env.RIVET_CLOUD_TOKEN;
	else process.env.RIVET_CLOUD_TOKEN = cloudToken;
});

describe("self-hosted namespace provisioning", () => {
	test("keeps display_name for an engine that accepts it", async () => {
		cloudToken = process.env.RIVET_CLOUD_TOKEN;
		delete process.env.RIVET_CLOUD_TOKEN;
		const calls = installFetch((request) => {
			if (request.method === "GET") {
				return jsonResponse(200, { namespaces: [] });
			}
			return jsonResponse(200, {});
		});

		const provisioned = await provisionAppNamespace("demo", CONNECTION);

		const posts = createPosts(calls);
		expect(posts).toHaveLength(1);
		const payload = JSON.parse(posts[0]?.body ?? "{}") as {
			name?: string;
			display_name?: string;
		};
		expect(payload).toEqual({
			name: provisioned.namespace,
			display_name: "Dynamic App demo",
		});
		expect(provisioned).toMatchObject({
			endpoint: ENGINE,
			controlToken: "control-token",
		});
	});

	test("retries without display_name when Engine 3 rejects the field", async () => {
		cloudToken = process.env.RIVET_CLOUD_TOKEN;
		delete process.env.RIVET_CLOUD_TOKEN;
		const calls = installFetch((request) => {
			if (request.method === "GET") {
				return jsonResponse(200, { namespaces: [] });
			}
			const payload = JSON.parse(request.body ?? "{}") as {
				display_name?: string;
			};
			if (payload.display_name !== undefined) {
				return textResponse(422, ENGINE_3_REJECTION);
			}
			return jsonResponse(200, {});
		});

		const provisioned = await provisionAppNamespace("demo", CONNECTION);

		const posts = createPosts(calls);
		expect(posts.map((post) => JSON.parse(post.body ?? "{}"))).toEqual([
			{
				name: provisioned.namespace,
				display_name: "Dynamic App demo",
			},
			{ name: provisioned.namespace },
		]);
		expect(provisioned.endpoint).toBe(ENGINE);
	});

	test("does not drop display_name for an unrelated 422", async () => {
		cloudToken = process.env.RIVET_CLOUD_TOKEN;
		delete process.env.RIVET_CLOUD_TOKEN;
		const calls = installFetch((request) => {
			if (request.method === "GET") {
				return jsonResponse(200, { namespaces: [] });
			}
			return textResponse(422, "name: invalid namespace name");
		});

		await expect(
			provisionAppNamespace("demo", CONNECTION),
		).rejects.toMatchObject({
			code: "dynamic_apps_namespace_create_failed",
			metadata: { status: 422 },
		});
		expect(createPosts(calls)).toHaveLength(1);
		expect(JSON.parse(createPosts(calls)[0]?.body ?? "{}")).toMatchObject({
			display_name: "Dynamic App demo",
		});
	});
});
