import {
	copyFileSync,
	mkdirSync,
	mkdtempSync,
	realpathSync,
	rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { TestProject } from "vitest/node";
import {
	describeStack,
	killStack,
	type Stack,
	startEngine,
	startServices,
} from "./stack.ts";
import { serveTarballs } from "./tarballs.ts";

declare module "vitest" {
	export interface ProvidedContext {
		stack: Stack;
	}
}

export default async function setup(project: TestProject) {
	const dir = realpathSync(mkdtempSync(join(tmpdir(), "dynamic-apps-e2e-")));
	const stack = describeStack(dir);
	// A run that was killed leaves its processes on the same ports.
	killStack(stack.port);
	let closeTarballs = () => {};
	const stop = () => {
		killStack(stack.port);
		closeTarballs();
		// The logs outlive the stack's folder, for a failed run.
		const logs = join(import.meta.dirname, ".logs", String(stack.port));
		mkdirSync(logs, { recursive: true });
		for (const name of ["engine.log", "services.log"]) {
			try {
				copyFileSync(join(dir, name), join(logs, name));
			} catch {
				// The process never started.
			}
		}
		if (process.env.DYNAMIC_APPS_E2E_KEEP !== "1") {
			rmSync(dir, { recursive: true, force: true });
		}
	};
	try {
		const tarballs = await serveTarballs(join(dir, "tarballs"), stack.port + 3);
		closeTarballs = tarballs.close;
		stack.npmOverrides = tarballs.overrides;
		await startEngine(stack);
		await startServices(stack);
	} catch (error) {
		stop();
		throw error;
	}
	project.provide("stack", stack);
	return stop;
}
