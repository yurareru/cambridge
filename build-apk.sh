#!/usr/bin/env bash
# Builds build/cambridge.apk (arm64-v8a) without Gradle:
#   cargo (NDK clang as linker) -> aapt2 link -> zip lib/ -> zipalign -> apksigner
# Usage: ./build-apk.sh [--install]
set -euo pipefail
cd "$(dirname "$0")"

SDK=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Android/Sdk}}
NDK=${ANDROID_NDK_HOME:-$(ls -d "$SDK"/ndk/*/ 2>/dev/null | sort -V | tail -1)}
NDK=${NDK%/}
BT=$(ls -d "$SDK"/build-tools/*/ 2>/dev/null | sort -V | tail -1)
BT=${BT%/}
PLATFORM=$(ls -d "$SDK"/platforms/android-*/ 2>/dev/null | sort -V | tail -1)
PLATFORM=${PLATFORM%/}
export JAVA_HOME=${JAVA_HOME:-$(ls -d /usr/lib/jvm/java-*-openjdk 2>/dev/null | sort -V | tail -1)}
export PATH="$JAVA_HOME/bin:$PATH"

MIN_SDK=28 # ASurfaceTexture (NDK camera -> GL texture)
# Pinned: 36 ignores the landscape lock on large screens and changes Back.
TARGET_SDK=35
TRIPLE=aarch64-linux-android
ABI=arm64-v8a

for p in "$NDK" "$BT/aapt2" "$PLATFORM/android.jar" "$JAVA_HOME/bin/java"; do
    [ -e "$p" ] || { echo "missing: $p (see README: Build the phone app)" >&2; exit 1; }
done

TOOLCHAIN="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TOOLCHAIN/${TRIPLE}${MIN_SDK}-clang"
export CC_aarch64_linux_android="$CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"
export AR_aarch64_linux_android="$TOOLCHAIN/llvm-ar"
# 16 KB page alignment for Android 15+ devices that use it.
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="-C link-arg=-Wl,-z,max-page-size=16384"

cargo build --release --target "$TRIPLE" -p cambridge-android

OUT=build
rm -rf "$OUT/apk" && mkdir -p "$OUT/apk/lib/$ABI"
cp "target/$TRIPLE/release/libcambridge.so" "$OUT/apk/lib/$ABI/"
"$TOOLCHAIN/llvm-strip" --strip-unneeded "$OUT/apk/lib/$ABI/libcambridge.so"

"$BT/aapt2" compile --dir android/res -o "$OUT/resources.zip"
"$BT/aapt2" link -o "$OUT/unsigned.apk" "$OUT/resources.zip" \
    --manifest android/AndroidManifest.xml \
    -I "$PLATFORM/android.jar" \
    --min-sdk-version "$MIN_SDK" --target-sdk-version "$TARGET_SDK"
(cd "$OUT/apk" && zip -q -r ../unsigned.apk lib)
"$BT/zipalign" -f -P 16 4 "$OUT/unsigned.apk" "$OUT/aligned.apk"

KS="$OUT/debug.keystore"
if [ ! -f "$KS" ]; then
    keytool -genkeypair -keystore "$KS" -storepass android -keypass android -alias phonecam \
        -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=CamBridge Debug" >/dev/null 2>&1
fi
"$BT/apksigner" sign --ks "$KS" --ks-pass pass:android --key-pass pass:android \
    --out "$OUT/cambridge.apk" "$OUT/aligned.apk"
rm -f "$OUT/unsigned.apk" "$OUT/aligned.apk" "$OUT/cambridge.apk.idsig"
echo "built $OUT/cambridge.apk ($(du -h "$OUT/cambridge.apk" | cut -f1), target SDK $TARGET_SDK)"

if [ "${1:-}" = "--install" ]; then
    adb install -r "$OUT/cambridge.apk"
    adb shell am start -n dev.yurareru.cambridge/android.app.NativeActivity
fi
