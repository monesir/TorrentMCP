#!/usr/bin/env node
"use strict";

// Keep one installer: the portable release launcher verifies the pinned ZIP
// before calling the native, cross-agent setup command.
const { spawn } = require("node:child_process");
const path = require("node:path");

const args = process.argv.slice(2);
if (args[0] !== "setup") args.unshift("setup");
const child = spawn(process.execPath, [path.join(__dirname, "../npm/bin/torrentx.js"), ...args], {
  stdio: "inherit",
  windowsHide: true,
});
child.on("error", (error) => {
  process.stderr.write(`torrentx setup: ${error.message}\n`);
  process.exit(1);
});
child.on("exit", (code, signal) => process.exit(code ?? (signal ? 1 : 0)));
