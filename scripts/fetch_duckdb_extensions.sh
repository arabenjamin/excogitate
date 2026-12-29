#!/usr/bin/env bash
# Downloads the DuckDB extensions the store and the data lake load, into a
# fixed directory: `fts` for both, `ducklake` and `postgres_scanner` for the
# lake. Safe to re-run. Each is pinned by SHA-256, and DuckDB checks its
# signature when it loads it. The version must match the one linked in
# crates/store-duckdb (a test checks); new hashes come with a new version.
set -euo pipefail

DUCKDB_VERSION=v2.0.0
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
target=${1:-"$root/.cache/duckdb-extensions"}

case "$(uname -s)/$(uname -m)" in
  Linux/x86_64) platform=linux_amd64 ;;
  Linux/aarch64) platform=linux_arm64 ;;
  Darwin/arm64) platform=osx_arm64 ;;
  Darwin/x86_64) platform=osx_amd64 ;;
  *) echo "fetch_duckdb_extensions: unsupported platform $(uname -sm)" >&2; exit 1 ;;
esac

# The unpacked files' hashes, one a line, as sha256sum prints them.
hashes='
4b497cf95d768004d34a97e7098d33f687e994dc523945948c321af25061b39b  linux_amd64.ducklake
d0236578d3758b689c871957ce8654b629b11c8008f7789054a526446c6bf8a3  linux_amd64.fts
39e661c5cfb678c9472f5acd88235f84f3ef4126e7444c7c8a01214d9b291601  linux_amd64.postgres_scanner
cfbcc71196d1e7b37e55ea25aeea9a46ae1c05ac1366f2fc760db5a0c9448356  linux_arm64.ducklake
b96ab6ec6b657175ab0c5ea3b6baf2ff1636de22a3ab173762f16f5aaa82ca6b  linux_arm64.fts
822cb8a5d336416ff5705a309d2dc99b3fd20e98e019e8c60bd3d6507ea5ceec  linux_arm64.postgres_scanner
16d3c496d4c7924d1b28bfc30cafd54f35074060c460e800580bc5a02c68e9fd  osx_amd64.ducklake
25b271e34fd6e9388fb649654824ce48d1b85f9cd8c1aacf031d43230553b7d9  osx_amd64.fts
c49d3bf088cc4f0782a9b10d8914462e2246dda983de645b00e54e21561ed1d1  osx_amd64.postgres_scanner
78736bf48c045548444dd31ce8e5176dfbcb8df4eb58d8518ce93cb40c3a39bc  osx_arm64.ducklake
d62cb8678763117e7cd2f5e7825ff97836f31d7d948c28fceb8fe300806bd5ac  osx_arm64.fts
679573480436252e527d8d3f3848aee74adebbe08918fb2c34d21d8fa252e765  osx_arm64.postgres_scanner
'

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

directory="$target/$DUCKDB_VERSION/$platform"
mkdir -p "$directory"
for extension in fts ducklake postgres_scanner; do
  file="$directory/$extension.duckdb_extension"
  want=$(awk -v name="$platform.$extension" '$2 == name { print $1 }' <<< "$hashes")
  if [[ ! -s $file || $(sha256 "$file") != "$want" ]]; then
    url="https://extensions.duckdb.org/$DUCKDB_VERSION/$platform/$extension.duckdb_extension.gz"
    curl --fail --silent --show-error --location "$url" | gunzip > "$file.partial"
    got=$(sha256 "$file.partial")
    if [[ $got != "$want" ]]; then
      echo "fetch_duckdb_extensions: $platform/$extension is $got, not the pinned $want" >&2
      rm "$file.partial"
      exit 1
    fi
    mv "$file.partial" "$file"
  fi
done
