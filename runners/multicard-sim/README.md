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
service, as they would in the firmware. Each one sits in its own slot of a virtual
PC/SC reader.

> ⚠️ **Test keys only.** Trussed's `virt` platform seeds its RNG with a constant,
> so all generated keys are predictable. Card contents are stored unprotected.

## Run the test

Needs Rust, libclang, gcc, ninja, pkg-config, flex, python3 (with venv), GnuPG 2.4
and OpenSSH. No root required and nothing is installed system-wide.

```bash
cargo build --release
./build-pcsc.sh ~/.cache/solo-multicard     # private pcscd + six-slot reader
./e2e.py ~/.cache/solo-multicard            # add --keep to keep the logs
```

If the build fails with `'stdbool.h' file not found`, set
`BINDGEN_EXTRA_CLANG_ARGS="-I$(gcc -print-file-name=include)"`.

## Behavior

- A card asks for its PIN on first use and then signs without PIN or touch.
- Cancelling the dialog denies the key. Other cards are unaffected.
- `UIF-3` makes a single key require a touch for every signature.
- `gpgconf --kill scdaemon` or replugging locks all cards.
- One card is locked with
  `gpg-connect-agent "SCD SERIALNO --demand=<serial>" "SCD PASSWD --clear OPENPGP.2" /bye`.
- A missing touch is reported by GnuPG as "Bad PIN".

`scdaemon.conf` needs `disable-ccid`: GnuPG's built-in CCID driver only talks to slot 0.

## Not covered

The simulator bypasses the USB stack. The firmware still needs a multi-slot
`usbd-ccid`, per-slot application state in `apdu-dispatch`, and several `opcard`
instances with distinct client IDs and serial numbers. RAM and flash usage on the
LPC55S69 are unmeasured.
