"""Compare compressors on uncompressed checkpoint IMAGES, and say how many
pages differ between two images of the same size given with --pages."""

import os
import subprocess
import sys
import tempfile
import time

COMPRESSORS = {
    "gzip -1": (["gzip", "-1", "-c"], ["gzip", "-dc"]),
    "pigz -1 -p 4": (["pigz", "-1", "-p", "4", "-c"], ["pigz", "-dc"]),
    "igzip -1": (["igzip", "-1", "-c"], ["igzip", "-dc"]),
    "zstd -1": (["zstd", "-1", "-T1", "-qc"], ["zstd", "-dqc"]),
    "lz4 -1": (["lz4", "-1", "-qc"], ["lz4", "-dqc"]),
}


def timed(command, source, target):
    started = time.monotonic()
    subprocess.run(command, stdin=source, stdout=target, check=True)
    return time.monotonic() - started


if sys.argv[1] == "--pages":
    with open(sys.argv[2], "rb") as old, open(sys.argv[3], "rb") as new:
        total = changed = 0
        while page := new.read(4096):
            total += 1
            changed += page != old.read(4096)
    print(f"{changed / total:.1%} of {total} pages differ")
    sys.exit()

for path in sys.argv[1:]:
    size = os.path.getsize(path)
    with open(path, "rb") as image:
        while image.read(1 << 24):
            pass  # so that every compressor finds it in memory
    print(path)
    for name, (compress, expand) in COMPRESSORS.items():
        with tempfile.TemporaryFile() as packed:
            with open(path, "rb") as image:
                write = size / timed(compress, image, packed) / 1e6
            left = packed.tell() or os.fstat(packed.fileno()).st_size
            packed.seek(0)
            read = size / timed(expand, packed, subprocess.DEVNULL) / 1e6
        print(f"  {name:13} {left / size:4.0%}  write {write:5.0f} MB/s  read {read:5.0f} MB/s")
