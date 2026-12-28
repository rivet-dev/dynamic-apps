import { expect, test } from "vitest";
import { cleanUp, services, unique, waitFor } from "./helpers.ts";

test("a vm's output reaches the app's logs through its log sink", async () => {
	const appId = unique("logs");
	const logs = services["dynamicApps.logs"].getOrCreate([appId]);
	const vm = services.agentOS.getOrCreate([unique("e2e-logs-vm")], {
		createWithInput: {
			config: {
				logSink: {
					actor: { name: "dynamicApps.logs", key: [appId] },
					action: "append",
					labels: { source: "node", node: "n1", release: "r1" },
				},
			},
		},
	});
	try {
		await vm.v1.process.spawn({
			command: "sh",
			args: ["-c", "echo one; echo two >&2; printf 'three\\r\\nfour\\n'"],
		});
		const rows = await waitFor("four log rows", 60_000, async () => {
			const { rows } = await logs.read({ afterSeq: 0 });
			return rows.length >= 4 && rows;
		});
		expect(rows.map((row: any) => row.message).sort()).toEqual([
			"four",
			"one",
			"three",
			"two",
		]);
		const two = rows.find((row: any) => row.message === "two");
		expect(two).toMatchObject({
			source: "node",
			stream: "stderr",
			node: "n1",
			release: "r1",
		});
		expect(Number(two.tsMs)).toBeGreaterThan(Date.now() - 120_000);

		// A reader that waits gets the next line when the VM prints it.
		const last = Math.max(...rows.map((row: any) => Number(row.seq)));
		const waiting = logs.read({ afterSeq: last, waitMs: 20_000 });
		await vm.v1.process.spawn({ command: "sh", args: ["-c", "echo later"] });
		const next = await waiting;
		expect(next.rows.map((row: any) => row.message)).toEqual(["later"]);
	} finally {
		await cleanUp(
			() => vm.v1.vm.lease({ ttlMs: 0 }),
			() => logs.destroy(),
		);
	}
});
