import { afterEach, beforeEach, expect, test, vi } from "vitest";
import {
	createDynamicApps,
	type LogRow,
	type Transport,
} from "../src/index.ts";

interface Call {
	actor: { name: string; key: string[]; create?: boolean };
	action: string;
	input: unknown;
}

/** A transport that records what it was asked and answers from `answer`. */
function stub(
	answer: (call: Call) => unknown = () => ({}),
	fetch: Transport["fetch"] = async () => new Response(null),
) {
	const calls: Call[] = [];
	const transport: Transport = {
		async action(actor, action, input) {
			const call = { actor, action, input };
			calls.push(call);
			const result = answer(call);
			if (result instanceof Error) throw result;
			return result;
		},
		fetch,
	};
	const apps = createDynamicApps(
		{
			endpoint: "http://engine.test/",
			token: "secret",
		},
		transport,
	);
	return { apps, calls };
}

beforeEach(() => {
	vi.useFakeTimers();
});

afterEach(() => {
	vi.useRealTimers();
});

test("each method calls the action it names", async () => {
	const { apps, calls } = stub();
	const vm = { memoryMb: 256 };

	await apps.create("acme", { env: { LOG_LEVEL: "info" } });
	await apps.update("acme", { vm });
	await apps.get("acme");
	await apps.releases("acme");
	await apps.activate("acme", "0123456789abcdef");
	await apps.actorToken("acme", { actor: { name: "chat", key: ["room-1"] } });
	await apps.status("acme");
	await apps.delete("acme");

	const app = { name: "dynamicApps.app", key: ["acme"], create: false };
	expect(calls).toEqual([
		{
			actor: { ...app, create: true },
			action: "create",
			input: { env: { LOG_LEVEL: "info" } },
		},
		{ actor: app, action: "update", input: { vm } },
		{ actor: app, action: "get", input: undefined },
		{ actor: app, action: "releases", input: undefined },
		{ actor: app, action: "activate", input: { id: "0123456789abcdef" } },
		{
			actor: app,
			action: "actorToken",
			input: { actor: { name: "chat", key: ["room-1"] } },
		},
		{ actor: app, action: "status", input: undefined },
		{ actor: app, action: "delete", input: undefined },
	]);
});

test("numbers that arrive as bigint come back as numbers", async () => {
	const { apps } = stub(() => [
		{
			id: "a",
			status: "active",
			sizeBytes: 47935593n,
			createdAt: 1796626645863n,
		},
	]);
	expect(await apps.releases("acme")).toEqual([
		{
			id: "a",
			status: "active",
			sizeBytes: 47935593,
			createdAt: 1796626645863,
		},
	]);
});

test("an app that was never created is app_not_found", async () => {
	const missing = Object.assign(new Error("The actor does not exist."), {
		group: "actor",
		code: "not_found",
	});
	const refused = Object.assign(new Error("env key PORT is reserved"), {
		group: "user",
		code: "reserved_env_key",
	});
	const { apps } = stub((call) => (call.action === "get" ? missing : refused));

	await expect(apps.get("nope")).rejects.toMatchObject({
		name: "DynamicAppsError",
		code: "app_not_found",
	});
	await expect(
		apps.update("acme", { env: { PORT: "1" } }),
	).rejects.toMatchObject({
		code: "reserved_env_key",
		message: "env key PORT is reserved",
	});
});

test("deploy resolves when the release turns active and rejects with the build error", async () => {
	const statuses = ["building", "building", "active"];
	const { apps, calls } = stub((call) =>
		call.action === "deploy"
			? { id: "r1", status: "building" }
			: [
					{ id: "r0", status: "built", createdAt: 1 },
					{ id: "r1", status: statuses.shift(), createdAt: 2 },
				],
	);
	const source = { "package.json": "{}", "index.ts": "export {}" };

	const deployed = apps.deploy("acme", { source });
	await vi.advanceTimersByTimeAsync(2000);
	expect(await deployed).toEqual({ id: "r1", status: "active", createdAt: 2 });
	expect(calls.map((call) => call.action)).toEqual([
		"deploy",
		"releases",
		"releases",
		"releases",
	]);
	expect(calls[0].input).toEqual({ source });

	const failing = stub((call) =>
		call.action === "deploy"
			? { id: "r2", status: "building" }
			: [
					{
						id: "r2",
						status: "failed",
						error: {
							code: "install_failed",
							message: "npm install exited with code 1",
						},
						createdAt: 3,
					},
				],
	);
	const promoted = failing.apps.deploy("acme", {
		from: { app: "acme-staging", release: "r2" },
	});
	await expect(promoted).rejects.toMatchObject({
		code: "install_failed",
		message: "npm install exited with code 1",
	});
	expect(failing.calls[0].input).toEqual({
		from: { app: "acme-staging", release: "r2" },
	});
});

test("deploy gives up after ten minutes", async () => {
	const { apps } = stub((call) =>
		call.action === "deploy"
			? { id: "r1", status: "building" }
			: [{ id: "r1", status: "building", createdAt: 1 }],
	);
	const deployed = apps.deploy("acme", { source: {} });
	const outcome = expect(deployed).rejects.toMatchObject({
		code: "deploy_timeout",
	});
	await vi.advanceTimersByTimeAsync(10 * 60 * 1000 + 2000);
	await outcome;
});

const ACME = {
	id: "acme",
	url: "https://acme.apps.test",
	namespace: "dynamic-app2-acme",
	pool: "default",
	config: { env: { SECRET: "x" }, vm: { memoryMb: 512, network: "allow" } },
};

test("fetch sends the request to the app's pool as it came", async () => {
	const seen: Array<{ url: string; init: RequestInit }> = [];
	const { apps, calls } = stub(
		() => ACME,
		async (url, init) => {
			seen.push({ url, init });
			return new Response("created", {
				status: 201,
				headers: { "x-app": "1" },
			});
		},
	);

	const response = await apps.fetch(
		"acme",
		new Request("https://example.com/api/items?page=2&q=a%20b", {
			method: "POST",
			headers: {
				"X-Trace": "t1",
				Authorization: "Bearer the-users-own",
				"x-rivet-namespace": "another",
				host: "another.apps.test",
			},
			body: JSON.stringify({ name: "x" }),
		}),
	);

	expect(response.status).toBe(201);
	expect(await response.text()).toBe("created");
	expect(seen[0].url).toBe(
		"http://engine.test/fetch/dynamic-app2-acme/default/api/items?page=2&q=a%20b",
	);
	expect(seen[0].init.method).toBe("POST");
	const headers = new Headers(seen[0].init.headers);
	expect(headers.has("x-rivet-target")).toBe(false);
	expect(headers.has("x-rivet-namespace")).toBe(false);
	expect(headers.has("x-rivet-pool")).toBe(false);
	expect(headers.get("x-trace")).toBe("t1");
	// A visitor's `Host` would pick the app before the /fetch path does.
	expect(headers.has("host")).toBe(false);
	// The app gets the caller's own credential, and never the SDK's token.
	expect(headers.get("authorization")).toBe("Bearer the-users-own");
	expect(await new Response(seen[0].init.body).text()).toBe('{"name":"x"}');

	await apps.fetch("acme", new Request("https://example.com/"));
	expect(seen[1].url).toBe(
		"http://engine.test/fetch/dynamic-app2-acme/default/",
	);
	expect(seen[1].init.body).toBeUndefined();
	// Where the app is was asked once, and is asked again a minute later.
	expect(calls).toHaveLength(1);
	await vi.advanceTimersByTimeAsync(60_000);
	await apps.fetch("acme", new Request("https://example.com/"));
	expect(calls).toHaveLength(2);

	const noDomainSeen: Array<{ url: string; init: RequestInit }> = [];
	const { apps: noDomain } = stub(
		() => ({ ...ACME, url: null }),
		async (url, init) => {
			noDomainSeen.push({ url, init });
			return new Response("ok", { status: 200 });
		},
	);
	const noDomainResponse = await noDomain.fetch(
		"acme",
		new Request("https://example.com/health?ok=1"),
	);
	expect(noDomainResponse.status).toBe(200);
	expect(await noDomainResponse.text()).toBe("ok");
	expect(noDomainSeen).toHaveLength(1);
	expect(noDomainSeen[0].url).toBe(
		"http://engine.test/fetch/dynamic-app2-acme/default/health?ok=1",
	);
	expect(noDomainSeen[0].init.redirect).toBe("manual");
	expect(new Headers(noDomainSeen[0].init.headers).has("authorization")).toBe(
		false,
	);
});

test("a preview forks an app's own namespace and pool, or the one named", async () => {
	const { apps, calls } = stub(() => ACME);
	await apps.create("pr-1", {
		env: { A: "1" },
		vm: { network: "deny" },
		experimentalForkFrom: { app: "acme" },
	});
	expect(calls.map((call) => [call.actor.key[0], call.action])).toEqual([
		["acme", "get"],
		["pr-1", "create"],
	]);
	// It takes the app's VM settings, and never its environment.
	expect(calls[1].input).toEqual({
		env: { A: "1" },
		vm: { memoryMb: 512, network: "deny" },
		experimentalForkFrom: { namespace: "dynamic-app2-acme", pool: "default" },
	});

	const fork = { namespace: "production", pool: "workers" };
	await apps.create("pr-2", { experimentalForkFrom: fork });
	expect(calls[2].input).toEqual({ experimentalForkFrom: fork });
});

test("logs follow yields rows in order and resumes from the last seq", async () => {
	const row = (seq: number): LogRow => ({
		seq,
		tsMs: 1000 + seq,
		source: "node",
		stream: "stdout",
		node: "n1",
		release: "r1",
		message: `line ${seq}`,
	});
	const pages = [[row(3), row(4)], [], [row(7)]];
	const { apps, calls } = stub(() => ({ rows: pages.shift() ?? [] }));
	const stop = new AbortController();

	const seen: number[] = [];
	for await (const line of apps.logs("acme", {
		follow: true,
		afterSeq: 2,
		signal: stop.signal,
	})) {
		seen.push(line.seq);
		if (line.seq === 7) stop.abort();
	}

	expect(seen).toEqual([3, 4, 7]);
	expect(calls.map((call) => call.input)).toEqual([
		{ afterSeq: 2, waitMs: 25_000 },
		{ afterSeq: 4, waitMs: 25_000 },
		{ afterSeq: 4, waitMs: 25_000 },
	]);
	expect(calls[0].actor).toEqual({
		name: "dynamicApps.logs",
		key: ["acme"],
		create: true,
	});

	// An abort ends a read that is still waiting for a row.
	const waiting = stub(() => new Promise(() => {}));
	const cancel = new AbortController();
	const next = waiting.apps
		.logs("acme", { follow: true, signal: cancel.signal })
		[Symbol.asyncIterator]()
		.next();
	cancel.abort();
	expect(await next).toEqual({ done: true, value: undefined });
	expect(waiting.calls).toHaveLength(1);

	// Without follow the rows end at the newest one.
	const once = stub((call) => ({
		rows: (call.input as { afterSeq: number }).afterSeq === 0 ? [row(1)] : [],
	}));
	const lines: string[] = [];
	for await (const line of once.apps.logs("acme")) lines.push(line.message);
	expect(lines).toEqual(["line 1"]);
	expect(once.calls.map((call) => call.input)).toEqual([
		{ afterSeq: 0, waitMs: 0 },
		{ afterSeq: 1, waitMs: 0 },
	]);
});

test("list returns app ids from actor keys", async () => {
	const urls: string[] = [];
	const pages = [
		{
			actors: [{ key: "acme" }, { key: "acme-staging" }],
			pagination: { cursor: "c1" },
		},
		{ actors: [{ key: "zeta" }], pagination: { cursor: null } },
	];
	const { apps } = stub(undefined, async (url, init) => {
		urls.push(url);
		expect(new Headers(init.headers).get("authorization")).toBe(
			"Bearer secret",
		);
		return Response.json(pages.shift());
	});

	expect(await apps.list()).toEqual(["acme", "acme-staging", "zeta"]);
	expect(urls).toEqual([
		"http://engine.test/actors?namespace=default&name=dynamicApps.app",
		"http://engine.test/actors?namespace=default&name=dynamicApps.app&cursor=c1",
	]);
});
