"""Hold about 300 MB of one KIND of data for some SECONDS, or work on it."""

import array
import os
import random
import sys
import time

kind, seconds = sys.argv[1], float(sys.argv[2])
end = time.monotonic() + seconds


def doubles(count):
    return array.array("d", (random.random() for _ in range(count)))


if kind == "heap":  # Python integers, strings and a table of them
    numbers = [random.randrange(1 << 60) for _ in range(3_000_000)]
    held = {n: str(n) for n in numbers[:1_200_000]}
elif kind == "doubles":  # like results or weights
    held = doubles(32_000_000)
elif kind == "smooth":  # like a grid
    held = array.array("d", (i * 0.25 for i in range(32_000_000)))
elif kind == "sieve":  # one byte for each number
    held = bytearray(b"\1") * 250_000_000
    for p in range(2, 2000):
        if held[p]:
            held[p * p :: p] = bytes(len(range(p * p, len(held), p)))
elif kind == "random":
    held = os.urandom(250 << 20)
elif kind == "search":  # keeps the few results that it finds
    held = {random.randrange(1 << 60): (i, str(i)) for i in range(1_500_000)}
elif kind == "table":  # looks values up and changes none
    held = doubles(20_000_000)
elif kind == "descent":  # updates every weight in each step
    held = doubles(20_000_000)
else:
    sys.exit(f"unknown kind {kind}")
print("ready", flush=True)
while time.monotonic() < end:
    if kind == "search":
        n = random.randrange(1 << 60)
        if pow(n, 65537, 1000003) == 1:
            held[n] = (n, str(n))
    elif kind == "table":
        held[random.randrange(len(held))]
    elif kind == "descent":
        for i in range(0, len(held), 1000):
            held[i : i + 1000] = array.array("d", [x * 0.999 for x in held[i : i + 1000]])
    else:
        time.sleep(1)
