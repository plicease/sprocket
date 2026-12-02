# Disk imaging and preservation

**Status:** Implemented (2026-10-23) as described under [decisions](#decisions) and [implementation](#implementation), and tested on Linux and in DOSBox-X; not yet on real hardware. Imaging is read-only.

## Goals

- Capture logical contents of floppy disks and hard disks through the vintage machine's available disk interfaces.
- Preserve enough metadata to interpret the image and understand unreadable regions.
- Distinguish source-media failures from serial-link failures and host-side write failures.
- Never silently substitute zero-filled data for unreadable sectors without recording that substitution.
- Support non-PC clients and non-512-byte logical units in the protocol design.

## Initial DOS implementation

Use DOS/BIOS-appropriate low-level disk access (initially BIOS INT 13h) to discover and read available devices. The DOS client must run on 8086/8088-compatible systems and should work with non-FIFO UARTs. Avoid assuming Enhanced Disk Drive (EDD) extensions exist; CHS support is needed for older hardware. Validate geometry and read bounds carefully; document BIOS-specific limitations.

**Important:** A DOS drive letter (`C:`) is not a BIOS drive number (`0x80`); user-facing commands must identify devices unambiguously and require confirmation before large reads.

## Platform-neutral storage descriptors

The client reports the storage access modes it actually supports, such as:

- Fixed-size logical units: size in bytes, number of units, and range limits.
- Geometry-oriented CHS access when relevant.
- Future track/record-based or format-specific modes.

Apple II DOS 3.3 sectors can be 256 bytes; ProDOS blocks are 512 bytes. A fixed 512-byte unit in the wire protocol would be a mistake. Track/sector organization, sector skew, and controller-specific behavior must remain representable where required.

## Image outputs

**Proposal:** write a raw data image where the source is representable as uniform fixed-size units, plus a machine-readable sidecar manifest containing:

- Source platform/client and reported device identity.
- Unit size/count, addressing method, and available geometry.
- Capture timestamps and host/client versions.
- Per-unit or per-range read status, retries, and substituted data policy.
- Image length and a host-computed digest (e.g. SHA-256).

For nonuniform media, choose a format appropriate to the source rather than forcing a misleading raw-sector image. File naming and formats are under [decisions](#decisions); the manifest's exact schema is settled with the first implementation.

## Failure behavior

Read each requested range; on media error, retry only within a bounded policy, report exact failed addresses, and continue only when the operator's selected policy allows it. Host should mark images with missing data as **incomplete**, not successful. CRC/retry at the serial layer cannot repair a source disk read failure. If a transfer is interrupted, the partial image and its progress map are kept so that imaging can resume (below).

## Resumable imaging

A hard disk at serial speeds takes hours: about 80 MB at 38400 baud is roughly six hours of payload alone, and at 9600 nearly a day. An interruption (a power cut, a dropped cable, a crashed host or client) must not mean starting again. Resume is a **host feature**: `STORAGE_READ` is idempotent and addresses units directly, so no protocol change is needed. It is separate from resuming a file upload, which stays deferred.

### Persistent state

Next to the image file, the host keeps a **progress map** recording, per unit or per range:

- **captured**: the bytes are in the image and durable;
- **missing**: not yet read, or the outcome is unknown (for example, the host gave up waiting for a response);
- **failed**: the client reported a read error, with its platform code (e.g. the BIOS status);
- the number of read attempts and the `retries` value used.

It also records the source identity (below), the unit size and count, and the host and client versions. The image file's length never implies completeness: an image can be full length with failed or missing units, and a sparse or preallocated file says nothing about which units were written.

### Crash safety

- A unit is marked **captured only after its bytes are durable**: the host writes the data, syncs the image file (`fsync`), and only then records the units in the map.
- The map is updated by writing a new copy and renaming it over the old one (or by appending checksummed records to a journal), so that a crash leaves either the old map or the new one.
- On load, a map that is torn or fails its checksum is **refused**, and the image and map are left untouched. Nothing then says which of the image's units are good, and the image may hold units of failing media that cannot be read again, so rereading into it could destroy them. The operator images to a new file, or moves the old files aside. A valid map that does not match the image (an image shorter than the map says) is treated conservatively: every unit beyond the image's end is **missing**, and is read again.
- Syncing after every response would be slow; the host may batch, as long as no unit is marked captured before a sync that covers it.

### Restarting

1. Reload the map and image, and start a new session.
2. Re-enumerate with `STORAGE_LIST` and **validate that the source is the same disk**: unit size and count, geometry, and capacity must match. A BIOS drive number and geometry alone do not identify a disk, so the host also compares a fingerprint taken at the start, such as the hashes of a few fixed units (unit 0 and a handful spread across the disk), read again on resume. If anything differs or cannot be checked, the host stops and asks the operator to confirm before continuing. In particular, if a fingerprint unit **cannot be read** on resume (a read error, or no response), the source identity is **unverified**: the host never treats an unreadable unit as a match, never silently drops it from the fingerprint, and does not continue without explicit operator confirmation, which it records in the manifest.
3. Request only **missing** ranges. Requests need not be in order, and a failed unit never stops the pass: it is recorded and the host moves on.
4. Afterwards, the operator may run **recovery passes** over failed and suspect units with a different retry policy (see marginal media).

The image is reported as **complete** only when every unit is captured, and as **incomplete** otherwise, with the counts of missing and failed units.

## Marginal media

A unit that read successfully may still be wrong or unstable on a failing disk. The host's imaging policy, not the protocol, decides how to treat it:

- A unit that failed, or was reported as suspect (good data with a platform status such as BIOS `11h`, ECC-corrected), can be read again in a later pass. Each new `STORAGE_READ` rereads the medium ([protocol v1](protocol-v1.md#rereads)).
- Rereads that return **different** successful data are all kept, in a sidecar with each read's hash, the time, the attempt number, the `retries` value, and the client's status. The image holds one chosen version (the first, or the majority once there are three or more), and the map marks the unit as **conflicting** so that nothing claims it is certain.
- The final manifest lists failed, suspect and conflicting units separately.

## Verification

- Validate received payloads via protocol checksums and sequence tracking.
- Verify final image size and host digest.
- Where practical, optionally reread the source and compare independently; host hashing alone proves artifact integrity, not correctness of source reads.
- Preserve source-read error maps for later recapture attempts.

## Safety

No disk-writing/restoration commands in the initial implementation. Avoid making the source writable unnecessarily. File destinations on the host must be explicit; refuse accidental overwrite by default.

## Preservation limits

BIOS/logical reads do not preserve magnetic flux, weak bits, timing, copy-protection tricks, or some nonstandard formats. SPROCKET is a logical imaging tool, not a replacement for flux-imaging hardware.

## Decisions

Agreed on 2026-10-23 for Milestone 4.

- **Host command.** `sprocket image --port … --list` shows the server's disks; `sprocket image --port … --device N --output NAME.img` images one. Running the same command again with an existing progress map resumes. It refuses to overwrite an image that has no map, and asks for confirmation before a large read.
- **Files.** `NAME.img` is the raw image. `NAME.img.json` is the manifest (JSON): source, geometry, host and client versions, counts of captured, missing, failed, suspect and conflicting units, and the image's SHA-256. `NAME.img.map` is the progress map: a list of unit ranges with their state, attempts and platform codes, replaced by writing a new copy and renaming it, and protected by a checksum.
- **Disks are opt-in on DOS.** `SPROCKET SERVER` offers disks only when started with a switch (`/D`), as `/W` gates writes, and only then advertises `STORAGE_LIST` and the `STORAGE_READ` capabilities. Imaging is read-only, but a raw disk includes deleted files and free space.
- **Geometry.** INT 13h function 08h for drive parameters, with hard disks counted from the BIOS data area and floppies from the equipment word. For a floppy, function 08h gives the drive's geometry, not the disk's, so the client probes the inserted media. A probe can be wrong (a bad sector on track 0, or an unusual format), so descriptors also carry the drive's geometry (meta tag 2), the client accepts CHS reads anywhere within it, and the host shows a probed geometry for confirmation before imaging. The prompt also takes a format name or C/H/S as its answer. `--format` (`360`, `720`, `1200`, `1440`: the conventional IBM PC formats, not a promise about the medium) or `--geometry C/H/S` gives one instead and skips that question; either is checked against the drive's geometry, and they cannot be combined. Without either, `--yes` refuses a removable disk rather than image by a guess. The map and manifest record the geometry imaged by, and, when the operator gave it, the geometry the device reported; a resumed image keeps its geometry. A BIOS without function 08h (the original 1981 PC/XT BIOS) is not supported at first.
- **Large disks.** CHS only at first, with capacity reported as the BIOS gives it. The EDD extensions (functions 41h/42h) become the linear-addressing path when a disk needs them.
- **Retries and fill.** By default the host asks for 3 client-side retries per unit, with a disk reset between attempts. Unreadable units are zero-filled in the image and always recorded as failed in the map and manifest, never only in the image.
- **DMA boundary.** INT 13h fails (status 09h) when a read buffer crosses a 64 KB physical boundary, which depends on where DOS loads the program. The client detects this and reads through a bounce buffer.
- **Labels.** A descriptor's label gives the BIOS drive number, kind and size, with a drive letter only for floppies (for example `"BIOS 80 fixed 79.8M"`): which hard disk partition is `C:` is not reliable from the BIOS alone.
- **Payload size: to be measured.** The DOS program accepts 1024-byte payloads, so a `STORAGE_READ` response carries one 512-byte unit (two would need 1031 bytes). The protocol allows 4090, enough for seven. The buffer size becomes a build constant, both sizes are timed on real hardware, and the result decides the default.
- **Allocated-only imaging ([#13](https://github.com/plicease/sprocket/issues/13)) was out of scope for Milestone 4,** but nothing here was to rule it out. It needs no protocol change, since the host chooses which units to read. So: the host plans every read; the image is written at unit offsets into a file of full logical size, never appended, so skipped ranges can be sparse holes; the map can record ranges deliberately not read (as distinct from missing or failed); and the manifest records the imaging mode. It was added later: [allocated-only imaging](#allocated-only-imaging---mode-allocated).

## Implementation

- **Host.** `src/imaging/`: `capture.rs` runs a capture; `map.rs` is the progress map; `manifest.rs` the manifest; `reads.rs` the reread log. `sprocket serve --disk FILE` offers an image file as a disk, which is how the host side is tested end to end.
- **Progress map** (`NAME.img.map`). JSON: the source's descriptor and client, the imaging mode (`raw` or `allocated`), the plan of an allocated image once made, the start time, the fingerprint (unit numbers and SHA-256s), operator confirmations, and runs of units with the same state (`missing`, `captured`, `failed`, `skipped`), attempts, `retries`, platform code, conflict flag, and for a captured unit the count and last code of rereads that failed. A final `crc32 XXXXXXXX` line protects it. It is replaced by writing a temporary file and renaming it. A unit is marked captured only after the image is synced past it.
- **Manifest** (`NAME.img.json`). `format` (`sprocket-image`) and `version` (1), the image's name, length and SHA-256, `status` (`complete` or `incomplete`), `mode` (`raw` or `allocated`), `fill` (`zero`, for failed and skipped units alike), the source (with the server's advertised `host` and the disk's `volumes`, [below](#new-images-by-question---ask)), host version, start and finish times, counts, and lists of failed, suspect, conflicting and missing unit ranges (with attempts, codes, and failed rereads), plus the fingerprint, the confirmations, `reads`, which names the reread log if there is one, and `naming` for an image named by `--ask`. It is rewritten from the map at the end of every run.
- **Recovery passes** (`--recover N`). These run after every unit has been read. Each pass rereads the failed, suspect and conflicting units one at a time. A failed unit that reads is captured. A suspect unit that rereads the same data with no status loses that status; with a status, it stays suspect. A captured unit whose reread fails keeps its data and that data's status, and the failure is recorded beside them (a count of failed rereads and the last one's code), which makes the unit suspect for good. When a reread differs from the data in the image, the earlier version and the new one go in the reread log (`NAME.img.reads`), and the unit becomes conflicting for good. Every later reread of it is logged, and the image holds the first version, or the majority once there are three or more reads. The log is JSON lines, each holding a unit, its SHA-256, time (absent for the first version, whose time was not recorded), attempt, `retries`, status and data in hex. Each line is synced before the map changes.
- **DOS.** `client/dos/src/storage.c` answers the requests; `biosdisk.c` does the INT 13h work. Only CHS is offered (`STORAGE_READ` by linear unit gets `UNSUPPORTED`). The floppy probe reads the last sector of the first track for 36, 18, 15, 9 and 8 sectors; for 8 or 9 in a 1.2M drive, it reads cylinder 79 to tell 80 tracks from 40.

## New images by question (`--ask`)

Added on 2026-12-01 ([#40](https://github.com/plicease/sprocket/issues/40)) for imaging many disks of a few machines without assembling a file name or command each time. `sprocket image --ask` asks for the port and baud rate, calls the server, asks for the disk, confirms a probed floppy geometry, names the image, shows the name, and confirms before reading. The explicit form (`--device N --output NAME.img`), its resume, and the precedence of the command line, the environment and `--config` are unchanged.

- **Choices.** The port, baud rate and disk are each chosen with Left and Right and taken with Enter, one choice at a time, redrawn on its own line without clearing the screen or the scrollback (`src/prompt.rs`). The whole line is kept narrower than the terminal (its width from standard error, or 80 columns if that is not known), so that it never wraps and the redraw stays on one line: as room runs out, the key hint goes first, then the middle of the choice is replaced by `...` (keeping both ends, where names usually differ), and last the end of the question; the position (`[2/3]`) always stays, so choices shortened alike are still told apart. The choice taken is then printed in full. Ports carry their DOS names where there are conventional ones: `/dev/ttyS0` to `/dev/ttyS3` are `COM1` to `COM4` (`src/ports.rs`). The choices start at the values the environment, `--config` or the defaults give; `--port`, `--baud` and `--device` on the command line are used without asking. Esc, Ctrl-C, Ctrl-D or the end of input cancels, and nothing is written. The terminal is in raw mode only while a question is asked, and restored after it, so Ctrl-C works as usual while the host calls the server. Without a terminal on standard input and standard error, `--ask` stops at once.
- **Identity from the server.** The server may advertise the machine's name in `HELLO_REPLY` (a trailing field, [protocol v1 section 3](protocol-v1.md#hello_reply-client--host-0x81)), and reports each disk's volumes with their serial numbers (meta tag 3, [section 6](protocol-v1.md#meta-tag-3-volumes)). Neither changes the protocol's version: a peer that does not know them ignores them.
- **Naming.** `NAME-disc-FORMAT[-SERIAL][-DESCRIPTION].img` in the current directory (`src/imaging/naming.rs`), such as `miles-disc-1440k-1A2B-3C4D.img` or `julian-disc-80mb-dos-and-games.img`. `NAME` is the advertised machine name, or asked for. `FORMAT`, for a removable disk, is the name of the conventional PC floppy format with the chosen geometry (`160k`, `180k`, `320k`, `360k`, `720k`, `1200k`, `1440k`, `2880k`), or else that geometry as `CxHxS` (`80x2x21`, `82x2x18`), so that unusual formats are never rounded to a conventional name or to each other; without a geometry, its exact size in kilobytes. For a fixed disk it is the capacity imaged in megabytes of 1,048,576 bytes, whole from 10 MB (`80mb`) and to one decimal below (`2.9mb`). `SERIAL` is the volume serial number as DOS shows it (`1A2B-3C4D`) when the disk has exactly one volume and it has a serial; it is asked for when the server does not report volumes, and may be left empty. A disk with no volume, a volume without a serial, more than one partition, or an extended partition (alone or beside a primary one: its logical drives are not listed, so one serial cannot be said to name the disk) has no `SERIAL`, and then `DESCRIPTION` is required, so that such disks of one machine are not named alike; otherwise it is optional. Each part keeps ASCII letters, digits and `.`, in lower case, with every other run of characters made one `-`, at most 40 characters; the parts are joined by `-`, and the serial keeps the `-` DOS shows in it.
- **No reuse.** A name is refused if any file of an image by that name exists: the image, its map, manifest or reread log (`.reads`), or the map's or manifest's temporary file (`.map.tmp`, `.json.tmp`), counting a symbolic link that leads nowhere. The operator is asked for another description; the existing image is neither overwritten nor resumed (`sprocket image --device N --output NAME.img` resumes it). The capture checks all of them again as it starts, before writing anything (`Paths::existing` in `src/imaging/capture.rs`).
- **Orphaned files.** Any capture of a new image (one without a progress map), asked for or not, now refuses to start beside a manifest, reread log or temporary file left behind without its image and map, rather than replace it, append to it, or write through a dangling link; an existing image without a map is refused as before. Resuming an image whose map exists is unchanged, its manifest and reread log included.
- **Recorded identity.** The map's `source` (and so the manifest's) records `host`: `{"identity": "advertised", "name": "miles"}` when the server advertised a name, or `{"identity": "unknown"}` when it advertised none; absent in maps from earlier versions, which did not record it. It also records `volumes`, the serial numbers of the primary volumes the server reported (`null` for a volume without one), when it reported them, and `"extended_partition": true` when the disk has an extended partition, whose volumes are not in that list (the layout is not fully known). Separately, `naming` records the file name's parts and where each came from: `machine` and `machine_from` (`advertised` or `operator`), `format`, `serial` and `serial_from`, and `description`. An explicit capture records `host` and `volumes` too, but has no `naming`. The geometry, device and fingerprint are recorded as for any image.

## Resuming by choice (`--resume`)

`sprocket image --resume` resumes an unfinished image in the current directory without naming it on the command line, and only on the machine and disk it was imaged from (`src/imaging/resume.rs`, `wizard::resume`). It is a separate mode from `--ask`, which only starts new images, and from the explicit resume, `sprocket image --device N --output NAME.img`, which asks the operator when the disk cannot be verified (or continues with `--yes`).

- **Finding images.** It looks in the current directory, not below it, for progress maps (`NAME.img.map`), and judges each by its map alone, which must load with its checksum: an image's length or a manifest that says `complete` (which may be stale) never decides. An image is offered when its map shows units **missing**, or units a recovery pass would reread: **failed**, **suspect** by the client's status, or **conflicting**. One captured cleanly throughout is complete, and not offered. A unit suspect only because a reread failed is not counted: its data and the failure are already recorded, and recovery passes do not reread it.
- **Not offered, with a warning.** A map that does not load (torn, failing its checksum, another version), a map whose image is missing, an image longer than the disk its map describes, and a reread log that does not parse are reported and left untouched. So are images that cannot be verified: a map that does not record the machine's advertised name (made by a sprocket from before names were recorded, or while the server advertised none) or that has no fingerprint. The warning names the explicit command that resumes such an image with questions instead. An image shorter than its map says is offered, warning that the units past its end will be read again. With nothing to offer, `--resume` says so and fails without connecting or asking anything.
- **Choosing.** Images are offered in file-name order, one at a time, each with its file name, units captured and percentage, and its failed, suspect and conflicting counts; the choice is always asked, even of a single image. Then it shows the machine and disk the image was made from and what is left, and asks for the port and baud rate (as `--ask` does), the retries per unit on the server (`--retries`) and the number of recovery passes (`--recover`), each with Left and Right. Retries and passes are independent: retries repeat a failed read on the server within one request, and passes reread failed, suspect and conflicting units afterwards, one at a time. The retries start at the value from the command line, environment, `--config` or the default (3), offered among 0, 1, 2, 3, 5 and 10, with any other configured value added. When units need rereading, at least one pass is proposed, since without one they would not be reread. Options on the command line are used without asking; the environment and `--config` give the starting choices. The image's file name, description, device, geometry and source are its own, and never asked.
- **No links.** Every file of an image that exists (the image, map, manifest, reread log, and the map's and manifest's temporary files) must be a regular file. A symbolic link, even to a regular file or to nothing, a directory or anything else is reported and not offered, and never followed. The capture checks again before reading the map, and again just before its first write, and opens the image without following a link (on Unix), so a file replaced by a link after the choice is refused with its target untouched. The explicit resume still follows links, as before.
- **Unchanged since chosen.** The map's file is hashed as it is judged, and the image's length noted. Before connecting, the capture loads the map again and refuses it, with nothing changed, if its bytes no longer hash the same or the image's length differs: it never resumes against a map other than the one chosen. (Two processes resuming the same image at once are not prevented.)
- **Verification, strict.** Once connected, the server must advertise the machine name recorded in the map, before anything more is asked. The capture is then strict (`capture::Options::strict`): the disk must report the same kind, BIOS drive, unit size and count and geometry, the same volume serials and extended partition, and every fingerprint unit must read with the same hash. A BIOS drive or volumes that the map records must still be reported: a client that no longer reports them cannot be checked, and is refused. Only what the map never recorded (from a client that did not report it) is left uncompared. A difference, or anything that cannot be checked (a fingerprint unit that cannot be read, a server advertising no name, a map recording none), is an error, not a question: there is no override, and the image, map, manifest and reread log are left exactly as they were. Only after these checks may the image's length change. The same checks are made after a link restart. A disk is never identified by the file name or the description typed for it.
- **Resuming.** It then reads only the missing units, and rereads the failed, suspect and conflicting ones in the chosen recovery passes, with the usual crash safety; the fingerprint units are read again to verify the disk.
- **Options.** `--resume` cannot be combined with `--ask`, `--list`, `--output`, `--device`, `--geometry`, `--format` or `--yes`. With `--config`, the file's `device`, `output`, `geometry`, `format`, `list = true` or `yes = true` is an error naming the key, rather than ignored; its connection and capture settings (`port`, `baud`, `wait`, `retries`, `max_units`, `recover`, `trace`) apply.
- **Older maps.** Maps made before machine names were recorded, or while the server advertised no name, cannot be resumed with `--resume`, by design: nothing then says which machine was imaged. Resume them explicitly with `--device N --output NAME.img`, which checks the disk and asks.

## Allocated-only imaging (`--mode allocated`)

Added on 2026-12-01 ([#13](https://github.com/plicease/sprocket/issues/13)). A hard disk at serial speeds takes hours, and much of a DOS disk is often free space: `sprocket image --mode allocated` reads only what is needed to reconstruct the allocated contents of the disk's FAT filesystems, and writes it at its own offsets into a full-size raw image whose free clusters are holes. The image is an ordinary raw image of the disk's logical size, for loop devices, `fdisk`, `mtools` or QEMU. The default, `--mode raw`, is unchanged: every unit, including free space and deleted files.

**Allocated mode does not preserve deleted files, or anything else in free clusters.** Those read back as zeros. It is a copy of the filesystems, not of the disk, and not for forensics or recovering deleted data.

- **No protocol or DOS change.** The client only reads units; the host reads and interprets the partition table and FATs (`src/imaging/fat.rs`). A server that can be imaged raw can be imaged this way.
- **What is read.** Unit 0, then, on a fixed disk, the partition table's FAT partitions (types `01h`, `04h`, `06h`, `0Bh`, `0Ch` and `0Eh`) and the logical ones in an extended partition (`05h`, `0Fh`, `85h`), following its chain of extended boot records; on a removable disk, the volume whose boot sector is unit 0. For each volume, its boot sector (BPB) and every copy of its FAT. These are captured as they are read, as any unit is, so nothing is read twice, and planning resumes like the rest of a capture. Then everything is read except the **free clusters**: every partition table and gap (the rest of track 0, space between and after partitions), reserved sectors (boot sector, FAT32 FSInfo and backup boot sector), the FATs, a FAT12 or FAT16 root directory, the units after a volume's last whole cluster, the units of a partition past its volume's end, and every cluster whose FAT entry is not zero.
- **Which clusters are free.** A cluster is free only when every copy of the FAT gives it a zero entry, with the whole entry read in each copy (a FAT12 entry can span two sectors). Chains are never followed and directories are never read, so lost chains, clusters marked **bad** (`FF7h` and so on) or reserved, and anything else not zero are all read: allocation is decided by the FAT alone, and the conservative way. Where copies of the FAT disagree, a cluster either one allocates is read. Where any copy's entry cannot be read, its cluster is read, though the other copy says it is free: the copy that could not be read might be the one that allocates it. Units the fingerprint already read are kept, free or not.
- **Fails closed.** Allocated mode refuses, with the reason and nothing skipped, a disk where any of these holds: a partition of another type (Linux, NTFS, a boot manager's) or more than one extended partition; a partition table or extended boot record without its `55AAh` signature, unreadable, with an invalid status byte, or with more than two entries in an extended boot record; partitions that overlap, run past the disk's end (as the BIOS reports it), or a chain of logical partitions that links backwards or outside its extended partition; a boot sector that cannot be read, does not start with a jump (DOS 1 disks have no BPB), or has bytes per sector other than the disk's unit size or a BPB that is not self-consistent (sectors per cluster, reserved sectors, one or two FATs, media byte, a data area within the volume, a FAT large enough for its clusters, FAT32's fields); a volume larger than its partition; a partition type that disagrees with the FAT the boot sector describes (by its count of clusters, as DOS decides: type `01h` must be FAT12, `0Bh` and `0Ch` FAT32, and the others FAT12 or FAT16); a FAT copy whose first byte is not the media byte; a FAT32 root directory in a free cluster; a disk of unknown kind; and a disk with no FAT partition at all. What was read before the refusal is kept, and the same image can be finished raw (`--mode raw`).
- **Resuming.** A resumed image keeps its own mode. Given `--mode` on an explicit resume (`--device N --output NAME.img`), it changes: to `raw`, its skipped units become missing and are read; to `allocated`, its FATs are read (from the image where captured) and the free clusters not yet read are skipped. `--resume` always keeps the image's mode, so `--mode` conflicts with it.
- **A quiet disk.** The FATs are read once, when the capture starts. A file written afterwards, while imaging, could be in clusters that were free and were skipped. Image a disk that nothing is writing to: boot plain DOS and run `SPROCKET SERVER` with nothing else running, and do not use the machine until imaging finishes, including across a resume.
- **Sparse output.** The image file is set to its full length when the capture starts and written only at the units read, so on a filesystem with sparse files (such as ext4, XFS, Btrfs or tmpfs) the skipped units take no space. The summary says how many units were skipped, how much that is of the disk, and the space the image takes on disk (on Unix, from its allocated blocks). Copying it with a tool that does not keep holes fills them in, with the same contents.
- **Writing an image back.** Sprocket does not write disks. Skipped units read as zeros, but a tool or option that skips holes or zeros when writing (such as `dd conv=sparse`) leaves whatever the destination held there instead of writing zeros. When writing an allocated image to a disk that held anything, write every byte (`dd` without `conv=sparse`), or zero the destination first.
- **Recorded.** The map and manifest record `"mode": "allocated"`. Once the FATs are read, the map's `plan`, copied to the manifest, lists each volume found: its `location` (`disk`, or `partition N`, 1 to 4 primary and from 5 logical, in chain order), `start` and `units`, `fat` (`fat12`, `fat16` or `fat32`), `cluster_units`, `clusters` and `free_clusters`. Skipped units are `skipped` in the map and listed in the manifest's `skipped` ranges and counts, and the image is `complete` once everything not skipped is captured. Failed units, recovery passes, conflicts, the fingerprint and the checks on resuming are as in raw mode.
- **Scope.** FAT12, FAT16 and FAT32, with units of the volumes' sector size (512 bytes for every DOS disk), on partitioned fixed disks and unpartitioned removable ones. Not GPT, partitioned removable disks (a Zip or a memory card) or unpartitioned fixed disks (a "superfloppy"): unit 0 is read as a boot sector on a removable disk and as a partition table on a fixed one, and the other is refused for lacking a valid BPB or table. Not more than two FATs (refused).

## Open questions

- The default payload size, after the measurements above.
- 86Box fixtures, for a more representative BIOS and controller than DOSBox-X's.

## Emulator-based image validation

Use DOSBox-X for initial end-to-end tests and 86Box for more representative BIOS/controller behavior. Construct deterministic floppy and hard-disk fixtures, expose them as **BIOS-visible emulated drives** (not merely host-directory mounts), capture via the DOS client, and compare against expected logical sector bytes. Raw file equality is valid only when the emulator's presented geometry and logical addressing match the fixture format.

Use fault-injection in a mocked disk backend for deterministic read failures; emulator support for bad sectors varies and must not be assumed. Emulator success does not establish that real disks, unusual controllers, or copy protection are handled correctly. See [testing](testing.md).
