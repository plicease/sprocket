# SPROCKET for DOS

`SPROCKET.EXE` is the SPROCKET program for real-mode DOS on 8086/8088 and later CPUs, built with Open Watcom. It speaks the SPROCKET protocol over a PC serial port, `COM1` by default (the program, protocol and port of [the name](../../README.md#the-name)). It implements [protocol v1](../../docs/protocol-v1.md) (`HELLO`, `PING` and `CLOSE`, with the duplicate-request rules) and the file trees of [protocol v1.1](../../docs/protocol-v1.1.md), in either role: as the server that shares a directory, or as the client that browses one and copies files. As a server it can also offer the machine's BIOS disks for imaging with `sprocket image` (Milestone 4).

```text
SPROCKET CLIENT [port [baud]]                      default: COM1 9600
SPROCKET SERVER [port [baud [dir]]] [/W] [/D] [/1] [/NAME:name]
                                                   default: COM1 9600
```

The port defaults to the `SPROCKET_PORT` environment variable if it is set (`SET SPROCKET_PORT=COM2`), else `COM1`, and the baud rate to `SPROCKET_BAUD` if it is set (`SET SPROCKET_BAUD=38400`), else 9600. A port or baud rate given on the command line overrides them, and an invalid one is refused as if it had been typed. `SPROCKET SERVER` tells clients the machine's name if it has one: `/NAME:miles`, or else the `SPROCKET_NAME` variable (`SET SPROCKET_NAME=miles`), 1 to 32 printable characters. `sprocket image --ask` names images by it. The Linux test build (`make host`) defaults to `/dev/ttyS0` instead of `COM1`.

`SPROCKET` with no subcommand prints its usage.

`SPROCKET CLIENT` calls a server (`sprocket serve` on Linux, or `SPROCKET SERVER` on another DOS machine) and gives the same `/>` prompt, commands, messages and listings as `sprocket client` on Linux: `ls`, `cd`, `get`, `put`, `lls`, `lcd` and the rest (type `help`). `get` copies remote files into the local directory and `put` sends local files to the server; both take `*` and `?` wildcards, refuse to replace a file without `-f`, and stop a batch at the first file that fails. Received files are written as `NAME.$$$` (or `NAME.$$0` and so on, if that name is taken) and renamed into place when complete, with the server's date and time. With `get -f`, the file being replaced is first renamed to a backup name that no file has, and deleted only once the new file is in place; if that fails, it is renamed back. A remote name that is not a valid 8.3 name is refused rather than shortened. Line input is plain: Backspace erases, Esc clears the line, and Ctrl-D (or Ctrl-Z) on an empty line ends the session; `set editing` is recognized and reported as unavailable. Esc or Ctrl-C stops a long listing or a transfer. Commands can also come from a file: `SPROCKET CLIENT COM1 38400 < CMDS.TXT`.

`SPROCKET SERVER` waits for a client (`sprocket client` or `sprocket hello` on Linux, or `SPROCKET CLIENT`), and answers until the client sends `CLOSE`, then waits for the next client. Press Esc to exit; with `/1` it exits when the first client closes its session. With a directory, such as `SPROCKET SERVER COM1 38400 C:\SHARE`, `.` or `C:\`, the client can list and fetch the files below it; `/W` also lets the client send files there. Files arrive as `NAME.$$$` and are put in place only after their length and CRC-32 are checked; replacing a file (`put -f` on the client) keeps the old one as `NAME.BAK`. With `/D`, it offers the BIOS disks for imaging, read-only: floppy drives from the equipment word and hard disks from the BIOS data area, each with its geometry from INT 13h function 08h. For a floppy, that is the drive's geometry, so the inserted disk is probed: `SPROCKET` reads the last sector of the first track for each standard size. It reads by cylinder, head and sector, a whole run of sectors at once. If that fails, it reads one sector at a time, with the host's retries and a disk reset between attempts, so that each sector gets its own status. The disks are found again whenever the host lists them, so a floppy can be changed between images. Each listing also reports the volumes on each disk, with their serial numbers (meta tag 3, [protocol v1](../../docs/protocol-v1.md#storage_list-response)): a floppy's boot sector is its one volume; a hard disk has one per primary partition in the partition table of its master boot record, each serial read from that partition's boot sector. An extended partition is not followed and not listed as a volume: the listing flags that the disk has one, and so that its layout is not fully known. Without a directory or `/D`, only `HELLO`, `PING` and `CLOSE` are answered. On exit it prints how many frames it received and dropped, how many requests were repeats, and how many UART receive errors (overruns or framing errors) it saw.

**Disable write-behind disk caching while transferring files**, such as SMARTDRV's write caching. Files are written under a temporary name and put in place only once complete and checked, but that keeps a complete copy through a power failure only if the disk completes writes in the order DOS issues them, which a write-behind cache does not promise ([protocol v1](../../docs/protocol-v1.md#what-an-interrupted-commit-leaves-behind)). If a transfer to a DOS server is interrupted while a file is being replaced, the old version is in `NAME.BAK`.

## Design

- **Polled UART, no interrupts, no FIFO.** The UART's interrupts are left off and its FIFO, if any, is disabled. That works because the host sends one request at a time and waits: the line is silent whenever the client is busy. The port's base address comes from the BIOS data area, so any COM1 to COM4 the BIOS found will work.
- **No screen output between sending a response and reading the next request.** Scrolling the screen on an 8088 is slow enough to overrun a UART without a FIFO, and the host sends its next request as soon as it has a response. The client prints before it sends.
- **Fast enough per byte.** With a polled UART and no FIFO, the client must finish with each byte before the next one arrives: 1041 µs at 9600 baud, 260 µs at 38400. On a NuXT's NEC V20 at 4.77 MHz, the receive path (poll the UART, feed the decoder) takes about 187 µs per byte, measured by `BENCH.EXE`: 1.3× headroom at 38400, and too slow for 57600. At 9.54 MHz it takes 93 µs, enough for 57600 but not 115200. Real runs failed at exactly those limits. Nothing else runs per byte: the timer and keyboard are checked only while the line is idle.
- **Frame work waits for the line to go quiet.** The CRC of a frame is checked when its closing flag arrives, and the response is built after that, while the host waits. On the V20 at 4.77 MHz the check takes about 104 ms for a 1 KB frame, most of the 120 ms the host waits for each reply. Encoding the response happens as it is sent, so it does not add to that wait.
- **The client prints only between requests.** It sends one request at a time and waits for the response with nothing but the UART poll and the decoder per byte, as the server does, so the screen never holds up the port.
- **Bounded memory.** One 1030-byte receive buffer and one 1028-byte response buffer, which is also the server's duplicate cache and the client's request buffer. The CRC-16 uses a 32-byte nibble table. Listings use one fixed 12 KB arena: the lines to print grow from the bottom, and the sorted entries of each directory being read from the top, so `ls -R` needs no heap and frees each directory's entries when it is done with it.
- **Portable core.** `frame.c` (framing and CRC) and `proto.c` (sessions, duplicates, requests) do no I/O. `tree.c` serves the file tree through a small filesystem layer: `dosfs.c` uses DOS find-first/find-next, which gives sizes and DOS-format times directly, and `posixfs.c` does the same on Linux. `dosport.c` is the DOS platform layer; `posixport.c` is a Linux tty/PTY layer, so the same code runs on the host for tests.
- **Stateless reads.** Each `FILE_READ` opens, seeks, reads and closes, and each `DIR_LIST` page rescans the directory up to its index, so nothing is left open between requests except a file being received.

| File | Purpose |
| --- | --- |
| `src/frame.c`, `frame.h` | v1 framing: CRC-16, escaping, incremental decoder |
| `src/proto.c`, `proto.h` | Sessions, the duplicate record and cache, `HELLO` / `PING` / `CLOSE` |
| `src/tree.c`, `tree.h` | The file tree: `STAT`, `DIR_LIST`, `FILE_READ`, and writing with `FILE_BEGIN` / `DATA` / `COMMIT` / `ABORT` |
| `src/crc32.c`, `crc32.h` | CRC-32 for `FILE_COMMIT` |
| `src/wbuf.c`, `wbuf.h` | A received file's writes, gathered into whole 4 KB blocks so that DOS writes whole sectors |
| `src/fsys.h` | Filesystem layer interface |
| `src/dosfs.c` | DOS directory scans, file times, 8.3 and device-name checks |
| `src/posixfs.c` | The same on Linux, for host testing |
| `src/port.h` | Platform layer interface |
| `src/dosport.c` | 8250-class UART by polling, BIOS timer ticks, Esc key |
| `src/posixport.c` | Linux tty or PTY, for host testing |
| `src/cli.c`, `cli.h` | `SPROCKET CLIENT`: the shell, local paths, `get` and `put` |
| `src/req.c`, `req.h` | The requester: `HELLO`, retransmission, timeouts, cancelling |
| `src/shell.c`, `shell.h` | The vocabulary and help, sizes, listings and their arena, wildcards, typed paths |
| `src/storage.c`, `storage.h` | `STORAGE_LIST` and `STORAGE_READ` (CHS), with the per-sector fallback |
| `src/disk.h` | Disk layer interface |
| `src/biosdisk.c` | INT 13h: finding disks, geometry, floppy media probe, DMA-boundary bounce buffer |
| `src/imgdisk.c` | Image files named in `SPROCKET_DISKS` as disks, for host testing |
| `src/main.c` | Subcommands, and the server's main loop |
| `test/` | Host tests, the DOSBox-X smoke test and its fault-injecting relay, `BENCH.EXE`, and a pacing relay for 86Box |

## Building

Needs GNU make, curl, unzip, xz and a host C compiler; the first `make` fetches the rest. The DOS programs link [libc16](https://github.com/gr-dos/libc16), an MIT-licensed C runtime for 16-bit DOS, instead of Open Watcom's: `./fetch-libc16` downloads the pinned release (0.19, checked by SHA-256) into `build/libc16`, and that release's `tools/fetch-watcom` the Open Watcom snapshot it was built with into `build/tools`. `LIBC16_ROOT=dir` builds against another libc16 tree (a release, or a checkout built with its `make`), and `WATCOM=dir` with another Open Watcom.

```sh
make                 # build/SPROCKET.EXE: -bt=dos -ms -0 (8086, small model), with libc16
make bench           # build/BENCH.EXE: times the receive path on the machine it runs on
make test            # host tests against ../../tests/vectors/ and ../../tests/shell/
make host            # build/sprocket-client, the same program on a Linux tty/PTY
make check-version   # src/main.c's VERSION must be Cargo.toml's version
make check-map       # the link maps show only the programs' objects and libc16
make check-rebuild   # changing MAX_PAYLOAD rebuilds SPROCKET.EXE, and changing it back
make dosbox-fmt      # the DOS printf, under DOSBox-X, prints test/fmtcases.c as the host's does
```

`./fetch-watcom` fetches libc16 and the Open Watcom snapshot it names (`2026-10-01-Build`, checked by SHA-256) into `build/tools`, and prints its directory; CI and the releases build with `make WATCOM=$(./fetch-watcom)`, which gives the same `SPROCKET.EXE`, byte for byte, as a plain `make`.

The objects are compiled with `wcc -zl -zld -x` against libc16's headers (and `include/stdint.h`, which libc16 lacks) and linked by `wlink` with `option nodefaultlibs` and libc16's `LIBC16.LIB` only; each link writes a map beside the executable. `make check-map` checks both maps (`test/check-map`): only the program's own objects and members of the pinned `LIBC16.LIB` may be linked, with libc16's startup, and neither executable may carry Open Watcom's runtime banner. `make check-map-negative` relinks SPROCKET's objects with Open Watcom's runtime searched first, and with a stray object, and requires the check to reject both; CI runs both. libc16 has no `printf` family, so `src/dosfmt.c` provides `printf` and `sprintf` for the integer and string conversions SPROCKET uses (`test/test_dosfmt.c` checks it against the host's, and `make dosbox-fmt` runs `test/fmtcases.c` on DOS under DOSBox-X, with Open Watcom's 16-bit `int` and `va_list`, against the same cases on the host). The UART and BIOS keyboard are reached with inline code (`#pragma aux`) rather than library calls. [docs/libc16-migration.md](../../docs/libc16-migration.md) has the inventory of what the programs need from a runtime.

`MAX_PAYLOAD=4090` (as in `make MAX_PAYLOAD=4090`) builds with the protocol's largest payload instead of 1024 bytes, so that a `STORAGE_READ` response carries seven sectors instead of one, for timing imaging on real hardware. Each build records its settings (the compiler flags, `MAX_PAYLOAD` among them, the libc16 library and the Open Watcom) in `build/dos-config`, and the host build in `build/host-config`. Changing any of them on the command line rebuilds the programs, so a plain `make` after `make MAX_PAYLOAD=4090` gives the 1024-byte build again, not a stale one; `make check-rebuild` checks that.

The build treats all warnings as errors and optimizes for speed (`-ox`) without per-call stack checks (`-s`; the only recursion is `ls -R`, bounded at 32 levels, and the stack is set to 8 KB). Under 86Box as a 4.77 MHz 8088, those two settings cut `BENCH`'s per-byte figure from about 590 to 330 µs. Those figures come from an earlier `BENCH` that also counted each frame's CRC check as per-byte time, so they overstate the receive path; they still show the relative gain. The executable is about 32 KB.

## Testing

- **`make test`** builds the C code with the host compiler and runs it against the same fixtures as the Rust host: every valid and malformed frame in `tests/vectors/`, plus the request/response pairs (`HELLO` → `HELLO_REPLY`, `PING` → its reply, an unknown type → the `ERROR` fixture), duplicate and refusal handling, sessions, and version mismatch. `test_tree` runs the file tree on a scratch directory: the v1.1 fixtures, case-insensitive and ambiguous lookups, refused paths, paged listings, and writing with its temporary and backup files. `test_shell` checks sizes, listings and the help against `tests/shell/`, which the Rust client is checked against too. `test_storage` runs the storage requests over a stub disk layer: descriptors, whole-track reads, the per-sector fallback with retries and resets, corrected reads, and refusals.
- **Host end to end:** run `build/sprocket-client SERVER PTY 38400 DIR /W` on one end of a `socat` PTY pair and `sprocket client` or `sprocket hello` on the other; or `build/sprocket-client CLIENT PTY 38400` against `sprocket serve`, or the two host builds against each other. For imaging, `SPROCKET_DISKS=floppy.img:hd.img build/sprocket-client SERVER PTY 115200 /D` offers image files as disks to `sprocket image`.
- **DOSBox-X:** `test/dosbox-hello.sh [baud]` runs the real `SPROCKET.EXE` under DOSBox-X as an 8086, with COM1 as a TCP null-modem, and runs `sprocket hello` against it (build the host first with `cargo build`). It then checks the client's counters: one frame per request, nothing dropped or repeated, no receive errors. `FAULT=1` inserts `test/fault-relay.py`, which corrupts one byte of the first `PING` and one of its response, and expects exactly one dropped frame and one repeated request answered from the cache. Both modes pass at 9600, 38400 and 115200 baud. `test/dosbox-tree.sh [baud]` runs `SPROCKET SERVER COM1 baud . /W` in `C:\SHARE` and drives it with `sprocket client` in two sessions, which needs the server to keep running after the first: a listing, downloads, uploads, a replacement that keeps `NAME.BAK`, and a name DOS cannot hold. `test/dosbox-client.sh [baud]` runs `SPROCKET CLIENT` with commands from a file against `sprocket serve --writable`, and checks the files and dates on both sides. `test/dosbox-image.sh [baud]` attaches a 160K floppy and a 3 MB hard disk image to DOSBox-X's BIOS, runs `SPROCKET SERVER COM1 baud /D`, and checks that `sprocket image` copies both byte-for-byte; it takes about six minutes at 115200 baud. DOSBox-X's CPU speed and UART timing are not representative, so these check function, not speed.
- **`BENCH.EXE`** (`make bench`) times the receive path, the frame check and the end of a frame on the machine it runs on, and prints the margin at each baud rate. Run it with nothing sending on the serial port; it reads the port's status register but sends nothing.
- **Real hardware:** on a NuXT (NEC V20) at 4.77 and 9.54 MHz, `sprocket hello --pings 20` ran clean at every baud rate `BENCH.EXE` marked as keeping up, and failed at the first rate it marked too slow. See [testing](../../docs/testing.md#real-hardware-nuxt-phaistos).
- **86Box, IBM XT (8088, 4.77 MHz):** end to end, `sprocket hello` works through `test/pace-relay.py`, which paces the host's bytes like a real line; see [testing](../../docs/testing.md#86box-ibm-xt-8088-at-477-mhz) for the setup and its limits.

## Releases

Each release, from the first one made after this was added, has `SPROCKET.EXE` as the asset **`sprocket.exe`**, beside the host programs, with its license notice (the root `LICENSE`, which also covers libc16) as **`sprocket-exe-license.txt`**. The release workflow (`.github/workflows/release.yml`, job `dos`) builds it from the release's commit with the pinned Open Watcom, after `make check-version`, so the program reports the release's version. CI builds it the same way on every push and pull request (`.github/workflows/ci.yml`), checks that a second build is identical, and keeps it as the `SPROCKET.EXE` artifact.

The asset is a contract with [GR-DOS](https://github.com/gr-dos/gr-dos), which can ship it in its full distribution as `C:\DOS\SPROCKET.EXE` (gr-dos/gr-dos#37). GR-DOS pins a release and checks the asset's name, size and SHA-256 (GitHub's digest), that it is a real-mode DOS `.EXE`, and the repository's license at the release's commit. So keep the name `sprocket.exe`, one DOS program per release, and an 8086 build.

## Licensing

The source is MIT. The executable links no Open Watcom runtime or startup code: its runtime is [libc16](https://github.com/gr-dos/libc16), also MIT, whose license notice goes with any binary: each release attaches it as `sprocket-exe-license.txt` (see [licensing](../../docs/licensing.md)). Open Watcom is only the compiler and linker.
