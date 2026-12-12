#!/usr/bin/env python3
"""Makes the server's table of IPv4 addresses by country (server/crosscom-server/data/ipv4-countries.bin)
from the regional internet registries' public statistics, for choosing a relay node near a player
(see server/crosscom-server/src/geo.rs).

The input is the NRO's combined delegated statistics, which list every block of addresses the five
registries (AFRINIC, APNIC, ARIN, LACNIC, RIPE NCC) have given out, with the country it was given
to. Download it first (about 55 MB); the server never fetches anything itself:

    curl -o nro-delegated-stats https://ftp.ripe.net/pub/stats/ripencc/nro-stats/latest/nro-delegated-stats
    python3 scripts/ipv4-countries.py nro-delegated-stats server/crosscom-server/data/ipv4-countries.bin

The output is the same for the same input. Its format:
- a text header, ended by an empty line:
    crosscom-ipv4-countries 1
    source: <where it came from> serial <the statistics' date>
    countries: AD:ripencc AE:ripencc ...   (numbered from 1 in this order; 0 is no country)
- then, for each run of addresses given to one country (or to none), in address order: where it
  starts, in blocks of 256 addresses after the previous run's start, as a LEB128 number; then the
  country's number, one byte. A run lasts until the next one starts; the last one, to the end.

Small gaps between blocks (under 16 blocks of 256: space not given out, or given out and returned)
count as the country before them: nobody can be seen at such an address anyway, and the table
stays under 300 KB. Larger gaps are runs of no country. The registry after each country is the
one that gave it the most addresses, for grouping countries by region.
"""

import ipaddress
import sys

SOURCE = "https://ftp.ripe.net/pub/stats/ripencc/nro-stats/latest/nro-delegated-stats"
REGISTRIES = {"afrinic", "apnic", "arin", "lacnic", "ripencc"}
# Gaps of fewer blocks of 256 than this count as the country before them.
SMALL_GAP = 16


def read(path):
    serial = None
    blocks = []
    with open(path, encoding="ascii", errors="replace") as f:
        for line in f:
            fields = line.rstrip("\n").split("|")
            if serial is None and len(fields) >= 3 and fields[0].isdigit():
                serial = fields[2]
                continue
            if len(fields) < 7 or fields[2] != "ipv4" or fields[1] == "*":
                continue
            registry, country, status = fields[0], fields[1], fields[6]
            if status not in ("assigned", "allocated") or registry not in REGISTRIES:
                continue
            if len(country) != 2 or not country.isalpha() or not country.isupper():
                continue
            start = int(ipaddress.IPv4Address(fields[3]))
            count = int(fields[4])
            blocks.append((start >> 8, (start + count + 255) >> 8, country, registry, count))
    if serial is None or not blocks:
        sys.exit(f"{path} doesn't look like delegated statistics")
    return serial, sorted(blocks)


def runs(blocks):
    out = []
    end = 0
    for start, stop, country, _, _ in blocks:
        # Within a block already counted (the lists don't overlap, but in case they ever do).
        if stop <= end:
            continue
        if start - end >= SMALL_GAP and (not out or out[-1][1] is not None):
            out.append((end, None))
        if not out or out[-1][1] != country:
            out.append((max(start, end), country))
        end = max(end, stop)
    if end < 1 << 24:
        out.append((end, None))
    return out


def leb128(n):
    out = bytearray()
    while True:
        byte = n & 0x7F
        n >>= 7
        if n:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def main():
    if len(sys.argv) != 3:
        sys.exit("usage: ipv4-countries.py NRO-DELEGATED-STATS OUTPUT")
    serial, blocks = read(sys.argv[1])
    by_registry = {}
    for _, _, country, registry, count in blocks:
        totals = by_registry.setdefault(country, {})
        totals[registry] = totals.get(registry, 0) + count
    countries = sorted(by_registry)
    if len(countries) > 255:
        sys.exit("more than 255 countries: the format needs a wider number")
    number = {c: i + 1 for i, c in enumerate(countries)}
    registry_of = {c: max(sorted(t), key=lambda r: t[r]) for c, t in by_registry.items()}
    header = (
        "crosscom-ipv4-countries 1\n"
        f"source: {SOURCE} serial {serial}\n"
        "countries: " + " ".join(f"{c}:{registry_of[c]}" for c in countries) + "\n\n"
    )
    body = bytearray()
    previous = 0
    for k, (start, country) in enumerate(runs(blocks)):
        if k > 0 and start <= previous:
            sys.exit(f"runs out of order at block {start}")
        body += leb128(start - previous)
        body.append(number[country] if country else 0)
        previous = start
    with open(sys.argv[2], "wb") as f:
        f.write(header.encode("ascii"))
        f.write(body)
    print(f"{sys.argv[2]}: {len(countries)} countries, serial {serial}, {len(header) + len(body)} bytes")


if __name__ == "__main__":
    main()
