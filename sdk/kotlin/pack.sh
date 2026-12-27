#!/usr/bin/env bash
# pack.sh <folder>: builds the package and puts it in the folder, which becomes a Maven repository.
set -euo pipefail
folder=$(realpath "$1")
cd "$(dirname "$0")"

../generate.sh kotlin
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' ../../Cargo.toml)
gradle --quiet -Pversion="$version" -Prepository="$folder" publish
