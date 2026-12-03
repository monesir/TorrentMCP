"use strict";

const {spawn} = require("node:child_process");
const {join} = require("node:path");

const server = spawn(join(__dirname, "torrentx.exe"), ["mcp"], {
  cwd: __dirname,
  stdio: "inherit",
  windowsHide: true,
});
server.on("error", error => {
  console.error("TorrentX MCP could not start:", error.message);
  process.exitCode = 1;
});
server.on("exit", code => { process.exitCode = code ?? 1; });
