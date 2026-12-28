#!/usr/bin/env node
import { run } from "./deploy.js";

process.exitCode = await run(process.argv.slice(2), process.env);
