#!/usr/bin/env node
// Starts the turbid binary of this platform. On Linux, install.js puts the binary itself in
// this file's place, so this runs only on Windows and where npm skipped the install script.
"use strict";
const { spawn } = require("child_process");
const os = require("os");
const path = require("path");

const exe = path.join(
  __dirname,
  `${process.platform}-${process.arch}`,
  process.platform === "win32" ? "turbid.exe" : "turbid",
);
const args = process.argv.slice(2);

// Node 23.11 and later can become the program, where the system has exec.
if (process.platform !== "win32" && typeof process.execve === "function") {
  try {
    process.execve(exe, [exe, ...args], process.env);
  } catch {
    // Started as a child below.
  }
}

// The terminal sends these to turbid too, which decides what they mean.
for (const signal of ["SIGINT", "SIGBREAK", "SIGQUIT"]) {
  try {
    process.on(signal, () => {});
  } catch {
    // Not a signal here.
  }
}
const child = spawn(exe, args, { stdio: "inherit" });
for (const signal of ["SIGTERM", "SIGHUP"]) {
  process.on(signal, () => {
    // Windows ends a closed console's programs itself; a kill here would cut turbid short.
    if (process.platform !== "win32") child.kill(signal);
  });
}
child.on("error", (e) => {
  console.error(`turbid: could not start ${exe}: ${e.message}`);
  process.exit(1);
});
child.on("exit", (code, signal) => {
  process.exit(signal ? 128 + (os.constants.signals[signal] || 0) : code);
});
