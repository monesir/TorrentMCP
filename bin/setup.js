#!/usr/bin/env node
"use strict";

// Compatibility entry point for existing source-checkout instructions.
const { run } = require("../npm/bin/torrentx.js");
const args = process.argv.slice(2);
run(args[0] === "setup" ? args : ["setup", ...args]);
