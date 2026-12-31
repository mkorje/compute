# Compressing checkpoint images

On 2026-12-30 these scripts compared ways to make checkpoints smaller or
faster ([#188]). They ran in a cloud container with 4 cores and images in the
page cache, so only the ratios between the numbers carry over to a worker.
All jobs were Python programs with about 300 MB of one kind of data.

`hold.py KIND SECONDS` is such a job. `compare.py IMAGE...` measures
compressors on its image, which `DMTCP_GZIP=0` keeps uncompressed, and
`compare.py --pages OLD NEW` counts the pages that differ.

## DMTCP images

Size after compression, and MB/s of the image written and read back:

| | heap | doubles | smooth | sieve | random |
|---|---|---|---|---|---|
| `gzip -1` | 24%, 112, 415 | 84%, 31, 166 | 15%, 124, 451 | 12%, 131, 484 | 89%, 34, 397 |
| `pigz -1 -p 4` | 24%, 388, 294 | 84%, 103, 137 | 15%, 434, 318 | 12%, 522, 316 | 89%, 153, 537 |
| `igzip -1` | 24%, 663, 695 | 84%, 545, 330 | 16%, 483, 808 | 11%, 538, 697 | 89%, 650, 1392 |
| `zstd -1` | 21%, 494, 1161 | 83%, 621, 709 | 11%, 323, 313 | 10%, 370, 626 | 89%, 1176, 2539 |
| `lz4 -1` | 34%, 1223, 1398 | 90%, 954, 1819 | 47%, 1029, 679 | 24%, 1347, 973 | 90%, 1031, 1792 |

The job stands still while DMTCP pipes its image through the compressor.
igzip, from Intel's ISA-L, writes 4 to 19 times as fast as gzip, on one core
and to the same size. It also keeps the format, so every DMTCP and `gzip -t`
read its images. compute's DMTCP therefore uses it. A requested checkpoint of
the random job went from 8.3 to 1.4 seconds, and that of the heap job from
3.3 to 1.5. A planned stop allows a minute, so gzip limited such jobs to some
2 GB.

zstd and lz4 would need changes to how DMTCP reads images, for a gain that a
disk seldom keeps up with. An older compute could not restore them either.

## CRIU images

CRIU 4.3 can compress with LZ4 (`--compress`), if built with it, which
nixpkgs does not do. The time that the job was frozen, and the size:

| | heap | doubles | smooth | sieve | random |
|---|---|---|---|---|---|
| plain | 149 ms, 276 MB | 129 ms, 249 MB | 156 ms, 249 MB | 151 ms, 280 MB | 148 ms, 255 MB |
| LZ4 | 403 ms, 96 MB | 172 ms, 246 MB | 519 ms, 124 MB | 572 ms, 63 MB | 210 ms, 252 MB |

compute leaves this off. It helps most where CRIU is used least: CRIU saves GPU
jobs, whose weights compress no better than the doubles. Other jobs use it only
on request, or if DMTCP cannot save their program. An older compute could not
restore the images, and real CUDA jobs have yet to be restored from any. To
turn it on, add `lz4` to CRIU's `buildInputs` in flake.nix and `--compress` to
the dump in src/bin/compute-keeper.rs. A restore finds out by itself.

## Incremental images

DMTCP has none. CRIU can leave out pages that have not changed since the last
dump, if the kernel tracks them. NixOS's does. Between two dumps 20 seconds
apart, 0.0% of the pages of a search that keeps the few results it finds
differed, 0.0% of those of lookups in a table, and 97% of those of a gradient
descent.

So this would save nearly all writes of some jobs and none of others. It is
not worth its price now:

- Each image needs all those before it, back to a full one. compute keeps two
  checkpoints so that one damaged file cannot cost both, retires the older
  ones, and goes back to any it keeps. All of that assumes images that stand
  alone.
- A GPU job's VRAM moves to host memory for each dump, so all of it counts as
  changed.

Look at this again if a CRIU job turns up that holds many gigabytes, changes
few of them, and stands still for long.

[#188]: https://github.com/mkorje/compute/issues/188
