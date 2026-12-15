#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"
HOST_OS="$(uname -s)"

echo "==> Running unit tests"
cargo test

if [ "$HOST_OS" = "Linux" ]; then
    echo "==> Building Linux release binary"
    cargo build --release
    cp -f target/release/kindle-scribe-nbk-exporter ./kindle-scribe-nbk-exporter

    echo "==> Building Windows x86_64 .exe target"
    SYSROOT="$(rustc --print sysroot)"
    HOST_TRIPLE="$(rustc -vV | awk '/host:/ { print $2 }')"
    LLD="$SYSROOT/lib/rustlib/$HOST_TRIPLE/bin/gcc-ld/ld.lld"
    MINGW_LIB="/usr/x86_64-w64-mingw32/sys-root/mingw/lib"

    if [ -x "$LLD" ] && [ -d "$MINGW_LIB" ]; then
        mkdir -p target/win-tools
        cat << 'EOF' > target/win-tools/unwind_stub.c
void _Unwind_Resume(void *exc) { (void)exc; __builtin_trap(); }
unsigned long long _Unwind_GetTextRelBase(void *ctx) { (void)ctx; return 0; }
unsigned long long _Unwind_GetDataRelBase(void *ctx) { (void)ctx; return 0; }
unsigned long long _Unwind_GetLanguageSpecificData(void *ctx) { (void)ctx; return 0; }
unsigned long long _Unwind_GetIPInfo(void *ctx, int *ip_before) { (void)ctx; if (ip_before) *ip_before = 0; return 0; }
unsigned long long _Unwind_GetRegionStart(void *ctx) { (void)ctx; return 0; }
void _Unwind_SetGR(void *ctx, int idx, unsigned long long val) { (void)ctx; (void)idx; (void)val; }
void _Unwind_SetIP(void *ctx, unsigned long long val) { (void)ctx; (void)val; }
int _GCC_specific_handler(void *rec, void *frame, void *ctx, void *disp, void *pers) {
    (void)rec; (void)frame; (void)ctx; (void)disp; (void)pers;
    return 1;
}
EOF
        CLANG_BIN="$(command -v clang || echo /usr/lib64/rocm/llvm/bin/clang)"
        AR_BIN="$(command -v llvm-ar || echo /usr/lib64/rocm/llvm/bin/llvm-ar)"
        "$CLANG_BIN" --target=x86_64-pc-windows-gnu -O2 -c target/win-tools/unwind_stub.c -o target/win-tools/unwind_stub.o
        "$AR_BIN" rcs target/win-tools/libunwind.a target/win-tools/unwind_stub.o
        RUSTFLAGS="-C panic=abort -C linker=$LLD -C link-arg=$MINGW_LIB/crt2.o -C link-arg=-Ltarget/win-tools -C link-arg=-L$MINGW_LIB -C link-arg=-lmingw32 -C link-arg=-lmingwex -C link-arg=-lmsvcrt -C link-arg=-lkernel32" \
            cargo build --release --target x86_64-pc-windows-gnullvm --no-default-features
        cp -f target/x86_64-pc-windows-gnullvm/release/kindle-scribe-nbk-exporter.exe ./kindle-scribe-nbk-exporter.exe
    else
        cargo check --target x86_64-pc-windows-gnu --no-default-features
    fi

    echo "==> Checking macOS targets (Apple Silicon + Intel)"
    cargo check --target aarch64-apple-darwin --no-default-features
    cargo check --target x86_64-apple-darwin --no-default-features
elif [ "$HOST_OS" = "Darwin" ]; then
    echo "==> Building macOS release binaries + .app bundle"
    cargo build --release --target aarch64-apple-darwin
    cargo build --release --target x86_64-apple-darwin
    APP_DIR="target/release/Kindle Scribe NBK Exporter.app"
    mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
    cp -f macos/Info.plist "$APP_DIR/Contents/Info.plist"
    if command -v lipo >/dev/null 2>&1; then
        lipo -create \
            target/aarch64-apple-darwin/release/kindle-scribe-nbk-exporter \
            target/x86_64-apple-darwin/release/kindle-scribe-nbk-exporter \
            -output "$APP_DIR/Contents/MacOS/kindle-scribe-nbk-exporter"
    else
        cp -f target/release/kindle-scribe-nbk-exporter "$APP_DIR/Contents/MacOS/kindle-scribe-nbk-exporter"
    fi
fi

echo "==> Done!"
