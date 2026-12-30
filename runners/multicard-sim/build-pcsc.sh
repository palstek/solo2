#!/usr/bin/env bash
# Build a private pcscd with a six-slot virtual reader. Installs nothing
# system-wide and does not touch USB readers.
# Usage: build-pcsc.sh <prefix>
set -euo pipefail

SLOTS=6
prefix=$(realpath -m "${1:?usage: $0 <prefix>}")
# Unix socket paths are limited to 107 bytes, so the socket lives in the runtime dir.
ipcdir="${XDG_RUNTIME_DIR:?}/solo-multicard"
src="$prefix/src"
mkdir -p "$src" "$prefix/drivers/serial" "$prefix/etc/reader.conf.d"

clone() { # url ref dir
    [ -d "$3" ] || git -c advice.detachedHead=false clone -q --depth 1 -b "$2" "$1" "$3"
}
clone https://github.com/LudovicRousseau/PCSC 2.4.1 "$src/pcsc" &
clone https://github.com/frankmorgner/vsmartcard virtualsmartcard-0.10 "$src/vsmartcard" &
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

# Upstream vpcd listens on all interfaces; keep the simulator on loopback.
vsc="$src/vsmartcard/virtualsmartcard/src"
sed -i 's/htonl(INADDR_ANY)/htonl(INADDR_LOOPBACK)/' "$vsc/vpcd/vpcd.c"
grep -q INADDR_LOOPBACK "$vsc/vpcd/vpcd.c"
gcc -shared -fPIC -O2 -DVPCDSLOTS=$SLOTS -DVPCDHOST=NULL \
    -DHAVE_ARPA_INET_H -DHAVE_DECL_MSG_NOSIGNAL=1 \
    -I"$vsc/vpcd" $(PKG_CONFIG_PATH="$prefix/lib/pkgconfig" pkg-config --cflags libpcsclite) \
    "$vsc/ifd-vpcd/ifd-vpcd.c" "$vsc/vpcd/vpcd.c" "$vsc/vpcd/lock.c" \
    -lpthread -o "$prefix/drivers/serial/libifdvpcd.so"

cat >"$prefix/etc/reader.conf.d/vpcd" <<EOF
FRIENDLYNAME "Solo Multicard"
DEVICENAME /dev/null:0x8C7B
LIBPATH $prefix/drivers/serial/libifdvpcd.so
CHANNELID 0x8C7B
EOF
echo "built in $prefix"
