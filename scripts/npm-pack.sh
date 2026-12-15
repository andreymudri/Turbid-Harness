#!/usr/bin/env bash
# Packs the npm package @andreymudri/turbid around a built turbid binary.
#
#   scripts/npm-pack.sh <turbid-binary> <out-dir>
#
# The version comes from the workspace Cargo.toml; npm/package.json is the template. Prints
# the path of the tarball it wrote.
set -euo pipefail

if [ $# -ne 2 ]; then
  echo "usage: $0 <turbid-binary> <out-dir>" >&2
  exit 2
fi
binary=$1
out=$2
root="$(cd "$(dirname "$0")/.." && pwd)"

version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$root/Cargo.toml")
if [ -z "$version" ]; then
  echo "could not read the workspace version from Cargo.toml" >&2
  exit 1
fi
if [ ! -x "$binary" ]; then
  echo "$binary is not an executable" >&2
  exit 1
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/bin" "$out"
node -e '
  const fs = require("fs");
  const [src, dst, version] = process.argv.slice(1);
  const pkg = JSON.parse(fs.readFileSync(src, "utf8"));
  pkg.version = version;
  fs.writeFileSync(dst, JSON.stringify(pkg, null, 2) + "\n");
' "$root/npm/package.json" "$stage/package.json" "$version"
install -m 755 "$binary" "$stage/bin/turbid"
cp "$root/README.md" "$root/LICENSE" "$stage/"

out=$(cd "$out" && pwd)
tarball=$(cd "$stage" && npm pack --silent --pack-destination "$out")
echo "$out/$tarball"
