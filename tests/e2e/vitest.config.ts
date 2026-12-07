import { defineConfig } from "vitest/config";

export default defineConfig({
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
