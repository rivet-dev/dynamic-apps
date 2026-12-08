// A node is replaced before its token ends: 23 hours after it was booted,
// an hour before the token's 24. Services runs here with that age set to 45
// seconds, so the replacement of an app's nodes is seen on a live stack.
import { afterAll, beforeAll, expect, test } from "vitest";
import {
	appClient,
	appStatus,
	cleanUp,
	createApp,
	type Loose,
	nodeVms,
	poolNodes,
	stack,
	type TestApp,
	waitFor,
} from "./helpers.ts";
import { startServices, stopServices } from "./stack.ts";

const HINT = 8;
const REPLACE_AGE_MS = 45_000;

let fixture: TestApp;
let client: Loose;

beforeAll(async () => {
	// The settings are read when Services starts.
	await stopServices(stack, "SIGTERM");
	await startServices(stack, {
		DYNAMIC_APPS_EXPERIMENTAL_NODE_ACTOR_HINT: String(HINT),
		DYNAMIC_APPS_EXPERIMENTAL_MAX_NODES: "3",
		DYNAMIC_APPS_NODE_REPLACE_AGE_MS: String(REPLACE_AGE_MS),
	});
	fixture = await createApp();
	client = appClient(fixture.namespace);
});

afterAll(async () => {
	await cleanUp(
		() => fixture.app.delete(),
		// The files after this one run with the defaults again.
		() => stopServices(stack, "SIGTERM"),
		() => startServices(stack),
	);
});

function ready(status: any): string[] {
	return status.nodes
		.filter((node: any) => node.state === "ready")
		.map((node: any) => node.id);
}

test("each node that reaches the age is replaced by a new node while the actors are called", async () => {
	// Sixteen awake actors on two nodes.
	const keys = Array.from({ length: 16 }, (_, index) => `k${index}`);
	const touch = (count: number) =>
		Promise.all(
			keys
				.slice(0, count)
				.map((key) => client.counter.getOrCreate([key]).info()),
		);
	const born = Date.now();
	await touch(10);
	const first = await waitFor(
		"two ready nodes",
		60_000,
		async () => {
			await touch(10);
			const nodes = ready(await appStatus(fixture.app));
			return nodes.length === 2 && nodes;
		},
		500,
	);
	await touch(16);

	// Every actor is called again and again while the nodes are replaced.
	const calls: Array<{ node: string; failed: boolean }> = [];
	let calling = true;
	const caller = (async () => {
		for (let turn = 0; calling; turn++) {
			const call = client.counter
				.get([keys[turn % keys.length]])
				.info()
				.then(
					(info: any) => calls.push({ node: info.node, failed: false }),
					() => calls.push({ node: "", failed: true }),
				);
			if (turn % 4 === 3) await call;
		}
	})();
	let replaced: string[];
	try {
		// The app looks at its nodes' ages when it renews their leases, every
		// thirty seconds. Each old node stays until the node that replaces it
		// is connected, then drains, and its actors wake on the new nodes.
		replaced = await waitFor(
			"two new ready nodes and no old one",
			180_000,
			async () => {
				const status = await appStatus(fixture.app);
				return (
					ready(status).length >= 2 &&
					status.nodes.every((node: any) => !first.includes(node.id)) &&
					ready(status)
				);
			},
			500,
		);
		// No node went before it was that old.
		expect(Date.now() - born).toBeGreaterThan(REPLACE_AGE_MS);
		// The actors moved: each answers from a node that is not an old one.
		await waitFor(
			"every actor to answer from a new node",
			60_000,
			async () => {
				const infos = await touch(16);
				return infos.every((info: any) => !first.includes(info.node));
			},
			1000,
		);
	} finally {
		calling = false;
		await caller;
	}
	// A call that is in an old node when its actor is moved off it can fail:
	// the Engine does not send such a call again. Almost none is.
	expect(calls.length).toBeGreaterThan(100);
	const failed = calls.filter((call) => call.failed).length;
	console.log(
		`${failed} of ${calls.length} calls failed during the replacement`,
	);
	expect(
		failed,
		`${failed} of ${calls.length} calls failed`,
	).toBeLessThanOrEqual(Math.ceil(calls.length / 50));
	// The old nodes left the pool, and their VMs are gone.
	const listed = (await poolNodes(fixture.namespace)).map((node) => node.key);
	expect(listed.filter((node) => first.includes(node))).toEqual([]);
	await waitFor("the old nodes' VMs to be gone", 60_000, async () => {
		const vms = await nodeVms(fixture.id);
		return vms.every((vm) => !first.some((node) => vm.endsWith(node)));
	});
	expect(replaced.length).toBeGreaterThanOrEqual(2);
});
