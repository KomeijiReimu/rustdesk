#!/usr/bin/env bash
set -euo pipefail

test "$RUNNER_ENVIRONMENT" = github-hosted
test "$GITHUB_REF" = refs/heads/qa/session-fixes-1559-android-client01
test ! -e flutter/android/key.properties
export JAVA_HOME="$JAVA_HOME_17_X64"
export PATH="$JAVA_HOME/bin:$ANDROID_HOME/cmdline-tools/latest/bin:$ANDROID_HOME/emulator:$PATH"
export ANDROID_USER_HOME="$HOME/.android" ANDROID_EMULATOR_HOME="$HOME/.android" ANDROID_AVD_HOME="$HOME/.android/avd"

sdk=$(dirname "$(dirname "$(command -v flutter)")")
git -C "$sdk" apply "$GITHUB_WORKSPACE/.github/patches/flutter_3.24.4_dropdown_menu_enableFilter.diff"
flutter config --jdk-dir "$JAVA_HOME"
flutter --version
(cd flutter && flutter pub get --enforce-lockfile)

image='system-images;android-33;default;x86_64'
sdkmanager --sdk_root="$ANDROID_HOME" --install 'emulator' 'platform-tools' "$image" \
  'platforms;android-34' 'platforms;android-36.1' 'build-tools;36.0.0' > "$RUNNER_TEMP/sdk.out"
test -s "$ANDROID_HOME/platforms/android-36.1/android.jar"
mkdir -p "$ANDROID_AVD_HOME"
avdmanager create avd -n clientqa -k "$image" -p "$ANDROID_AVD_HOME/clientqa.avd" --device pixel <<<no
test -s "$ANDROID_AVD_HOME/clientqa.avd/config.ini"
if [[ ! -s "$ANDROID_AVD_HOME/clientqa.ini" ]]; then
  printf 'avd.ini.encoding=UTF-8\npath=%s/clientqa.avd\ntarget=android-33\n' "$ANDROID_AVD_HOME" > "$ANDROID_AVD_HOME/clientqa.ini"
fi
emulator -list-avds | grep -Fx clientqa

./flutter/build_android_deps.sh x86_64
rustc -Vv
rustup target add x86_64-linux-android
cargo install cargo-ndk --version "$CARGO_NDK_VERSION" --locked
./flutter/ndk_x64.sh
llvm="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64"
jni=flutter/android/app/src/main/jniLibs/x86_64
mkdir -p "$jni"
cp target/x86_64-linux-android/release/liblibrustdesk.so "$jni/librustdesk.so"
cp "$llvm/sysroot/usr/lib/x86_64-linux-android/libc++_shared.so" "$jni/"
sha256sum "$jni"/*.so

(
  cd flutter
  test ! -e android/key.properties
  export ORG_GRADLE_PROJECT_rustdeskDebugSignRelease=true
  export ORG_GRADLE_PROJECT_rustdeskUnsignedRelease=false
  # Match CI heap sizing without rewriting android/gradle.properties.
  export GRADLE_OPTS="${GRADLE_OPTS:-} -Dorg.gradle.jvmargs=-Xmx2g"
  flutter build apk --release --no-pub --target-platform android-x64 --split-per-abi
)
test ! -e flutter/android/key.properties
git diff --exit-code --name-only --ignore-submodules=untracked HEAD --
apk="$RUNNER_TEMP/client.apk"
cp flutter/build/app/outputs/flutter-apk/app-x86_64-release.apk "$apk"
sha256sum "$apk" Cargo.lock flutter/pubspec.lock

tools="$ANDROID_HOME/build-tools/36.0.0"
certs=$("$tools/apksigner" verify --verbose --print-certs "$apk")
grep -Fx 'Number of signers: 1' <<< "$certs"
grep -E '^Signer #1 certificate DN: .*CN=Android Debug(,|$)' <<< "$certs"
debug_digest=$(keytool -exportcert -keystore "$ANDROID_USER_HOME/debug.keystore" \
  -alias androiddebugkey -storepass android | sha256sum | cut -d' ' -f1)
test "$debug_digest" != c4123b597b601874238562ebec5639a04bedc7a0535c1392cb24725025ee3de1
grep -Fx "Signer #1 certificate SHA-256 digest: $debug_digest" <<< "$certs"
badging=$("$tools/aapt2" dump badging "$apk")
[[ $badging == "package: name='com.carriez.flutter_hbb' "* && $badging != *application-debuggable* ]]
grep -E "^package: |^native-code:" <<< "$badging"
grep -Eq "^native-code: 'x86_64'[[:space:]]*$" <<< "$badging"

scratch=$(mktemp -d "$RUNNER_TEMP/elf.XXXXXXXX")
for lib in libapp.so libflutter.so libc++_shared.so librustdesk.so; do
  unzip -p "$apk" "lib/x86_64/$lib" > "$scratch/$lib"
  readelf -hW "$scratch/$lib" | grep -E '^ +Machine: +.*X86-64$'
  sha256sum "$scratch/$lib"
done
# Packaging can strip symbols; the executable code must still match both inputs.
for lib in libc++_shared.so librustdesk.so; do
  "$llvm/bin/llvm-objcopy" -O binary --only-section=.text "$jni/$lib" "$scratch/input.text"
  "$llvm/bin/llvm-objcopy" -O binary --only-section=.text "$scratch/$lib" "$scratch/embedded.text"
  test -s "$scratch/input.text"
  cmp "$scratch/input.text" "$scratch/embedded.text"
done
exports=$(readelf --dyn-syms --wide "$scratch/librustdesk.so" | awk '
  $4 == "FUNC" && $5 == "GLOBAL" && $6 == "DEFAULT" && $7 ~ /^[0-9]+$/ { print $8 }')
required=(
  Java_ffi_FFI_init Java_ffi_FFI_onAppStart Java_ffi_FFI_setClipboardManager
  Java_ffi_FFI_startServer Java_ffi_FFI_startService Java_ffi_FFI_onVideoFrameUpdate
  Java_ffi_FFI_onAudioFrameUpdate Java_ffi_FFI_translateLocale Java_ffi_FFI_refreshScreen
  Java_ffi_FFI_closeAllSessions Java_ffi_FFI_setFrameRawEnable Java_ffi_FFI_setCodecInfo
  Java_ffi_FFI_getLocalOption Java_ffi_FFI_getBuildinOption Java_ffi_FFI_onClipboardUpdate
  Java_ffi_FFI_isServiceClipboardEnabled Java_ffi_FFI_setDocumentLogsEnabled Java_ffi_FFI_setInputServiceOpen
  session_acquire_rgba session_release_rgba session_get_rgba
  wire_session_get_rgba_size wire_session_next_rgba
  wire_session_control_action wire_session_drop wire_cm_drop_input_time wire_cm_drop
)
for symbol in "${required[@]}"; do
  grep -Fxq "$symbol" <<< "$exports" || { echo "::error::Missing embedded export: $symbol"; exit 1; }
  echo "Exported: $symbol"
done

protoc -I libs/base/protos --python_out="$RUNNER_TEMP" libs/base/protos/message.proto
cp .qa/client/{emulator.sh,playback.py} "$RUNNER_TEMP/"
cd "$RUNNER_TEMP"
/usr/bin/python3 -B -c 'from PIL import Image; from message_pb2 import Message; assert Message.DESCRIPTOR.full_name == "hbb.Message"'
/usr/bin/ffmpeg -hide_banner -encoders | grep -E '[[:space:]]libvpx[[:space:]]'
sha256sum emulator.sh playback.py message_pb2.py
