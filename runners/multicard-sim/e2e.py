#!/usr/bin/env python3
"""End-to-end test: GnuPG and OpenSSH against six simulated OpenPGP cards.

Usage: e2e.py <prefix of build-pcsc.sh> [--keep]

Uses its own GNUPGHOME and pcscd and signs via `ssh-keygen -Y sign`, neither
the user's keyring nor real cards are involved.
"""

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
SIM = HERE / "target/release/multicard-sim"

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


def scd(*commands):
    """Run commands on one agent connection; the selected card is per connection."""
    result = run("gpg-connect-agent", *[f"SCD {c}" for c in commands], "/bye", env=ENV)
    return result.stdout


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
        pcscd = subprocess.Popen(
            [PREFIX / "sbin/pcscd", "--foreground"],
            stdout=(work / "pcscd.log").open("w"), stderr=subprocess.STDOUT,
        )
        time.sleep(1)

        def start_sim(touch):
            proc = subprocess.Popen(
                [SIM, "--state", work / "state", "--touch", touch],
                stderr=(work / "sim.log").open("a"),
            )
            time.sleep(2)
            return proc

        sim = start_sim("accept")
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
            slot = int(re.sub(r"\D", "", m.group(1))[-8:], 16) - 1 if m else len(by_slot)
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
        sim.terminate(); sim.wait()
        time.sleep(1)
        sim = start_sim("deny")
        ok, p = new_prompts(lambda: sign(3))
        check("keys survive replugging, PIN needed again", ok and p == [ROLES[3]], str(p))
        check("no touch, no signature", not sign(TOUCH_SLOT))
    finally:
        run("gpgconf", "--kill", "all", env=ENV)
        for proc in (sim, pcscd):
            if proc:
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
