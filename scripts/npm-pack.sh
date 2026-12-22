#!/usr/bin/env bash
# Packs the npm package @andreymudri/turbid around the built turbid binaries.
#
#   scripts/npm-pack.sh <linux-x64-binary> <windows-x64-binary> <out-dir>
#
# The version comes from the workspace Cargo.toml; npm/package.json is the template. Prints
# the path of the tarball it wrote.
set -euo pipefail

if [ $# -ne 3 ]; then
  echo "usage: $0 <linux-x64-binary> <windows-x64-binary> <out-dir>" >&2
  exit 2
fi
linux=$1
windows=$2
out=$3
root="$(cd "$(dirname "$0")/.." && pwd)"

version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$root/Cargo.toml")
if [ -z "$version" ]; then
  echo "could not read the workspace version from Cargo.toml" >&2
  exit 1
fi
# The first bytes, not the mode: a binary that came through a CI artifact has lost its mode.
if [ "$(head -c 4 "$linux" | od -An -tx1 | tr -d ' \n')" != 7f454c46 ]; then
  echo "$linux is not a Linux program" >&2
  exit 1
fi
if [ "$(head -c 2 "$windows")" != MZ ]; then
  echo "$windows is not a Windows program" >&2
  exit 1
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/bin/linux-x64" "$stage/bin/win32-x64" "$out"
node -e '
  const fs = require("fs");
  const [src, dst, version] = process.argv.slice(1);
  const pkg = JSON.parse(fs.readFileSync(src, "utf8"));
  pkg.version = version;
  fs.writeFileSync(dst, JSON.stringify(pkg, null, 2) + "\n");
' "$root/npm/package.json" "$stage/package.json" "$version"
install -m 755 "$root/npm/turbid.js" "$stage/bin/turbid"
install -m 755 "$linux" "$stage/bin/linux-x64/turbid"
install -m 755 "$windows" "$stage/bin/win32-x64/turbid.exe"
cp "$root/npm/install.js" "$stage/"
cp "$root/README.md" "$root/LICENSE" "$stage/"

out=$(cd "$out" && pwd)
tarball=$(cd "$stage" && npm pack --silent --pack-destination "$out")
echo "$out/$tarball"
