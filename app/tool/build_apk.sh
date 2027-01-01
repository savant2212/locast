#!/bin/sh
# Build a sideloadable locast APK (android-app design.md Decision 9).
#
# Usage: app/tool/build_apk.sh [debug|release]   (default: debug)
#
# Self-contained: falls back to the Homebrew toolchain locations installed
# for this project (OpenJDK 17 keg, Android SDK in ~/Library/Android/sdk)
# when JAVA_HOME / ANDROID_HOME are not already set. Release builds are
# debug-signed by the template until a release keystore is provisioned.
set -eu

VARIANT="${1:-debug}"
case "$VARIANT" in
  debug|release) ;;
  *) echo "usage: $0 [debug|release]" >&2; exit 2 ;;
esac

cd "$(dirname "$0")/.."

export JAVA_HOME="${JAVA_HOME:-/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home}"
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Library/Android/sdk}"

flutter build apk "--$VARIANT"

APK="$(pwd)/build/app/outputs/flutter-apk/app-$VARIANT.apk"
echo "APK: $APK"
echo "install: adb install -r \"$APK\""