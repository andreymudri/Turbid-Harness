// After an install on Linux: puts the binary in the launcher's place, so turbid starts without
// Node. Windows starts programs through npm's own .cmd file and keeps the launcher. Anything
// that fails here leaves the launcher, which works too.
"use strict";
const fs = require("fs");
const path = require("path");

if (process.platform !== "win32") {
  const bin = path.join(__dirname, "bin");
  const native = path.join(bin, `${process.platform}-${process.arch}`, "turbid");
  const fresh = path.join(bin, ".turbid-new");
  try {
    fs.rmSync(fresh, { force: true });
    fs.linkSync(native, fresh);
    fs.renameSync(fresh, path.join(bin, "turbid"));
  } catch {
    fs.rmSync(fresh, { force: true });
  }
}
