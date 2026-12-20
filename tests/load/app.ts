// The app every load test deploys: a vanilla RivetKit app with one actor and
// a fetch handler. It counts the actors awake in its process and can flood its
// own output.

export type Source = Record<string, string>;

const INDEX = `import { randomUUID } from "node:crypto";
import { actor, setup } from "rivetkit";

// One per process, so a test can tell two VMs apart.
const VM = randomUUID();
const BODY = "x".repeat(1024);
const SLEEP_MS = Number(process.env.LOAD_SLEEP_MS ?? 10000);
const LINE_BYTES = 200;
const LINES_PER_WRITE = 64;

// Actors awake in this process now, and the most there ever were.
let live = 0;
let peak = 0;

const flood = { running: false, lines: 0, startedMs: 0, endedMs: 0 };

function floodLine(seq: number): string {
	const head = "flood " + seq + " ";
	return head + "x".repeat(LINE_BYTES - 1 - head.length) + "\\n";
}

// Writes 200-byte lines to stdout at bytesPerSecond for the given seconds.
function startFlood(seconds: number, bytesPerSecond: number): void {
	if (flood.running) return;
	flood.running = true;
	flood.lines = 0;
	flood.startedMs = Date.now();
	flood.endedMs = 0;
	const timer = setInterval(() => {
		const elapsed = Math.min(Date.now() - flood.startedMs, seconds * 1000);
		const due = Math.floor(((elapsed / 1000) * bytesPerSecond) / LINE_BYTES);
		// At most 50 ms of work a turn, so the process still answers requests.
		const until = Date.now() + 50;
		while (flood.lines < due && Date.now() < until) {
			const count = Math.min(LINES_PER_WRITE, due - flood.lines);
			let chunk = "";
			for (let i = 0; i < count; i++) chunk += floodLine(flood.lines + i);
			process.stdout.write(chunk);
			flood.lines += count;
		}
		if (elapsed >= seconds * 1000) {
			clearInterval(timer);
			flood.running = false;
			flood.endedMs = Date.now();
		}
	}, 5);
}

const counter = actor({
	state: { count: 0 },
	options: { sleepTimeout: SLEEP_MS },
	onWake: () => {
		live += 1;
		peak = Math.max(peak, live);
	},
	onSleep: (c) => {
		live -= 1;
		console.log("slept " + c.key.join("/") + " " + Date.now());
	},
	actions: {
		increment: (c): number => {
			c.state.count += 1;
			return c.state.count;
		},
		info: (c) => ({
			node: process.env.RIVET_ENVOY_KEY,
			count: c.state.count,
			live,
			peak,
		}),
		// The JavaScript heap of this process, which every actor of the node shares.
		memory: () => {
			const usage = process.memoryUsage();
			const mb = (bytes: number) => Math.round((bytes / 1048576) * 10) / 10;
			return {
				heapUsedMb: mb(usage.heapUsed),
				heapTotalMb: mb(usage.heapTotal),
				externalMb: mb(usage.external),
				rssMb: mb(usage.rss),
			};
		},
		flood: (_c, seconds: number, bytesPerSecond: number) => {
			startFlood(seconds, bytesPerSecond);
			return true;
		},
		floodStatus: () => flood,
	},
});

setup({
	use: { counter },
	fetch: () => new Response(BODY, { headers: { "x-vm": VM } }),
}).start();
`;

export function loadApp(): Source {
	return {
		"package.json": JSON.stringify({
			name: "load-app",
			private: true,
			type: "module",
			dependencies: { rivetkit: "3.1.2" },
		}),
		"src/index.ts": INDEX,
	};
}
