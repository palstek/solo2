# Multi-card simulator

Prototype for one token that shows up as several OpenPGP cards. Each card has
its own serial number, holder name, PIN and keys, so `gpg-agent` can unlock
SSH keys card by card and the PIN dialog names the card:

```text
Please unlock the card

Number: 0000 00000002
Holder: ARBEIT Server-kritisch
```

Six [`opcard`](https://github.com/Nitrokey/opcard-rs) instances share one Trussed
service. The APDU path is the code of the firmware, from the USB packets on:

```text
gpg-agent, scdaemon, pcscd, CCID driver     unmodified, private build
libusb-shim.c                               libusb replacement
── Unix socket ──
src/usb.rs                                  simulated USB bus
vendor/usbd-ccid                            CCID class with six slots
vendor/apdu-dispatch                        one session per slot
opcard ×6, Trussed
```

> ⚠️ **Test keys only.** Trussed's `virt` platform seeds its RNG with a constant,
> so all generated keys are predictable. Card contents are stored unprotected.

## Run the test

Needs Rust, libclang, gcc, ninja, pkg-config, flex, python3 (with venv), GnuPG 2.4
and OpenSSH. No root required and nothing is installed system-wide.

```bash
cargo build --release
cargo test                                  # CCID protocol
./build-pcsc.sh ~/.cache/solo-multicard     # private pcscd + CCID driver
./e2e.py ~/.cache/solo-multicard            # add --keep to keep the logs
```

If the build fails with `'stdbool.h' file not found`, set
`BINDGEN_EXTRA_CLANG_ARGS="-I$(gcc -print-file-name=include)"`.

## Behavior

- A card asks for its PIN on first use and then signs without PIN or touch.
- Cancelling the dialog denies the key. Other cards are unaffected.
- `UIF-3` makes a single key require a touch for every signature.
- `gpgconf --kill scdaemon` or replugging locks all cards, because the reader
  powers them off. Powering off one slot locks only that card.
- One card is locked with
  `gpg-connect-agent "SCD SERIALNO --demand=<serial>" "SCD PASSWD --clear OPENPGP.2" /bye`.
- A missing touch is reported by GnuPG as "Bad PIN".

`scdaemon.conf` needs `disable-ccid`: GnuPG's built-in CCID driver only talks to slot 0.

## Not covered

RAM and stack usage, timing, NFC and the USB peripheral of the LPC55S69. The
firmware variant is built with `make build-multicard` (Solo 2) or
`make build-multicard-evk` (LPC55S69-EVK) in [`runners/lpc55`](../lpc55). It has not
run on hardware yet: validate it on an EVK before flashing a Hacker key.
