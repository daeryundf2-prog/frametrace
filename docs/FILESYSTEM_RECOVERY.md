# Filesystem Recovery Workflow

FrameTrace can now use external Sleuth Kit command-line tools for first-pass file-system-aware inspection and inode recovery from raw images.

This is separate from signature carving:

- `carve-file` scans byte ranges for contiguous video signatures.
- `inspect-image` asks Sleuth Kit to list active and deleted directory entries from a file system.
- `recover-inode` asks Sleuth Kit `icat` to extract one metadata/inode address into a derived artifact.

## Prerequisites

Install The Sleuth Kit tools and keep these binaries in `PATH`:

```text
mmls
fls
icat
```

FrameTrace records command versions, command arguments, source image path, partition offset, output paths, hashes, and chained audit fields in `evidence/logs/tsk-audit.jsonl`.

## Inspect A Raw Image

For a full disk image with a partition table:

```bash
cargo run -- inspect-image ./case-001 ./case-001/evidence/images/blackbox.raw
```

FrameTrace runs:

- `mmls` to discover partition offsets.
- `fls -r -p -o <offset>` to recursively list file names.

If `mmls` finds an allocated partition, the first allocated start sector is used. If the image is already a file-system image, or the offset must be examiner-selected, pass it explicitly:

```bash
cargo run -- inspect-image ./case-001 ./case-001/evidence/images/blackbox.raw --partition-offset 2048
cargo run -- inspect-image ./case-001 ./filesystem-only.img --partition-offset 0
```

Outputs:

```text
db/filesystem/tsk-inspection-*.json
db/filesystem/tsk-files-*.jsonl
evidence/logs/tsk-mmls-*.txt
evidence/logs/tsk-fls-*.txt
evidence/logs/tsk-audit.jsonl
```

## Recover One Inode

Use an inode/metadata address from the `fls` output:

```bash
cargo run -- recover-inode ./case-001 ./case-001/evidence/images/blackbox.raw 1304-128-1 --partition-offset 2048 --recover-deleted
```

Default recovered outputs are written under:

```text
artifacts/recovered/filesystem/
```

Recovered files are labeled `candidate-unvalidated`. Validate playback, container structure, timestamps, and source context before reporting them as usable evidence.

Run `validate-artifact` after recovery to record the first container/playability result:

```bash
cargo run -- validate-artifact ./case-001 ./case-001/artifacts/recovered/filesystem/inode_1304-128-1.bin
```

## Boundaries

- The source image is not modified.
- `recover-inode` does not reconstruct proprietary DVR circular file systems by itself.
- Fragmented/deleted files may be incomplete depending on file-system reuse and overwrite state.
- Inode recovery is examiner-directed; FrameTrace does not automatically bulk-export every deleted file.
- E01 images should be imported to raw first with `import-e01`, then inspected with `inspect-image`.

## References

- Sleuth Kit `mmls`: https://sleuthkit.org/sleuthkit/man/mmls.html
- Sleuth Kit `fls`: https://www.sleuthkit.org/sleuthkit/man/fls.html
- Sleuth Kit `icat`: https://www.sleuthkit.org/sleuthkit/man/icat.html


## Batch recovery from the viewer

The viewer lists deleted video candidates (fls entries flagged deleted +
video_candidate) as records of kind "candidate". Select them and download the
selection list, then run:

```text
frametrace.exe recover-batch <CASE_DIR> <IMAGE.raw> selection.json --partition-offset <offset>
```

Each recovery is audited (recover-inode events) and the batch outcome is
chained into artifacts/logs/batch-log.jsonl. Recovered outputs stay
candidate-unvalidated until validate-batch / playback review.

## Extracting allocated (live) videos: `--allocated-videos`

```text
frametrace.exe recover-batch <CASE_DIR> <IMAGE.raw> --allocated-videos --partition-offset <offset>
```

copies every allocated (not deleted) video candidate of the newest
`inspect-image` listing out of the image with `icat` (no `-r`), keeping the
image's folder tree under:

```text
artifacts/extracted/<image path>
```

An indexed file reserves its extraction path by image, partition offset and
inode. Bulk and on-demand copies share that reservation, including collision
names such as `~__src…`. The original path in `listed_source.card_path` supplies
the recorder name and camera pairing.

A card's volume is recognised by its content: `inspect-image` stores a digest
of it as `volume_key`. On FAT32, exFAT and NTFS it covers the directory of the
file system (names, sizes, times, places, deleted entries) and up to four
places inside every recording. Access times and dirty flags are left out, so
mounting a card does not change it. Another file system is digested whole up
to 4 GiB; of a larger one the first 8 MiB and 4096 places are read. A moved,
copied or E01 version of an inspected image therefore keeps its records, marks
and extracted files. Another card with equal file names, a later image of the
same card and an image saved over the same path get their own.

The digest does not read every byte. An image with the digest of an inspected
volume shares its records only when all footage of the two is equal: every
recording and the free space are compared byte for byte when both images are at
hand, with the progress shown as the job `compare-images`. A difference makes it
another volume (`<digest>+2`). When the other image is not at hand, or cannot be
read, only what was read out of that volume is compared; the viewer and the
report then say `영상 전체를 비교하지 않음` for the image until it is inspected
with both at hand. Each decision is an `identify-image-volume` entry of
`evidence/logs/tsk-audit.jsonl`.

Extracting, `recover-inode` and `scan-deleted` refuse a path whose image was
replaced since its inspection until it is inspected again.
An image file counts as unchanged by its size, file number and time of change.
FAT and exFAT drives have no time of change; there the volume is read again
before anything is read out of the image. An image that only got another time is
taken for the same one without a warning; its entry says `touched`, not `same`.

A hash of a file that was read out of an image is stated by one rule, in the
viewer, the report, the re-hash, the sign-off and the hash lists: the bytes the
image named beside it holds for that name, size and inode were read and equal
the bytes of the file, and neither the image nor the file changed since. Nothing
else counts, neither the same path, an equal `volume_key` nor the extraction
record. The rule covers live videos, deleted finds and recovered inodes.

`make-review`, `make-report`, `recover-batch` and `qa anomalies --rehash` compare
what has not been compared (with progress, job `compare-read-outs`), and the
workstation does so after it read a video out. Each answer is a
`compare-read-out` entry of the tsk audit lane, bound to the image and the file
as they were. An index row and a deleted find also keep the stamp of the image
they were made from (`image_stamp`). When only that differs (the image was set
read-only, renamed or copied back), a file is compared again: it keeps its hash
when it equals the image now and was what the image held as indexed, and the
digest of the volume is the same. Otherwise `색인한 뒤 이미지가 바뀜` is shown if
bytes were found to differ, and `이미지 파일의 기록 시각이 색인 때와 다름, 내용이
바뀌었는지는 모름` if not, until the image is inspected and indexed again:
`이미지 다시 색인` under the video, or `confirm-read-outs <CASE_DIR> --reindex`.
For an index of an older version the times of the image file decide. On FAT, exFAT and network drives without a time of change a report
compares again each time. When the image is not at its path, was replaced, or
gives the name to another file, `확인 안 됨` is shown with the reason. Such a file is
still played, with its proxy, picture and length. A file that differs from its
image gives none of these. A file that is no longer what was confirmed is a `mismatch`
of the re-hash, with the image or without it. A card that was read directly is no image: its finds
keep the hash of the read-out.

`다시 확인` under the video (`confirm-read-outs <CASE_DIR>`) compares all such
files at once. One that differs is renamed to `<name>__aside_<hash>.<ext>`
(`set-aside-read-out`) and the video is read out of the image again, provided the
image was inspected by a version that records the volume; else the command asks
for a new inspection first.

Inspections of older versions have no such digest. They match by image path,
or by an identical listing when the image is no longer at that path.

The first inspection keeps `fls:<inode>` IDs. Other volumes use
`fls:<source key>:<inode>` in the listing, deleted scan and selection.
A scoped selection must match the supplied image and partition. Legacy
unscoped selections still use the explicitly supplied volume. In a case of an
older version the unscoped IDs stay with the volume whose deleted videos were
searched first, else with the one inspected last.

The workstation's E01 pipeline no longer copies everything up front: after
`inspect-image` it runs `index-image-files`, which indexes every live video
of the listing under the path this command would extract it to, and each clip
is read out of the image (the same audited `icat` copy) the first time it is
played, exported or validated. `recover-batch --allocated-videos` remains for
a full copy; its items run on a small worker pool (`FRAMETRACE_EXTRACT_JOBS`
overrides the count) and share a per-inode lock with those on-demand reads.
The run ends with a `recover batch result: requested=… ok=… failed=…
skipped=…` line and exits with code 5 when any item failed. Without Sleuth
Kit or an inspection, the evidence folder is indexed as before.

- **Not a recovery.** Each copy is logged in `evidence/logs/tsk-audit.jsonl`
  as an `extract-inode` event (`recover_deleted:false`). Only `recover-inode`
  events are filesystem *recoveries*: extracted files never appear in the
  viewer's Recovery/Filesystem tree, the carved/recovered metric or the
  report's "파일시스템 복구" technique rows. They are indexed by scan-folder
  as ordinary video records. The tsk audit table of the report still lists
  the `extract-inode` events (audit trail).
- **Derived source.** scan-folder registers `artifacts/extracted` (or a folder
  in it) with the evidence-source kind `derived-extracted`, not `folder`: the
  original evidence is the forensic image.
- **Names.** Image paths keep folder names and extensions; `..`, roots, drive
  letters, characters Windows forbids (`<>:"/\|?*`), trailing dots/spaces and
  device names (`CON`, `NUL`, `CONIN$`, `CONOUT$`, `COM1`-`COM9`, `COM¹`-`COM³`,
  `LPT1`-`LPT9`, `LPT¹`-`LPT³` — these get a `_` prefix) are cleaned.
- **Never overwritten, never confused.** An existing file is kept and the item
  reported `skipped` only when a tsk audit record proves it is this item's own
  earlier output (same output path, volume, partition offset, inode and size)
  and its SHA-256 is still the recorded one. When the image is not the very
  file it was read from, the file is also compared with what the image holds.
  An item that differs is reported `failed`; the file is not overwritten.
  A different source that maps to the same name — `/DCIM/Clip.MP4` vs
  `/DCIM/clip.mp4` on a case-insensitive Windows volume, `a:b.mp4` vs
  `a_b.mp4` after cleaning, another image or partition in a reused case — is
  written as `<name>__ino<inode>.<ext>` (then `…_001`, …). Deleted-file
  recovery (`{inode}_{name}` under `artifacts/recovered/filesystem`) uses
  `__off<offset>` the same way. Reruns find the same names again, so they never
  create extra copies (a 0-byte source included). The lazy index applies the
  same proof: a listed video whose path already holds another source's file is
  indexed (and later read out) under its `__ino<inode>` name.
- **Disk space.** Before each file the batch needs 1 GB free on the case
  volume plus, for every parallel worker, the largest of the files extracted
  so far and this file's listed `fls -l` size (when the inspection listed
  sizes), and otherwise stops with
  "insufficient disk space for further extraction" (the remaining items are
  reported failed; finished files are kept and skipped on the rerun).
- **Interrupted runs.** Each file is written to a pid-tagged `.part` and only
  published when complete. The server's cancel sweep and the next
  recover-batch remove stale `.part` files anywhere under
  `artifacts/extracted` (subfolders included).
- `artifacts/extracted` is packaged with the case (`package-case`).
- **Known limits.**
  - The "same earlier output" check compares absolute paths. After the case
    folder or the image moves to another path or drive, a rerun treats every
    item as a different source and extracts a second copy as
    `<name>__ino<inode>` (nothing is overwritten; the copies are indexed
    twice).
  - An image file whose name looks like FrameTrace's own in-progress files
    (`.x.ft1234.part…`) is extracted with a `_` prefix so the stale-`.part`
    sweep never removes it.
  - Cases extracted by the PR #6 build before this change logged allocated
    extractions as `recover-inode`; the viewer and report still list those
    records under filesystem recovery until the case is extracted again.
  - "New folder" refuses a parent path that passes through any link,
    junction or folder-mounted volume (`C:\Mount\Data`), and on Unix any
    symlinked ancestor such as a linked `~/Documents`; the error names the
    link. Pick the real folder instead.
