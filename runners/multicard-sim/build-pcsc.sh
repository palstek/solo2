#!/usr/bin/env bash
# Build a private pcscd and the unmodified CCID driver on top of a libusb
# replacement that only knows the simulated reader. Installs nothing system-wide
# and does not touch USB readers.
# Usage: build-pcsc.sh <prefix>
set -euo pipefail

prefix=$(realpath -m "${1:?usage: $0 <prefix>}")
# Unix socket paths are limited to 107 bytes, so the socket lives in the runtime dir.
ipcdir="${XDG_RUNTIME_DIR:?}/solo-multicard"
src="$prefix/src"
here=$(dirname "$(realpath "$0")")
mkdir -p "$src" "$prefix/lib/pkgconfig" "$prefix/include" "$prefix/etc/reader.conf.d"

clone() { # url ref dir
    [ -d "$3" ] || git -c advice.detachedHead=false clone -q --depth 1 -b "$2" "$1" "$3"
}
clone https://github.com/LudovicRousseau/PCSC 2.4.1 "$src/pcsc" &
clone https://github.com/LudovicRousseau/CCID 1.8.4 "$src/ccid" &
clone https://github.com/libusb/libusb v1.0.29 "$src/libusb" & # header only
wait

if command -v meson >/dev/null; then
    meson=meson
else
    [ -x "$prefix/venv/bin/meson" ] || {
        python3 -m venv "$prefix/venv"
        "$prefix/venv/bin/pip" -q install meson
    }
    meson="$prefix/venv/bin/meson"
fi

[ -d "$src/pcsc/build" ] || "$meson" setup "$src/pcsc/build" "$src/pcsc" \
    --prefix="$prefix" --libdir=lib \
    -Dlibsystemd=false -Dlibudev=false -Dpolkit=false -Dusb=false \
    -Dserialconfdir="$prefix/etc/reader.conf.d" -Dusbdropdir="$prefix/drivers" \
    -Dipcdir="$ipcdir" >/dev/null
ninja -C "$src/pcsc/build" install >/dev/null

cp "$src/libusb/libusb/libusb.h" "$prefix/include/"
gcc -shared -fPIC -O2 -Wall -Wextra -I"$prefix/include" -Wl,-soname,libusb-1.0.so.0 \
    "$here/libusb-shim.c" -o "$prefix/lib/libusb-1.0.so.0"
ln -sf libusb-1.0.so.0 "$prefix/lib/libusb-1.0.so"
cat >"$prefix/lib/pkgconfig/libusb-1.0.pc" <<EOF
Name: libusb-1.0
Description: libusb replacement for the simulated reader
Version: 1.0.29
Libs: -L$prefix/lib -lusb-1.0
Cflags: -I$prefix/include
EOF

[ -d "$src/ccid/build" ] || PKG_CONFIG_PATH="$prefix/lib/pkgconfig" "$meson" setup \
    "$src/ccid/build" "$src/ccid" --prefix="$prefix" -Dudev-rules=false \
    -Dc_link_args="-Wl,-rpath,$prefix/lib" >/dev/null
ninja -C "$src/ccid/build" install >/dev/null

cat >"$prefix/etc/reader.conf.d/solo" <<EOF
FRIENDLYNAME "Solo Multicard"
DEVICENAME usb:1209/beee
LIBPATH $(find "$prefix/drivers" -name libccid.so)
CHANNELID 0
EOF
echo "built in $prefix"
