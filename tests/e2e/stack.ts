// Starts the Engine and Services binaries under test on loopback ports. The
// binaries are named by DYNAMIC_APPS_E2E_ENGINE_BINARY and
// DYNAMIC_APPS_E2E_SERVICES_BINARY. Services keeps built releases in the S3
// bucket the five DYNAMIC_APPS_TEMP_S3_* variables name.
import { type ChildProcess, spawn } from "node:child_process";
import {
	closeSync,
	mkdirSync,
	openSync,
	readdirSync,
	readFileSync,
	writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

export interface Stack {
	/** Holds the logs, the Engine's data and the VMs' temporary files. */
	dir: string;
	/** The Engine. */
	endpoint: string;
	/** The Engine's admin token. */
	token: string;
	servicesUrl: string;
	port: number;
	/** Packages a build installs from a tarball URL and not from npm. */
	npmOverrides: Record<string, string>;
}

/** The domain whose subdomains are the apps. */
export const APPS_DOMAIN = "apps.localhost";

/** A namespace no app made, which Services is set up to fork previews from. */
export const PLAIN_NAMESPACE = "production";

const MARKER = "DYNAMIC_APPS_E2E_STACK";

export function describeStack(dir: string): Stack {
	const port = Number(process.env.DYNAMIC_APPS_E2E_PORT ?? 27420);
	return {
		dir,
		endpoint: `http://127.0.0.1:${port}`,
		token: "e2e-admin-token",
		servicesUrl: `http://127.0.0.1:${port + 2}`,
		port,
		npmOverrides: {},
	};
}

/**
 * TEMP: Services keeps built releases in an S3 bucket, so a run needs an S3
 * server, such as a local MinIO, and these five settings. Services reads them
 * from its environment, which is this process's.
 */
function requireReleaseStore(): void {
	const missing = [
		"ENDPOINT",
		"REGION",
		"BUCKET",
		"ACCESS_KEY_ID",
		"SECRET_ACCESS_KEY",
	]
		.map((name) => `DYNAMIC_APPS_TEMP_S3_${name}`)
		.filter((name) => !process.env[name]);
	if (missing.length > 0) {
		throw new Error(
			`set ${missing.join(", ")} to an S3 bucket for built releases to run the end-to-end tests`,
		);
	}
}

function binary(name: string): string {
	const path = process.env[name];
	if (!path) throw new Error(`set ${name} to run the end-to-end tests`);
	return path;
}

function launch(
	stack: Stack,
	name: string,
	bin: string,
	args: string[],
	env: Record<string, string>,
): ChildProcess {
	// The log is the child's own file, so it keeps logging if this process ends.
	const log = openSync(join(stack.dir, `${name}.log`), "a");
	const child = spawn(bin, args, {
		env: { ...process.env, ...env, [MARKER]: String(stack.port) },
		stdio: ["ignore", log, log],
		// Its own process group, so the test runner's exit does not signal it.
		detached: true,
	});
	closeSync(log);
	child.unref();
	writeFileSync(join(stack.dir, `${name}.pid`), String(child.pid));
	return child;
}

export function readLog(stack: Stack, name: "engine" | "services"): string {
	return readFileSync(join(stack.dir, `${name}.log`), "utf8");
}

export async function waitFor<T>(
	what: string,
	timeoutMs: number,
	check: () => Promise<T | undefined | false | null> | T | undefined | false,
	intervalMs = 250,
): Promise<T> {
	const deadline = Date.now() + timeoutMs;
	let lastError: unknown;
	for (;;) {
		try {
			const value = await check();
			if (value !== undefined && value !== false && value !== null) {
				return value;
			}
		} catch (error) {
			lastError = error;
		}
		if (Date.now() > deadline) {
			throw new Error(`timed out after ${timeoutMs} ms waiting for ${what}`, {
				cause: lastError,
			});
		}
		await sleep(intervalMs);
	}
}

export async function startEngine(stack: Stack): Promise<void> {
	const data = join(stack.dir, "engine");
	mkdirSync(join(data, "logs"), { recursive: true });
	const config = join(data, "config.json");
	writeFileSync(
		config,
		JSON.stringify({
			pegboard: { http: { domains: [APPS_DOMAIN] } },
			topology: {
				datacenter_label: 1,
				datacenters: {
					default: {
						datacenter_label: 1,
						is_leader: true,
						public_url: stack.endpoint,
						peer_url: `http://127.0.0.1:${stack.port + 1}`,
					},
				},
			},
		}),
	);
	const child = launch(
		stack,
		"engine",
		binary("DYNAMIC_APPS_E2E_ENGINE_BINARY"),
		["--config", config],
		{
			RIVET__AUTH__ADMIN_TOKEN: stack.token,
			RIVET__GUARD__HOST: "127.0.0.1",
			RIVET__GUARD__PORT: String(stack.port),
			RIVET__API_PEER__HOST: "127.0.0.1",
			RIVET__API_PEER__PORT: String(stack.port + 1),
			RIVET__METRICS__HOST: "127.0.0.1",
			RIVET__METRICS__PORT: String(stack.port + 10),
			RIVET__STORAGE__LOG_DIRECTORY: join(data, "logs"),
			RIVET__OBJECT_STORAGE__PRIMARY__FILE_SYSTEM__PATH: join(data, "objects"),
			RIVET__STORAGE__AUTO_PROVISION_PARTITIONS: "1",
			RIVET__STORAGE__BALANCING__ENABLED: "false",
			RIVET__STORAGE__LOG_SHARD__MAX_DISK_BYTES: String(4 * 1024 ** 3),
			RIVET__STORAGE__COLD_STORE__DISK_CACHE_BYTES: "0",
		},
	);
	await waitFor("the Engine to answer /health", 120_000, async () => {
		if (child.exitCode !== null || child.signalCode !== null) {
			throw new Error(
				`the Engine exited:\n${readLog(stack, "engine").slice(-4000)}`,
			);
		}
		return (await fetch(`${stack.endpoint}/health`)).ok;
	});
}

/** Starts Services and waits until it serves actors. */
export async function startServices(
	stack: Stack,
	env: Record<string, string> = {},
): Promise<ChildProcess> {
	requireReleaseStore();
	const tmp = join(stack.dir, "tmp");
	mkdirSync(tmp, { recursive: true });
	const cache =
		process.env.DYNAMIC_APPS_E2E_CACHE ?? join(import.meta.dirname, ".cache");
	mkdirSync(cache, { recursive: true });
	const logged = readLogLength(stack);
	const child = launch(
		stack,
		"services",
		binary("DYNAMIC_APPS_E2E_SERVICES_BINARY"),
		["start"],
		{
			RIVET_ENDPOINT: stack.endpoint,
			RIVET_NAMESPACE: "default",
			RIVET_TOKEN: stack.token,
			HOST: "127.0.0.1",
			PORT: String(stack.port + 2),
			RUST_LOG: "info",
			AGENTOS_LOG: "info",
			// The software a VM downloads is kept between runs.
			XDG_CACHE_HOME: cache,
			// VMs leave their temporary files here, and the stack's folder is deleted.
			TMPDIR: tmp,
			DYNAMIC_APPS_HTTP_URL: `http://${APPS_DOMAIN}:${stack.port}`,
			DYNAMIC_APPS_EXPERIMENTAL_FORK_NAMESPACES: PLAIN_NAMESPACE,
			DYNAMIC_APPS_NPM_OVERRIDES: JSON.stringify(stack.npmOverrides),
			...env,
		},
	);
	await waitFor("Services to connect to the Engine", 120_000, () => {
		if (child.exitCode !== null || child.signalCode !== null) {
			throw new Error(
				`Services exited:\n${readLog(stack, "services").slice(-4000)}`,
			);
		}
		return readLog(stack, "services")
			.slice(logged)
			.includes("websocket connected");
	});
	return child;
}

function readLogLength(stack: Stack): number {
	try {
		return readLog(stack, "services").length;
	} catch {
		return 0;
	}
}

/** The process `startServices` started last. */
export function servicesPid(stack: Stack): number {
	return Number(readFileSync(join(stack.dir, "services.pid"), "utf8"));
}

export function isRunning(pid: number): boolean {
	try {
		process.kill(pid, 0);
		// A process that exited but was not reaped still takes signals.
		const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
		return stat.slice(stat.lastIndexOf(")") + 2).split(" ")[0] !== "Z";
	} catch {
		return false;
	}
}

/** Signals Services and waits for it to exit. Returns how long that took. */
export async function stopServices(
	stack: Stack,
	signal: NodeJS.Signals,
	timeoutMs = 60_000,
): Promise<number> {
	const pid = servicesPid(stack);
	const started = Date.now();
	process.kill(pid, signal);
	await waitFor(
		`Services to exit on ${signal}`,
		timeoutMs,
		() => !isRunning(pid),
		50,
	);
	return Date.now() - started;
}

/** The live processes a stack on this port started, and their children. */
export function stackPids(port: number): number[] {
	const marker = `${MARKER}=${port}`;
	const pids: number[] = [];
	for (const entry of readdirSync("/proc")) {
		if (!/^\d+$/.test(entry)) continue;
		try {
			const environ = readFileSync(`/proc/${entry}/environ`, "utf8");
			if (environ.split("\0").includes(marker) && isRunning(Number(entry))) {
				pids.push(Number(entry));
			}
		} catch {
			// Not ours to read, or it exited during the scan.
		}
	}
	return pids;
}

/** Kills every process a stack on this port started, and their children. */
export function killStack(port: number): void {
	const marker = `${MARKER}=${port}`;
	for (const entry of readdirSync("/proc")) {
		if (!/^\d+$/.test(entry)) continue;
		try {
			const environ = readFileSync(`/proc/${entry}/environ`, "utf8");
			if (environ.split("\0").includes(marker)) {
				process.kill(Number(entry), "SIGKILL");
			}
		} catch {
			// Not ours to read, or it exited during the scan.
		}
	}
}
