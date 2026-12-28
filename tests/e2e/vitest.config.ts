import { fileURLToPath } from "node:url";
import { defineConfig } from "vitest/config";

export default defineConfig({
	resolve: {
		alias: {
			// The SDK's source, so a run needs no build.
			"@rivet-dev/dynamic-apps": fileURLToPath(
				new URL("../../packages/dynamic-apps/src/index.ts", import.meta.url),
			),
		},
	},
	test: {
		include: ["*.test.ts"],
		globalSetup: ["./global-setup.ts"],
		// One Engine and one Services process serve every file.
		fileParallelism: false,
		testTimeout: 300_000,
		hookTimeout: 300_000,
		teardownTimeout: 60_000,
	},
});
