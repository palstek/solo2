#!/usr/bin/env python3
"""Run the firmware image of the April Brother dongle in Renode.

Takes the options of multicard-sim, so that e2e.py can use it as $E2E_TOKEN.
$RENODE is the Renode executable, $FIRMWARE the ELF file. Prints the peak stack
usage at the end.
"""

import argparse
import os
import signal
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
APP = 0x26000
FILESYSTEM, FILESYSTEM_END = 0x80000, 0xED000
BOOTLOADER = 0xF4000
RAM = 0x20000000
# The bootloader leaves SysTick at the lowest priority.
SHPR3 = 0xE000ED20
PATTERN = 0xA5


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--socket", type=Path, required=True)
    parser.add_argument("--state", type=Path, required=True)
    parser.add_argument("--touch", choices=["accept", "deny"], default="accept")
    args = parser.parse_args()

    renode = Path(os.environ["RENODE"]).resolve()
    firmware = Path(os.environ["FIRMWARE"]).resolve()
    symbols = subprocess.run(["arm-none-eabi-nm", "-C", firmware], capture_output=True, text=True, check=True).stdout
    stack_top = next(int(l.split()[0], 16) for l in symbols.splitlines() if l.endswith(" _stack_start"))
    fatal = [int(l.split()[0], 16) for l in symbols.splitlines()
             if l.split(maxsplit=2)[2].startswith(("_HardFault", "DefaultHandler_", "core::panicking::panic_fmt"))]

    args.state.mkdir(parents=True, exist_ok=True)
    flash = (args.state / "flash.bin").resolve()
    if not flash.exists():
        flash.write_bytes(b"\xff" * (FILESYSTEM_END - FILESYSTEM))
    platform = args.state / "dongle.repl"
    cpu = (renode.parent / "platforms/cpus/nrf52840.repl").read_text()
    # The register names would be downloaded.
    platform.write_text("\n".join(l for l in cpu.splitlines() if "ApplySVD" not in l) + """
nvmc: USB.NRF52840_NVMC @ sysbus 0x4001E000
usbd: USB.NRF52840_USBD @ sysbus 0x40027000
    -> nvic@39
ficr: Memory.MappedMemory @ sysbus 0x10000000
    size: 0x1000
uicr: Memory.MappedMemory @ sysbus 0x10001000
    size: 0x1000
""")

    fill = 'python "monitor.Machine.SystemBus.WriteBytes(Array[Byte]([{}] * {}), {})"'
    script = f"""
include @{HERE}/NRF52840_USBD.cs
mach create
machine LoadPlatformDescription @{platform.resolve()}
python "from System import Array, Byte"
python "from System.IO import File"
{fill.format(0xFF, 0x1000, 0)}
{fill.format(0xFF, 0x1000, 0x10001000)}
{fill.format(PATTERN, stack_top - RAM, RAM)}
sysbus WriteDoubleWord 0x10001014 {BOOTLOADER:#x}
sysbus WriteDoubleWord 0x10000060 0x12345678
sysbus LoadBinary @{flash} {FILESYSTEM:#x}
sysbus LoadELF @{firmware}
sysbus.cpu VectorTableOffset {APP:#x}
sysbus.cpu PerformanceInMips 64
sysbus WriteDoubleWord {SHPR3:#x} {0xE0000000:#x}
logLevel 3
usbd Listen "{args.socket}" {args.touch == "accept"}
"""
    for address in fatal:
        script += f"sysbus.cpu AddHook {address:#x} \"self.ErrorLog('firmware crashed, lr=0x%x' % self.LR.RawValue); self.IsHalted = True\"\n"
    start = args.state / "start.resc"
    start.write_text(script + "start\n")

    # Without the signal mask, a terminal's Ctrl-C would reach Renode first.
    process = subprocess.Popen(
        [renode, "--disable-xwt", "--console", "--plain", start], stdin=subprocess.PIPE,
        stdout=sys.stderr, text=True, start_new_session=True,
    )
    signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGTERM, signal.SIGINT, signal.SIGCHLD])
    signal.sigwait([signal.SIGTERM, signal.SIGINT, signal.SIGCHLD])
    if process.poll() is None:
        process.communicate(f"""pause
python "File.WriteAllBytes('{flash}', monitor.Machine.SystemBus.ReadBytes({FILESYSTEM}, {FILESYSTEM_END - FILESYSTEM}))"
python "ram = monitor.Machine.SystemBus.ReadBytes({RAM}, {stack_top - RAM})"
python "untouched = next(i for i, b in enumerate(ram) if i >= 8 and b != {PATTERN})"
python "print('stack: peak %d bytes, %d free' % (len(ram) - untouched, untouched))"
quit
""", timeout=30)
    args.socket.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
