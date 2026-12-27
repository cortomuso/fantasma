#!/usr/bin/env bash
# Adds the package to an empty project, then runs the check and the code of the README against the mock.
set -euo pipefail
cd "$(dirname "$0")"

exec {mock}< <(exec node ../../mock.mjs)
mock_pid=$!
app=$(mktemp -d)
trap 'kill "$mock_pid"; rm -rf "$app"' EXIT
read -r url <&"$mock"

mkdir -p "$app"/{repository,src/main/kotlin}
../pack.sh "$app/repository"
cp -r ../gradle ../gradle.properties settings.gradle.kts "$app"
cp Check.kt "$app/src/main/kotlin"
readme=$(sed -n '/^```kotlin$/,/^```$/{/^```/!p}' ../README.md | sed "s|https://fantasma.example|$url/today|")
{
  grep '^import ' <<< "$readme" | sort -u
  echo 'suspend fun main() {'
  grep -v '^import ' <<< "$readme"
  echo 'kotlin.system.exitProcess(0)'
  echo '}'
} > "$app/src/main/kotlin/Readme.kt"
version=$(basename "$(dirname "$(find "$app/repository" -name '*.pom')")")
{
  cat build.gradle.kts
  echo 'dependencies {'
  grep '^implementation(' ../README.md | sed "s/VERSION/$version/"
  echo '}'
} > "$app/build.gradle.kts"

gradle --quiet --project-dir "$app" installDist
for java in "$OLDEST_JAVA" java; do
  "$java" -version
  "$java" -cp "$app/build/install/check/lib/*" CheckKt "$url"
  "$java" -cp "$app/build/install/check/lib/*" ReadmeKt
done
