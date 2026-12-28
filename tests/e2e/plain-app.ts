// A RivetKit node that Dynamic Apps knows nothing about, run as an ordinary
// process: the stand-in for a production namespace that a preview is made of.
// Its actor has the test app's name, so the test app runs the copies.
import { actor, setup } from "rivetkit";

const counter = actor({
	state: { count: 0, slept: 0 },
	options: { sleepTimeout: 2000 },
	actions: {
		increment: (c, by: number = 1): number => {
			c.state.count += by;
			return c.state.count;
		},
		info: (c) => ({ count: c.state.count, version: "production" }),
	},
});

setup({ use: { counter } }).start();
