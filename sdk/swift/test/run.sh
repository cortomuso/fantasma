#!/usr/bin/env bash
# Runs the check and the code of the README against the mock.
set -euo pipefail
cd "$(dirname "$0")"

exec {mock}< <(exec node ../../mock.mjs)
# shellcheck disable=SC2064
trap "kill $!" EXIT
read -r url <&"$mock"

mkdir -p Sources/Readme
{
  # Only Foundation on Linux keeps URLRequest in a module of its own.
  echo 'import FoundationNetworking'
  sed -n '/^```swift$/,/^```$/{/^```/!p}' ../README.md | sed "s|https://fantasma.example|$url/today|"
} > Sources/Readme/main.swift
swift build
bin=$(swift build --show-bin-path)
"$bin/Check" "$url"
"$bin/Readme"
