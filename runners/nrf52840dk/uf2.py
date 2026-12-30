#!/usr/bin/env python3
"""Convert a raw nRF52840 app image to UF2: uf2.py <app.bin> <address> <app.uf2>"""

import struct
import sys

FAMILY_NRF52840 = 0xADA52840
FAMILY_ID_PRESENT = 0x2000
PAYLOAD = 256


def convert(image: bytes, address: int) -> bytes:
    chunks = [image[i : i + PAYLOAD] for i in range(0, len(image), PAYLOAD)]
    blocks = []
    for number, chunk in enumerate(chunks):
        header = struct.pack(
            "<8I", 0x0A324655, 0x9E5D5157, FAMILY_ID_PRESENT, address + number * PAYLOAD,
            PAYLOAD, number, len(chunks), FAMILY_NRF52840,
        )
        blocks.append(header + chunk.ljust(476, b"\0") + struct.pack("<I", 0x0AB16F30))
    return b"".join(blocks)


if __name__ == "__main__":
    source, address, target = sys.argv[1:]
    with open(source, "rb") as f:
        image = f.read()
    with open(target, "wb") as f:
        f.write(convert(image, int(address, 0)))
