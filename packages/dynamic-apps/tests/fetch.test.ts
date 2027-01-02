import {
	createServer,
	type IncomingHttpHeaders,
	type IncomingMessage,
	type Server,
	type ServerResponse,
} from "node:http";
import type { AddressInfo } from "node:net";
import { afterEach, expect, test } from "vitest";
import { type App, createDynamicApps, type Transport } from "../src/index.ts";

interface RecordedRequest {
	method: string;
	url: string;
	headers: IncomingHttpHeaders;
	body: string;
}

const servers: Server[] = [];

afterEach(async () => {
	while (servers.length > 0) {
		const server = servers.pop();
		if (server) {
			await new Promise<void>((resolve, reject) => {
				server.close((error) => (error ? reject(error) : resolve()));
				server.closeAllConnections();
			});
		}
	}
});

async function startServer(
	handler: (recorded: RecordedRequest, res: ServerResponse) => void,
) {
	const received: RecordedRequest[] = [];
	const server = createServer((req: IncomingMessage, res: ServerResponse) => {
		const chunks: Uint8Array[] = [];
		req.on("data", (chunk: Buffer | string) => {
			chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
		});
		req.on("end", () => {
			const recorded: RecordedRequest = {
				method: req.method ?? "",
				url: req.url ?? "",
				headers: req.headers,
				body: Buffer.concat(chunks).toString("utf8"),
			};
			received.push(recorded);
			handler(recorded, res);
		});
	});
	servers.push(server);
	await new Promise<void>((resolve, reject) => {
		server.once("error", reject);
		server.listen(0, "127.0.0.1", () => resolve());
	});
	const { port } = server.address() as AddressInfo;
	return {
		port,
		endpoint: `http://127.0.0.1:${port}`,
		received,
	};
}

function makeApp(overrides: Partial<App> & Pick<App, "id">): App {
	return {
		config: { env: {}, vm: { memoryMb: 128, network: "deny" } },
		activeRelease: "r1",
		generation: 1,
		createdAt: 1,
		url: null,
		namespace: `dynamic-app-${overrides.id}`,
		pool: "default",
		...overrides,
	};
}

function connect(endpoint: string, appsById: Record<string, App>) {
	const transport: Transport = {
		async action(actor, action) {
			if (action !== "get") throw new Error(`unexpected action: ${action}`);
			const app = appsById[actor.key[0]];
			if (!app) throw new Error(`unknown app: ${actor.key[0]}`);
			return app;
		},
		fetch: (url, init) => fetch(url, init),
	};
	return createDynamicApps(
		{
			endpoint,
			token: "sdk-management-secret",
		},
		transport,
	);
}

test("fetch routes no-domain apps through /fetch/{namespace}/{pool} over HTTP", async () => {
	const engine = await startServer((recorded, res) => {
		if (recorded.method === "POST") {
			res.writeHead(201, { "content-type": "text/plain", "x-app": "1" });
			res.end(`created:${recorded.body}`);
			return;
		}
		res.writeHead(200, { "content-type": "text/plain" });
		res.end(recorded.url);
	});
	const apps = connect(`${engine.endpoint}/`, {
		acme: makeApp({
			id: "acme",
			url: null,
			namespace: "dynamic-app2-acme",
			pool: "default",
		}),
	});

	const getResponse = await apps.fetch(
		"acme",
		new Request("https://example.com/api/items?page=2&q=a%20b"),
	);
	expect(getResponse.status).toBe(200);
	expect(await getResponse.text()).toBe(
		"/fetch/dynamic-app2-acme/default/api/items?page=2&q=a%20b",
	);
	expect(engine.received[0].method).toBe("GET");
	expect(engine.received[0].headers.authorization).toBeUndefined();
	expect(engine.received[0].headers["accept-encoding"]).toBe("identity");

	const postResponse = await apps.fetch(
		"acme",
		new Request("https://example.com/api/items?source=sdk", {
			method: "POST",
			headers: {
				"content-type": "application/json",
				"x-trace": "t1",
				authorization: "Bearer caller-token",
				host: "another.apps.test",
				"x-rivet-target": "actor",
				"x-rivet-namespace": "other",
				"x-rivet-pool": "other",
			},
			body: JSON.stringify({ name: "widget" }),
		}),
	);
	expect(postResponse.status).toBe(201);
	expect(postResponse.headers.get("x-app")).toBe("1");
	expect(await postResponse.text()).toBe('created:{"name":"widget"}');
	expect(engine.received[1].method).toBe("POST");
	expect(engine.received[1].url).toBe(
		"/fetch/dynamic-app2-acme/default/api/items?source=sdk",
	);
	expect(engine.received[1].body).toBe('{"name":"widget"}');
	expect(engine.received[1].headers["content-type"]).toBe("application/json");
	expect(engine.received[1].headers["x-trace"]).toBe("t1");
	expect(engine.received[1].headers.authorization).toBe("Bearer caller-token");
	expect(engine.received[1].headers.host).toBe(`127.0.0.1:${engine.port}`);
	expect(engine.received[1].headers["x-rivet-target"]).toBeUndefined();
	expect(engine.received[1].headers["x-rivet-namespace"]).toBeUndefined();
	expect(engine.received[1].headers["x-rivet-pool"]).toBeUndefined();

	const rootResponse = await apps.fetch(
		"acme",
		new Request("https://example.com/"),
	);
	expect(rootResponse.status).toBe(200);
	expect(await rootResponse.text()).toBe("/fetch/dynamic-app2-acme/default/");
	expect(engine.received).toHaveLength(3);
});

test("fetch preserves namespace isolation, configured domains, and manual redirects", async () => {
	const otherOrigin = await startServer((_recorded, res) => {
		res.writeHead(200);
		res.end("should not be reached");
	});
	const engine = await startServer((recorded, res) => {
		if (recorded.url.endsWith("/redirect")) {
			res.writeHead(302, { location: `${otherOrigin.endpoint}/steal` });
			res.end();
			return;
		}
		res.writeHead(200, { "content-type": "text/plain" });
		res.end(recorded.url);
	});
	const apps = connect(engine.endpoint, {
		alpha: makeApp({
			id: "alpha",
			url: null,
			namespace: "dynamic-app2-alpha",
			pool: "workers",
		}),
		beta: makeApp({
			id: "beta",
			url: "https://beta.apps.test",
			namespace: "dynamic-app-beta",
			pool: "default",
		}),
	});

	const alpha = await apps.fetch(
		"alpha",
		new Request("https://example.com/ping"),
	);
	expect(alpha.status).toBe(200);
	expect(await alpha.text()).toBe("/fetch/dynamic-app2-alpha/workers/ping");

	const beta = await apps.fetch(
		"beta",
		new Request("https://example.com/ping"),
	);
	expect(beta.status).toBe(200);
	expect(await beta.text()).toBe("/fetch/dynamic-app-beta/default/ping");

	const redirect = await apps.fetch(
		"alpha",
		new Request("https://example.com/redirect", {
			headers: {
				authorization: "Bearer caller-secret",
				cookie: "sid=123",
			},
		}),
	);
	expect(redirect.status).toBe(302);
	expect(redirect.headers.get("location")).toBe(
		`${otherOrigin.endpoint}/steal`,
	);
	expect(otherOrigin.received).toHaveLength(0);
	expect(engine.received).toHaveLength(3);
});
