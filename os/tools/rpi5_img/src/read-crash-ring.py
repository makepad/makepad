"""Replay a retained 64 KiB MakepadOS Pi 5 crash ring from standard input."""
import struct
import sys
import zlib

ring = sys.stdin.buffer.read(65536)
if len(ring) != 65536:
    sys.exit("Expected 64 KiB of retained RAM")

records = {}
latest = None
mask = (1 << 64) - 1
for slot in range(512):
    row = ring[slot * 128:(slot + 1) * 128]
    magic, seq, size, data, crc = struct.unpack("<8sQI104sI", row)
    if magic != b"MPCRING1" or seq % 512 != slot or not 1 <= size <= len(data):
        continue
    if crc != zlib.crc32(row[:124]):
        continue
    records[seq] = data[:size]
    if latest is None or ((seq - latest) & mask) < (1 << 63):
        latest = seq

if latest is None:
    sys.exit("No valid MakepadOS crash records at this address")
for age in reversed(range(512)):
    sys.stdout.buffer.write(records.get((latest - age) & mask, b""))
