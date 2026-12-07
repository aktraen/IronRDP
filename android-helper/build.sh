#!/bin/sh
# Builds aktraen-phone-helper.jar (classes.dex inside), run on the phone with app_process.
#   ANDROID_JAR=<platform android.jar, API 30>  D8=<build-tools d8>  sh build.sh [out.jar]
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${1:-$HERE/aktraen-phone-helper.jar}
: "${ANDROID_JAR:?path to android.jar (API 30)}"
: "${D8:?path to d8 (build-tools 34)}"
mkdir -p "$(dirname "$OUT")"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/classes" "$WORK/dex"
javac --release 8 -cp "$ANDROID_JAR" -d "$WORK/classes" $(find "$HERE/src" -name '*.java')
"$D8" --release --min-api 30 --lib "$ANDROID_JAR" --output "$WORK/dex" $(find "$WORK/classes" -name '*.class')
(cd "$WORK/dex" && jar cfM "$OUT" classes.dex)
echo "built $OUT"
