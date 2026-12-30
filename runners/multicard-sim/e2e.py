#!/usr/bin/env python3
"""End-to-end test: GnuPG and OpenSSH against six simulated OpenPGP cards.

Usage: e2e.py <prefix of build-pcsc.sh> [--keep]

The cards sit behind the CCID class and APDU dispatcher of the firmware and are
driven by the regular Linux CCID driver.

Uses its own GNUPGHOME and pcscd and signs via `ssh-keygen -Y sign`, neither
the user's keyring nor real cards are involved.

$E2E_TOKEN replaces the simulator by another program with the same options, for
example renode/dongle.py.
"""

import ctypes
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
PREFIX = Path(sys.argv[1]).resolve()
RUNTIME = Path(os.environ["XDG_RUNTIME_DIR"]) / "solo-multicard"
SIM = Path(os.environ.get("E2E_TOKEN", HERE / "target/release/multicard-sim"))

ROLES = [
    "ARBEIT Git",
    "ARBEIT Server-kritisch",
    "ARBEIT Server",
    "PRIVAT Git",
    "PRIVAT Server-kritisch",
    "PRIVAT Server",
]
TOUCH_SLOT = 1
DEFAULT_PIN = "123456"

# Answers PIN prompts by holder name and logs every prompt. A role listed in
# the `refuse` file is cancelled.
PINENTRY = r'''#!/usr/bin/env python3
import json, sys, urllib.parse
from pathlib import Path
base = Path(__file__).parent
desc = prompt = ""
def out(s): print(s, flush=True)
out("OK ready")
for line in sys.stdin:
    cmd, _, arg = line.rstrip("\n").partition(" ")
    arg = urllib.parse.unquote(arg)
    if cmd == "SETDESC": desc = arg
    if cmd == "SETPROMPT": prompt = arg
    if cmd == "GETPIN":
        pins = json.loads((base / "pins.json").read_text())
        refuse = (base / "refuse").read_text().splitlines()
        role = next((r for r in sorted(pins, key=len, reverse=True) if r in desc), None)
        admin = "admin" in (desc + prompt).lower()
        with (base / "prompts.log").open("a") as f:
            f.write(json.dumps({"desc": desc, "prompt": prompt, "role": role, "admin": admin}) + "\n")
        if role in refuse:
            out("ERR 83886179 Operation cancelled <Pinentry>")
            continue
        out("D " + ("12345678" if admin else pins.get(role, "123456")))
    if cmd == "GETINFO" and arg == "pid": out("D 1")
    out("OK")
    if cmd == "BYE": break
'''

failures = 0


def check(name, ok, detail=""):
    global failures
    failures += not ok
    print(f"{'PASS' if ok else 'FAIL'}  {name}" + (f"  [{detail}]" if detail else ""))


def run(*cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, errors="replace", timeout=30, **kw)


def wait_for(condition, seconds=30):
    end = time.monotonic() + seconds
    while not condition():
        if time.monotonic() > end:
            raise TimeoutError
        time.sleep(0.05)


def scd(*commands):
    """Run commands on one agent connection; the selected card is per connection."""
    result = run("gpg-connect-agent", *[f"SCD {c}" for c in commands], "/bye", env=ENV)
    return result.stdout


class Pcsc:
    """Direct access to the reader slots, without GnuPG."""

    SHARED, T1, LEAVE, UNPOWER = 2, 2, 0, 2

    def __init__(self):
        self.lib = ctypes.CDLL(f"{PREFIX}/lib/libpcsclite_real.so.1")
        self.ctx = ctypes.c_long()
        self.call("SCardEstablishContext", 2, None, None, ctypes.byref(self.ctx))

    def call(self, name, *args):
        function = getattr(self.lib, name)
        function.restype = ctypes.c_long
        rv = function(*args) & 0xFFFFFFFF
        if rv:
            raise RuntimeError(f"{name}: {rv:#x}")

    def readers(self):
        size = ctypes.c_ulong(4096)
        names = ctypes.create_string_buffer(size.value)
        self.call("SCardListReaders", self.ctx, None, names, ctypes.byref(size))
        return [n for n in names.raw[: size.value].split(b"\0") if n]

    def connect(self, slot):
        card, protocol = ctypes.c_long(), ctypes.c_ulong()
        self.call("SCardConnect", self.ctx, self.readers()[slot], ctypes.c_ulong(self.SHARED),
                  ctypes.c_ulong(self.T1), ctypes.byref(card), ctypes.byref(protocol))
        return card

    def disconnect(self, card, disposition):
        self.call("SCardDisconnect", card, ctypes.c_ulong(disposition))

    def transmit(self, card, apdu):
        apdu = bytes.fromhex(apdu)
        pci = (ctypes.c_ulong * 2)(self.T1, 16)
        reply, size = ctypes.create_string_buffer(4096), ctypes.c_ulong(4096)
        self.call("SCardTransmit", card, pci, apdu, ctypes.c_ulong(len(apdu)), None,
                  reply, ctypes.byref(size))
        return reply.raw[: size.value].hex()


def check_slots(pins, serials):
    """The security status belongs to one slot and ends when its card loses power."""
    pcsc = Pcsc()
    readers = pcsc.readers()
    check("one reader with six slots", len(readers) == 6, readers[-1].decode())

    select, status = "00A4040006D27600012401", "00200082"
    cards = [pcsc.connect(slot) for slot in (0, 1, 2)]
    for card, pin in zip(cards, pins.values()):
        pcsc.transmit(card, select)
        reply = pcsc.transmit(card, f"0020008206{pin.encode().hex()}")
        check("raw PIN verification", reply == "9000", reply)
    states = lambda: [pcsc.transmit(card, status) == "9000" for card in cards]
    check("three slots unlocked side by side", states() == [True] * 3)

    # Replies longer than a short APDU are fetched in parts, here from all cards in turn.
    replies = [pcsc.transmit(card, "00CA006E00") for card in cards]
    more = [r[-4:-2] == "61" for r in replies]
    for i, card in enumerate(cards):
        replies[i] = replies[i][:-4] + pcsc.transmit(card, "00C0000000")
    check("interleaved long replies stay separate", all(more) and all(
        r.endswith("9000") and serial.lower() in r for r, serial in zip(replies, serials)
    ), f"{len(replies[0]) // 2} bytes")

    for i in (1, 0):
        pcsc.disconnect(cards[i], pcsc.UNPOWER)
        cards[i] = pcsc.connect(i)
        reply = pcsc.transmit(cards[i], status)
        check(f"power cycle deselects the app in slot {i}", reply != "9000", reply)
        pcsc.transmit(cards[i], select)
        expected = [j not in range(i, 2) for j in range(3)]
        check(f"power cycle locks only slot {i}", states() == expected, str(states()))
    for card in cards:
        pcsc.disconnect(card, pcsc.UNPOWER)


def main():
    global ENV

    work = Path(tempfile.mkdtemp(prefix="mc-", dir=os.environ.get("E2E_WORKDIR")))
    home = work / "gnupg"
    home.mkdir(mode=0o700)
    RUNTIME.mkdir(mode=0o700, exist_ok=True)
    pinentry = work / "pinentry"
    pinentry.write_text(PINENTRY)
    pinentry.chmod(0o700)
    (work / "refuse").write_text("")
    (work / "prompts.log").write_text("")
    pins = {role: f"{i + 1}" * 6 for i, role in enumerate(ROLES)}
    set_pins = lambda p: (work / "pins.json").write_text(json.dumps(p))
    prompts = lambda: [json.loads(l) for l in (work / "prompts.log").read_text().splitlines()]
    (home / "gpg-agent.conf").write_text(f"pinentry-program {pinentry}\nenable-ssh-support\n")
    (home / "scdaemon.conf").write_text(
        f"disable-ccid\npcsc-driver {PREFIX}/lib/libpcsclite_real.so.1\n"
        f"log-file {work}/scd.log\nverbose\n"
    )
    ENV = {**os.environ, "GNUPGHOME": str(home), "LC_ALL": "C.UTF-8"}
    ENV.pop("SSH_AUTH_SOCK", None)

    sim = pcscd = None
    try:
        socket = RUNTIME / "usb.sock"

        def plug_in(touch):
            """Start the token, then pcscd, which finds it like a reader present at boot."""
            nonlocal sim, pcscd
            socket.unlink(missing_ok=True)
            sim = subprocess.Popen(
                [SIM, "--socket", socket, "--state", work / "state", "--touch", touch],
                stderr=(work / "sim.log").open("a"),
            )
            wait_for(socket.exists)
            pcscd = subprocess.Popen(
                [PREFIX / "sbin/pcscd", "--foreground", "--debug"],
                stdout=(work / "pcscd.log").open("a"), stderr=subprocess.STDOUT,
                env={**os.environ, "SOLO_SIM_USB": str(socket)},
            )
            time.sleep(2)

        def unplug():
            for proc in (sim, pcscd):
                proc.terminate()
                proc.wait()

        plug_in("accept")
        run("gpgconf", "--launch", "gpg-agent", env=ENV)
        ENV["SSH_AUTH_SOCK"] = run("gpgconf", "--list-dirs", "agent-ssh-socket", env=ENV).stdout.strip()

        # Card list
        scd("SERIALNO --all")
        serials = sorted(set(re.findall(r"D276\w+", scd("SERIALNO --all", "GETINFO card_list"))))
        check("six cards with distinct serials", len(serials) == 6, ", ".join(s[20:28] for s in serials))

        # Provisioning
        set_pins({role: DEFAULT_PIN for role in ROLES})
        for slot, (role, serial) in enumerate(zip(ROLES, serials)):
            out = scd(
                f"SERIALNO --demand={serial}",
                "SETATTR DISP-NAME " + role.replace(" ", "+"),
                "SETATTR KEY-ATTR --force 3 22 ed25519",
                "GENKEY --force --algo=ed25519 OPENPGP.3",
                *(["SETATTR UIF-3 %01%20"] if slot == TOUCH_SLOT else []),
            )
            check(f"provision {role}", "ERR" not in out, " ".join(re.findall("ERR.*", out)))
        # The default PIN is replaced on the card itself, as `gpg --card-edit passwd` does.
        change_pins(serials, pins)
        set_pins(pins)

        # Everything below starts from a cold scdaemon.
        restart = lambda: (run("gpgconf", "--kill", "scdaemon", env=ENV), time.sleep(0.5))
        restart()
        (work / "prompts.log").write_text("")

        keys = run("ssh-add", "-L", env=ENV).stdout.splitlines()
        check("ssh-add lists six keys", len(keys) == 6, f"{len(keys)}")
        check("listing needs no PIN", not prompts())
        by_slot = {}
        for key in keys:
            m = re.search(r"cardno:(\S+)", key)
            slot = int(m.group(1)[-1], 16) - 1 if m else len(by_slot)
            by_slot[slot] = work / f"key{slot}.pub"
            by_slot[slot].write_text(key + "\n")
        check("six distinct public keys", len({k.split()[1] for k in keys}) == 6)

        data = work / "data"
        data.write_text("payload")

        def sign(slot):
            sig = work / "data.sig"
            sig.unlink(missing_ok=True)
            return run("ssh-keygen", "-Y", "sign", "-n", "t", "-f", by_slot[slot], data, env=ENV).returncode == 0

        def new_prompts(fn):
            before = len(prompts())
            result = fn()
            return result, [p["role"] for p in prompts()[before:]]

        ok, p = new_prompts(lambda: sign(0))
        check("first use asks for the PIN of that card", ok and p == [ROLES[0]], str(p))
        print("---- prompt ----\n" + prompts()[-1]["desc"].replace("\x1e", "").replace("\x1f", "") + "\n----------------")
        ok, p = new_prompts(lambda: all(sign(0) for _ in range(3)))
        check("unlocked card signs without PIN or touch", ok and not p, str(p))

        (work / "refuse").write_text(ROLES[4])
        ok, p = new_prompts(lambda: sign(4))
        check("cancelled PIN prompt denies the key", not ok and set(p) == {ROLES[4]}, str(p))
        (work / "refuse").write_text("")

        ok, p = new_prompts(lambda: sign(3))
        check("second card asks separately", ok and p == [ROLES[3]], str(p))
        ok, p = new_prompts(lambda: sign(0) and sign(3) and sign(0))
        check("both stay unlocked when alternating", ok and not p, str(p))

        ok, p = new_prompts(lambda: sign(TOUCH_SLOT))
        touched = "touch requested" in (work / "sim.log").read_text()
        check("touch key asks for PIN and touch", ok and p == [ROLES[TOUCH_SLOT]] and touched)
        count = lambda: (work / "sim.log").read_text().count("touch requested")
        before = count()
        ok = sign(TOUCH_SLOT) and sign(TOUCH_SLOT)
        check("touch is needed for every signature", ok and count() == before + 2, f"{count() - before}")
        before = count()
        check("other keys do not request touch", sign(0) and count() == before)

        scd(f"SERIALNO --demand={serials[0]}", "PASSWD --clear OPENPGP.2")
        ok, p = new_prompts(lambda: sign(3))
        check("locking one card leaves the other unlocked", ok and not p, str(p))
        ok, p = new_prompts(lambda: sign(0))
        check("locked card asks again", ok and p == [ROLES[0]], str(p))

        restart()
        ok, p = new_prompts(lambda: sign(3))
        check("killing scdaemon locks the cards", ok and p == [ROLES[3]], str(p))

        # Same cards after unplugging, now with the button not pressed.
        run("gpgconf", "--kill", "scdaemon", env=ENV)
        time.sleep(0.5)
        check_slots(pins, serials)
        unplug()
        plug_in("deny")
        ok, p = new_prompts(lambda: sign(3))
        check("keys survive replugging, PIN needed again", ok and p == [ROLES[3]], str(p))
        check("no touch, no signature", not sign(TOUCH_SLOT))
    finally:
        run("gpgconf", "--kill", "all", env=ENV)
        for proc in (sim, pcscd):
            if proc and proc.poll() is None:
                proc.terminate()
                proc.wait()
        if "--keep" in sys.argv or failures:
            print(f"logs: {work}")
        else:
            shutil.rmtree(work)
    print(f"{failures} failure(s)")
    return bool(failures)


def change_pins(serials, pins):
    """Change PW1 with a raw CHANGE REFERENCE DATA."""
    for serial, pin in zip(serials, pins.values()):
        apdu = "00 24 00 81 0C " + (DEFAULT_PIN + pin).encode().hex(" ")
        out = run(
            "gpg-connect-agent", "--hex",
            f"SCD SERIALNO --demand={serial}", f"SCD APDU {apdu}", "/bye", env=ENV,
        ).stdout
        check(f"change PIN of {serial[20:28]}", "90 00" in out, "" if "90 00" in out else out)


if __name__ == "__main__":
    sys.exit(main())
