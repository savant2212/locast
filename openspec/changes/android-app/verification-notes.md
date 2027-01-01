# Verification Notes — android-app

## 1.1 — Scaffold + build (2027-01-01)

Toolchain installed for this change:

- OpenJDK 17.0.21.1 (brew `openjdk@17`, keg-only; `JAVA_HOME=
  /opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home`)
- Flutter 3.50.1 stable / Dart 3.14.0 (brew cask `flutter` →
  `/opt/homebrew/share/flutter`)
- Android SDK at `~/Library/Android/sdk`: platform-tools,
  `platforms;android-36`, `build-tools;36.0.0`, licenses accepted
  (cmdline-tools via brew cask)

Gatekeeper incident (toolchain, not app): brew-extracted binaries
carried `com.apple.quarantine` and were SIGKILLed by the kernel —
the cmdline-tools `android` binary (`Killed: 9`) and 23,301 files
under the Flutter tree including `dartaotruntime` (symptom:
`kernel_snapshot_program failed: Exception` with no message, because
the frontend server was killed mid-spawn). Fixed with `xattr -dr
com.apple.quarantine` on both trees; user spotted the dartaotruntime
case.

Scaffold:

- `flutter create --org so.savant --project-name locast --platforms
  android app` → namespace/applicationId `so.savant.locast`.
- minSdk 30 set explicitly in `app/android/app/build.gradle.kts`
  (design D1: Android 11 = current Auto floor + passkey-backport
  headroom); compileSdk/targetSdk 36 (template latest);
  `app/android/local.properties` written (gitignored).
- `app/tool/build_apk.sh`: self-contained debug/release APK build
  script (exports JAVA_HOME/ANDROID_HOME fallbacks).

Gate evidence:

- `flutter pub get`; `flutter analyze`: **No issues found**.
- `flutter build apk --debug`: ✓ Built
  `build/app/outputs/flutter-apk/app-debug.apk`.
- Test device: moto g(9) plus (`ZY227PH7N7`), Android 11 / API 30,
  arm64-v8a, GMS present — the D1 baseline device.
- `adb install -r`: **Success**. Launch: process alive
  (`pidof so.savant.locast`), `dumpsys activity activities`:
  **ResumedActivity = so.savant.locast/.MainActivity**; crash
  buffer shows no locast entries (one unrelated F-Droid crash).
  logcat: `WindowManager: Displayed so.savant.locast/.MainActivity`
  (first frame drawn) + FlutterJNI viewport metrics flowing.
- Visual confirmation pending: the device has a secure PIN lock, so
  screenshots show the keyguard rather than the Flutter UI. The
  user should eyeball the app when convenient; every later drill
  needs the unlocked device anyway.