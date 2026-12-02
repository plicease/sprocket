# Testing and emulation

**Status:** Draft strategy. Of the emulator tests described here, only the native client's DOSBox-X smoke test (`client/dos/test/dosbox-hello.sh`) is automated; the 86Box run is manual, and the terminal-program tests are planned.

## Objectives

- Iterate on the DOS client without moving each build to vintage hardware.
- Exercise the **actual** DOS binary and Rust host over a serial-equivalent byte stream.
- Test native protocol framing, corruption detection, timeouts, retransmission, cancellation, and recovery.
- Verify disk captures against deterministic fixtures, while keeping source-media errors distinct from transport errors.
- Detect 8086 incompatibilities and old-UART assumptions before hardware deployment.
- Confirm that `sprocket send` and `sprocket serve` interoperate with real terminal programs, including ZMODEM auto-download and XMODEM fallback.

## Environments

| Tier | Environment | Main purpose | Limits |
| --- | --- | --- | --- |
| 0 | Rust unit tests and in-memory/PTY transports | Packet encoding, parsers, state machines, synthetic errors | Does not execute DOS code |
| 1 | DOSBox-X on `athena` | Fast DOS build/run loop, virtual COM port, protocol and basic BIOS disk tests | Timing, UART and BIOS behavior are not fully representative |
| 2 | 86Box on `athena` | Period PC motherboard, 8088/8086-class CPU, UART, BIOS and disk-controller behavior | Requires compatible ROMs and careful machine configuration |
| 3 | Real hardware: `smokey` (P75), NuXT (`phaistos`), PS/2 Model 70 | Physical cable, UART, DOS/BIOS and actual disk behavior | Slow iteration; use read-only operations first |

DOSBox-X: https://dosbox-x.com/ and https://github.com/joncampbell123/dosbox-x/releases

86Box: https://86box.net/ and https://github.com/86Box/86Box/releases

86Box ROM collection: https://github.com/86Box/roms/releases . Match the ROM collection to the emulator version; follow 86Box's current ROM search-path documentation. ROM files are external emulator assets, **not** SPROCKET dependencies to vendor into this repository.

## Serial connection design

The Rust host should expose an internal byte-stream interface with implementations for:

- **Physical serial:** `/dev/ttyS0` on `twintwist` (9600 8N1, no flow control initially).
- **TCP test transport:** local TCP stream attached to an emulator's virtual serial/null-modem endpoint.
- **In-memory/fault-injecting transport:** deterministic host tests.

**Proposal:** a CLI argument such as `--port tcp://127.0.0.1:5000`; exact syntax is undecided. The TCP adapter must not silently add modem commands, telnet negotiation, or other bytes to the native protocol. Configure the emulator for a transparent null-modem path, not modem emulation. Confirm client/server connection direction and precise serial configuration against the installed emulator version before codifying launch scripts.

For DOSBox-X, use its null-modem serial configuration, with the Rust host connecting to the corresponding TCP listener (or the reverse if configured accordingly). For 86Box, verify the available virtual COM redirection modes in the selected build; if direct TCP is unavailable, use a pseudo-terminal or serial bridge. Do not assume identical syntax between emulators.

## DOS client execution

- Cross-compile with Open Watcom on `athena` for 16-bit real-mode DOS, targeting 8086-compatible instructions.
- Make the build output accessible to DOSBox-X through a mounted development directory for quick runs.
- For 86Box, use a bootable DOS disk image and an appropriate method to inject or copy the client binary into it.
- Select an 8088/8086-class CPU and conservative memory/UART settings for compatibility tests; the NuXT's NEC V20 remains a real-hardware target.
- Test against the agreed minimum DOS version once decided; DOS 3.3 is currently provisional.

## Disk-imaging fixtures

1. Generate a small disk image with known bytes and a recorded digest.
2. Attach it as a BIOS-accessible emulated floppy or hard disk; do not substitute a host-directory mount.
3. Run the DOS client and request a read-only capture through the Rust host.
4. Compare the captured logical sectors with the expected fixture; check geometry and ordering before asserting byte-for-byte equivalence.
5. Inspect the image manifest for sector count, completeness, source metadata and digest.
6. Test disk-read failures using a controllable mock backend first; emulator support for faulty sectors is not guaranteed.

A transport checksum validates bytes **in transit**, not the readability of the original disk. Preserve these error categories separately.

`client/dos/test/dosbox-image.sh` does steps 1 to 5 under DOSBox-X: it attaches a random 160K floppy image and a random 3 MB hard disk image to the BIOS only (`imgmount 0 … -fs none`, `imgmount 2 … -fs none -size 512,17,4,88`), images both with `sprocket image`, and compares them byte-for-byte and checks each manifest. It passed at 115200 baud on 2026-10-23. DOSBox-X refuses to mount an image smaller than a 2.88M floppy as a hard disk ("Cannot mount floppy in hard drive position"), so the hard disk fixture is 3 MB.

## Resumable imaging

Resume ([imaging](imaging.md#resumable-imaging)) is tested first against a Rust mock client with a fault-injecting disk backend, then with the DOS client under emulation. Each case compares the final image byte-for-byte with an uninterrupted capture of the same fixture, and checks the progress map.

- **Host interrupted:** kill the host at random points (between requests, mid-response, during an image write) and restart it. The capture finishes, no captured unit is requested again, and every unit is requested at least once.
- **Client interrupted:** stop the client or drop the link mid-capture and restart it. The host recovers with a new session and continues from the map.
- **Interrupted while persisting progress:** kill the host between writing image data and syncing it, and while the map is being replaced. A torn map is refused, leaving the image and map untouched; an image shorter than its map makes the host reread the units it cannot vouch for; nothing is marked captured that is not in the image.
- **Failed sectors:** units that fail are recorded with their platform codes and skipped; the pass continues; a later recovery pass rereads only those units. Units that return different data on reread are kept as conflicting reads.
- **Different source disk:** resume against a fixture with different contents, and one with different geometry or capacity. The host refuses to continue without confirmation.
- **Unreadable fingerprint unit:** on resume, make one fingerprint unit fail to read (media error, and separately no response). The host reports the source as unverified and requires operator confirmation; it does not continue on its own.
- **Unknown outcome:** the client is busy past the host's retry limit (a mock BIOS call that blocks). The units stay missing, not failed, and are captured after reconnecting.

These cases run in `cargo test` (`src/imaging/capture.rs`), against the Rust server with an in-memory disk that can fail units, mark them suspect, block, or return different data. A crash is simulated by stopping without syncing or saving after a given number of responses. Recovery passes are tested the same way: a failed unit recovered, a dead one left failed, a suspect unit cleared by a clean reread, a conflict kept with the majority winning, and a pass carried on across a lost link. Over a PTY pair, a 20 MB image served by `sprocket serve --disk` was killed partway, imaged again from the map, and came out identical. Allocated-only imaging ([imaging](imaging.md#allocated-only-imaging---mode-allocated)) is tested the same way, with FAT volumes built in memory (`src/imaging/fat.rs`): its planner against FAT12, FAT16 and FAT32, primary and logical partitions, fragmented files, bad, reserved and lost clusters, FAT copies that disagree or do not read, and every layout it refuses; and its captures across a crash and a lost link while the FATs are read, and a change of mode on resuming. Disks made with `mkfs.fat`, `sfdisk` and mtools, imaged over a PTY pair, check it against real tools: the allocated image must equal the source with only free clusters zeroed, by a separate reading of the source's FATs, pass `fsck.fat -n` on each volume, and give back every file unchanged.

## Fault injection and automation

Test at minimum: truncated frames, flipped bytes, duplicate frames (both while the request is still executing and after it completed), a reused `seq` with a different payload, lost acknowledgments, delayed responses, stalled peers, disconnect/reconnect, unexpected commands, and interrupted file deployment, including an interruption at each step of `FILE_COMMIT` with the recovery in [protocol v1](protocol-v1.md#what-an-interrupted-commit-leaves-behind). Test recovery and bounds on retries/memory use.

Initially automate Rust unit tests and protocol tests using a Rust mock client. Add DOSBox-X end-to-end smoke tests when emulator startup and serial redirection can run unattended in CI. 86Box CI may be a later, optional job because machine/ROM configuration and headless automation are more involved. Never treat emulator passes as a substitute for real-hardware acceptance.

## Native client tests

- `make test` in `client/dos` runs the DOS program's C code, built for the host, against the same `tests/vectors/` fixtures as the Rust host, plus its session and duplicate rules; the file tree (`test_tree`) on a scratch directory; the shell's sizes, listings and help (`test_shell`) against `tests/shell/`, which the Rust tests also check; and the storage requests (`test_storage`) over a stub disk layer.
- Disk imaging over a PTY pair: `sprocket image` against `SPROCKET_DISKS=… build/sprocket-client SERVER PTY 115200 /D` imaged a 360K floppy image and a 3.3 MB hard disk image byte-for-byte on 2026-10-23, one unit per request at the default payload and seven with `make host MAX_PAYLOAD=4090`. `client/dos/test/dosbox-image.sh` does the same with `SPROCKET.EXE` and BIOS disks under DOSBox-X ([fixtures](#disk-imaging-fixtures)).
- File transfer over a Linux PTY pair (`socat`): the Rust and C clients each against the Rust and C servers (`build/sprocket-client` from `make host`), covering listings, `ls -R`, wildcard `get`, `put`, refusals without `-f`, replacement, dates, read-only servers and error messages. Run by hand on 2026-10-23; all four pairings worked.
- `client/dos/test/dosbox-tree.sh [baud]` runs `SPROCKET SERVER COM1 baud . /W` in `C:\SHARE` under DOSBox-X and drives it with `sprocket client` in two sessions against the same server, then checks the files: a listing, downloads, an upload, a non-8.3 name refused, `put` refused without `-f`, and `put -f` keeping `README.BAK` with no `$$$` file left. `client/dos/test/dosbox-client.sh [baud]` runs `SPROCKET CLIENT COM1 baud < CMDS.TXT` against `sprocket serve --writable`, and checks downloads (with the server's dates), wildcard downloads with and without `-f`, a long name refused, and an upload. Both passed at 38400 baud on 2026-10-23.
- `client/dos/test/dosbox-hello.sh [baud]` runs `SPROCKET.EXE` under DOSBox-X (8086, COM1 as a transparent TCP null-modem on port 5100) against `sprocket hello`, then checks the client's counters: one frame per request (`HELLO`, each `PING`, `CLOSE`), none dropped or repeated, and no UART receive errors. With `FAULT=1` the link runs through `client/dos/test/fault-relay.py`, which flips one bit in the first `PING` request and one in the client's first `PING` response; the client must then report exactly one dropped frame and one repeated request answered from its cache, and the host two retransmissions. Both modes passed at 9600, 38400 and 115200 baud on 2026-10-21. DOSBox-X does not model UART overruns faithfully, so this does not show that the polling loop keeps up on an 8088; 86Box and real hardware must.

### 86Box: IBM XT, 8088 at 4.77 MHz

Run on 2026-10-21 with 86Box build 9001: machine `ibmxt86` (IBM XT, 1986 BIOS), 8088 at 4.77 MHz, 640 KB, CGA, a 3.5" 720K drive, and COM1 an 8250 without a FIFO. The boot disk is FreeDOS 1.3's 720K `x86BOOT.img` (FreeDOS kernel 2043 and FreeCOM run on the 8088), with `FDCONFIG.SYS` and `FDAUTO.BAT` replaced with mtools so that it boots straight to `BENCH` and `SPROCKET COM1 9600`.

**Timing.** `BENCH.EXE` repeats the client's per-byte receive work over 1 KB frames. These figures come from a version that also counted each frame's CRC check as per-byte time, which overstates the receive path; see [the NuXT results](#real-hardware-nuxt-phaistos):

| Build | µs per byte | Margin at 9600 | at 19200 | at 38400 |
| --- | --- | --- | --- | --- |
| `-os`, stack checks, tick read per byte (first version) | 586 | 1.7× | too slow | too slow |
| `-ox -s`, no tick read per byte (current) | 332 | 3.1× | 1.5× | too slow (0.7×) |

**End to end.** `sprocket hello` completed the handshake, five 1024-byte pings and `CLOSE` against the 8088. Some frames were lost to receive overruns and were recovered by retransmission. These overruns are from the emulator's serial console, not the client: the console device feeds the UART in bursts whenever it reads the PTY, which overruns an 8250 whatever the CPU. Pacing the host's bytes with `client/dos/test/pace-relay.py` reduced but did not remove them: about 1% of bytes at 9600 pacing (no ping got through), and about 0.04% at 4800 and at 2400. A client too slow for the line would have lost far more, and the benchmark shows a 3× margin at 9600. 86Box's "Serial Passthrough" device, which has a baud-rate setting, did not attach to a PTY in this build. Real hardware remains the test of 9600 back to back.

**Setup notes.**

- 86Box must run on a private X display (`Xvfb :77`, then `DISPLAY=:77 QT_QPA_PLATFORM=xcb` with `WAYLAND_DISPLAY` unset), or it opens on the desktop.
- Serial: `serial1_device = stdio` with `[Virtual Console (COM) #1]` `mode = 1` creates a PTY. 86Box pauses on a dialog naming it until Return is pressed (`xdotool key Return`). The PTY number is the `tty-index` in `/proc/<86Box pid>/fdinfo/<fd>` for its `/dev/ptmx` descriptor.
- 86Box ignores SIGTERM here; stop it with SIGKILL.
- Results printed by the guest can be read back from the floppy image with `mtype` after 86Box stops.

### Real hardware: NuXT (`phaistos`)

Run on 2026-10-23: `phaistos`, a NuXT with an NEC V20 switchable between 4.77 and 9.54 MHz, running DOS. Linked to `twintwist` (`/dev/ttyS0`) by a null-modem cable, 8N1, no flow control. Each run was `sprocket hello --pings 20` on the host with `SPROCKET COM1 <baud>` on the NuXT.

**Timing.** `BENCH.EXE` on the NuXT:

| Clock | Receive path, per byte | Frame check (1 KB CRC) | End of frame | 9600 | 19200 | 38400 | 57600 | 115200 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 4.77 MHz | 187.4 µs | 104.3 ms | (252.6 ms) | 5.5× | 2.7× | 1.3× | too slow (0.9×) | too slow (0.4×) |
| 9.54 MHz | 92.5 µs | 52.0 ms | (126.3 ms) | 11.2× | 5.6× | 2.8× | 1.8× | too slow (0.9×) |

The end-of-frame figures are not valid. That `BENCH` never opened a session, so the client dropped every PING, and the loop timed the CRC check plus encoding whatever `out` and `out_len` were left holding on the stack (see [the libc16 build](#libc16-build-2026-11-20)).

**End to end.**

| Clock | Baud | Result | Time per ping (1 KB each way) |
| --- | --- | --- | --- |
| 4.77 MHz | 9600 | clean | 2.282 s |
| 4.77 MHz | 19200 | clean | 1.198 s |
| 4.77 MHz | 38400 | clean | 0.661–0.662 s |
| 4.77 MHz | 57600 | failed | — |
| 9.54 MHz | 38400 | clean | 0.608–0.609 s |
| 9.54 MHz | 57600 | clean | 0.431–0.435 s |
| 9.54 MHz | 115200 | failed: `0 frames, 11 dropped, 0 repeated, 22 receive errors` | none (stopped with Esc) |

A clean run means all 20 pings and `CLOSE` completed, every ping took the same time (a retransmission would add a timeout of seconds), and the client reported `22 frames, 0 dropped, 0 repeated, 0 receive errors`. The clock for the 9600 and 19200 runs was not recorded; their 115 ms turnaround matches 4.77 MHz, against about 70 ms at 9.54 MHz. Those two rates were not run at 9.54 MHz, since they have more margin than runs that passed. At 115200 not even `HELLO` got through: with no FIFO, any sustained shortfall overruns the UART within a dozen or so bytes, so a near miss (0.9×) fails as completely as a wide one.

Each ping's time is the two frames on the wire (about 2080 bytes) plus the client's turnaround: about 115–120 ms at 4.77 MHz and 67–74 ms at 9.54 MHz. Most of that is the frame check; building the response overlaps with sending it, so `BENCH`'s end-of-frame figure, which includes encoding, is not added in full.

**What this changed.** The first `BENCH` timed whole frames and spread each frame's CRC check over every byte, reporting 282 µs per byte at 4.77 MHz (139 µs at 9.54 MHz) and predicting failure at 38400. The 38400 run at 4.77 MHz was clean, and the 57600 run failed, which put the real cost between 173 and 260 µs. The check runs at the closing flag, after the last byte, so it never competes with incoming bytes. `BENCH` now times it separately and leaves it out of the per-byte figure (187.4 + 104.3 ms ÷ 1040 bytes ≈ 288 µs, matching the old figure within timer resolution). It also repeats each test for at least two seconds, so fast machines get a figure: on `smokey` (P75) the old version finished within one timer tick and reported nothing.

**File transfer.** Run on 2026-10-23 with version 0.3.0 at 57600 baud, the NuXT at 9.54 MHz, over the same cable: `twintwist` and `phaistos` each as client (`sprocket client`, `SPROCKET CLIENT`) and as server (`sprocket serve --writable`, `SPROCKET SERVER ... /W`). In each pairing, files were fetched with `get` and sent with `put`, the largest 153,744 bytes in both directions, along with smaller files, and existing files were replaced with `-f`. `SPROCKET SERVER` served a non-root directory (issue #18). `ls` of `C:\DOS`, where the slow listings of issue #19 were first seen, was much faster than with 0.2.2; it was not timed. `SPROCKET.EXE` on `phaistos`, while running as the server, was replaced with `put -f`; the running program carried on. An interrupted replacement left the old file intact (checked with `FC /B`) and no `$$$` file behind.

#### libc16 build (2026-11-20)

`SPROCKET.EXE` (32,678 bytes) and `BENCH.EXE` (6,262 bytes) linked with libc16 0.18 (issue #27, PR #28), on the same NuXT. These results were reported in PR #28's comments, transcribed from photos of the DOS screen. They are compared with an earlier build linked with Open Watcom's runtime (`SPROCKET.EXE` 41,768 bytes, `BENCH.EXE` 12,788 bytes), run on the same machine.

| Clock | Build | Ticks (20,800 bytes) | Receive path, per byte | Frame check | 9600 | 19200 | 38400 | 57600 | 115200 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 4.77 MHz | Open Watcom runtime | 109 | 187.4 µs | 104.3 ms | 5.5× | 2.7× | 1.3× | too slow (0.9×) | too slow (0.4×) |
| 4.77 MHz | libc16 | 108 | 184.8 µs | 104.3 ms | 5.6× | 2.8× | 1.4× | too slow (0.9×) | too slow (0.4×) |
| 9.54 MHz | Open Watcom runtime | 54 | 92.5 µs | 52.0 ms | 11.2× | 5.6× | 2.8× | 1.8× | too slow (0.9×) |
| 9.54 MHz | libc16 | 54 | 92.5 µs | 52.0 ms | 11.2× | 5.6× | 2.8× | 1.8× | too slow (0.9×) |

The receive path and frame check are unchanged. At 4.77 MHz the two runs differ by one tick in 109, which is within the BIOS timer's resolution. The time-critical loop did not regress, as expected, since no libc16 code runs per byte.

The end-of-frame figures from these runs are not valid: 252.6 and 126.3 ms on the old build, and about 7.1 and 3.8 ms on libc16. The libc16 pair is shorter even than the CRC check that each iteration runs. Both builds dropped every PING (see above), so the figure depended on leftover stack contents, which differ between the runtimes. Under DOSBox-X (8086, `cycles=fixed 3000`), the same two `BENCH.EXE`s give identical receive-path and frame-check figures. Their end-of-frame figures are 33.5 ms (old) and 13.8 ms (libc16). 13.8 ms is exactly the CRC check, so the libc16 build encoded nothing. The old build happened to encode about as much as a real response: its fixed figures below are within 3% of the invalid ones.

`BENCH` now opens a session with a HELLO, and stops if a PING is not answered. The fixed `BENCH.EXE` (libc16, 6,414 bytes) was run on the NuXT, along with the same source linked with Open Watcom's runtime (`BENCHOW.EXE`, 13,538 bytes, built from `main` with the fix). Their receive path and frame check are as in the table above. The end of frame (CRC check, handling the PING, encoding the response):

| Clock | Open Watcom runtime | libc16 0.18 | Difference |
| --- | --- | --- | --- |
| 4.77 MHz | 255.4 ms | 277.3 ms | +21.9 ms (+8.6%) |
| 9.54 MHz | 126.3 ms | 137.3 ms | +11.0 ms (+8.7%) |
| DOSBox-X, `cycles=fixed 3000` | 34.0 ms | 36.6 ms | +2.6 ms (+7.6%) |

libc16 0.18 is consistently slower here because of `proto.c`'s `memcpy` of the 1 KB PING payload. Open Watcom inlines it as `rep movs`, and 0.18's `memcpy` was a byte loop in C. Under DOSBox-X, replacing only that call with an inline `rep movsw` gave 34.0 ms, the Open Watcom runtime's figure. libc16 0.19 copies a word at a time (gr-dos/libc16#42). Built with it, `BENCH.EXE` (still 6,414 bytes) also gives 34.0 ms under DOSBox-X, with the receive path and frame check unchanged. On the NuXT at 9.54 MHz, `BENCH.EXE` with 0.19 also gives 126.3 ms, the same as `BENCHOW.EXE` at that clock, with 54 ticks, 92.5 µs per byte and a 52.0 ms frame check. 0.19 has not been timed at 4.77 MHz. At about 2.6 times the frame check, most of the end of frame is two CRC passes, one over the request and one over the response as it is encoded. Those are the same in both builds. This work happens after the closing flag, while the line is idle, so it adds to each request's turnaround and does not limit the baud rate. The BIOS timer's 55 ms tick, averaged over 36 ticks or more per test, limits each figure to about ±3%.

**End to end, libc16 build.** At 9.54 MHz and 57600 baud (`SPROCKET_BAUD=57600`), `SPROCKET CLIENT` fetched the `*16` program binaries from the host, including `tico16`. Every file's CRC check reported `OK`: `cat.exe`, `crcsum.com`/`.exe`, `df.exe`, `diff.exe`, `gzip.exe`, `hello.com`/`.exe`, `less.exe`, `ls.exe`, `md5sum.exe`, `patch.exe`, `retrofetch.exe`, `tar.exe`, `tcl.exe`, `term16.exe`, `tico.exe`, `truncate.com`/`.exe`, `uname.com`, `unzip.exe` and `which.com`/`.exe`. At 4.77 MHz and 38400 baud, 25 files were transferred, and all passed their CRC checks. These are the fastest rates `BENCH` marks as keeping up at each clock, and the same limits as the earlier `hello` runs. The next rate up failed at each clock, as `BENCH` predicts (0.9× in both cases): 57600 baud at 4.77 MHz, and 115200 at 9.54 MHz. At 115200, `SPROCKET CLIENT` connected to `sprocket` 0.4.0 on the host (protocol 1.1), and `dir` worked. Then `get sprocket.exe` (32 KB) failed with `SPROCKET.EXE: no response from the server` and `Connection lost: no response from the server`. The 57600 run at 4.77 MHz failed the same way. Unlike the earlier `hello` runs at 115200, where not even `HELLO` got through, the short frames of the handshake and listing survived, and the first full 1 KB data frames did not. Which byte or frame was lost was not isolated. 

**Throughput, libc16 0.19 against Open Watcom's runtime.** Run on 2026-11-20 and reported on gr-dos/libc16#43. `SPROCKET.EXE` 0.4.0 was built two ways from the same source: with libc16 0.19 (`SPROCK19.EXE`, 32,678 bytes) and with Open Watcom's runtime (`SPROCKOW.EXE`, 45,944 bytes). Each fetched the same 131,072-byte `TEST.BIN` twice with `get -f`, from `sprocket serve --writable` 0.4.0 on `twintwist`, with the progress shown on the screen:

| Clock, baud | Open Watcom runtime | libc16 0.19 | Difference in mean time |
| --- | --- | --- | --- |
| 9.54 MHz, 57600 | 36.3 s, 36.2 s (3.5 kB/s) | 39.4 s, 39.5 s (3.2 kB/s) | +3.2 s (+8.8%) |
| 4.77 MHz, 38400 | 57.9 s, 57.9 s (2.2 kB/s) | 63.9 s, 60.2 s (2.0, 2.1 kB/s) | +4.2 s (+7.2%) |

All the transfers completed. Downloads are still slower with libc16, even though `BENCH`'s end of frame now matches: about 25 ms more per 1 KB request at 9.54 MHz, and about 18 to 47 ms at 4.77 MHz. The gap does not double when the clock halves, so it is probably not CPU work. Under DOSBox-X (8086, `cycles=fixed 3000`, 38400 baud), the two builds take the same time: 35.4 s for each `get` of the same file, and 39.1 against 39.2 s for a `put`. That holds both with output redirected to a file and with it on the screen, timed from the host's trace (35.1 s each). DOSBox-X's disk is effectively instant, and its `cycles=fixed` counts instructions without modelling what each one costs on a real 8088 or V20 (a `DIV` costs the same as a `MOV`), so it hides differences in disk time and in CPU time alike. Both builds make one DOS write per 1 KB payload (libc16's `fwrite` on an unbuffered binary stream is one INT 21h 40h call) and one per progress message.

The screen is not the cause. Run again at 9.54 MHz and 57600 baud with output redirected to files (`SPROCK19 CLIENT COM1 57600 < CMDS.TXT > L19.TXT`), two `get -f` of the same file took 35.8 and 36.0 s with Open Watcom's runtime, and 38.9 and 39.1 s with libc16 0.19, a gap of 3.1 s (+8.6%). Both builds were a little faster than with output on the screen.

**Cause: unaligned writes.** Profiling builds timed each part of the download loop with the 8253 timer (channel 0 in mode 2, about 0.84 µs resolution), at 9.54 MHz and 57600 baud with output redirected, two 128 KB downloads each. All times are per download:

| Build | Download | Request and response | `fwrite` | Progress |
| --- | --- | --- | --- | --- |
| Open Watcom runtime | 35.8, 35.8 s | 32.6 s | 1.81, 1.78 s | 0.77 s |
| libc16 0.19 | 39.0, 38.9 s | 32.6 s | 4.90, 4.91 s | 0.74 s |
| libc16 0.19, writes from a buffer within one 64 KB DMA page | 39.1, 39.1 s | 32.6 s | 5.02, 5.02 s | |
| libc16 0.19, file given a 4 KB buffer (`setvbuf`) | 35.2, 35.2 s | 32.6 s | 1.08, 1.10 s | |

The whole gap is in `fwrite`. A download's payload is 1016 bytes (the 1 KB limit less the 8-byte header), and libc16's unbuffered `fwrite` passes each payload to DOS as one write. So almost every write starts and ends inside a 512-byte sector, and DOS merges those sectors through its own buffers. Open Watcom's runtime buffers 512 bytes, which keeps its writes whole and sector-aligned. The DMA page made no difference, and none of the writes crossed a 64 KB boundary. With a 4 KB buffer, the writes are whole and aligned, and the download is 0.6 s faster than with Open Watcom's runtime.

`src/wbuf.c` now gathers a received file's writes into whole 4 KB blocks, in both roles: downloads in `SPROCKET CLIENT`, and uploads to `SPROCKET SERVER`. It makes `SPROCKET.EXE` 176 bytes larger (32,854 bytes), against about 1.9 KB for `setvbuf`, which links `malloc` and `free`. `test/test_wbuf.c` checks that only whole blocks reach the file before the end, and `dosbox-client.sh` and `dosbox-tree.sh` now move a 20,000-byte file in each direction. On the NuXT at 9.54 MHz and 57600 baud, with output redirected, the build with `wbuf.c` (commit 90357b4, SHA-256 `d302b2bc…5cb7`) downloaded the same 128 KB file in 35.1 and 35.1 s, against 35.7 and 35.7 s with Open Watcom's runtime in the same session: 0.6 s (1.7%) faster, where libc16 0.19 without it took about 39 s. Uploads to `SPROCKET SERVER` with `wbuf.c` have not been timed on the NuXT. Uploads (`put`) were not timed on the hardware.

### Real hardware: IBM PS/2 Model 50 (`julian`) floppy imaging (2026-11-30)

On **2026-11-30 Mountain time** (2026-12-01 UTC), an IBM PS/2 Model 50 (`julian`, 80286) ran DOS `SPROCKET SERVER COM1 115200 /D` and served its **physical A: floppy drive** to Linux `twintwist` over a null-modem connection (`/dev/ttyS1`, 115200 baud, 8N1). The DOS server identified itself as **SPROCKET 0.6.0**; the capture manifest reports host version **0.4.0**. Earlier `sprocket image --list` detected BIOS 00h (A:, removable 1.44 MB) and BIOS 80h (fixed 29.0 MB). Only the floppy was imaged in that first run; the subsequent hard-disk capture is documented below.

The host command was `sprocket image --port /dev/ttyS1 --baud 115200 --device 0 --output julian-disc-a-img`. The proposed **80 cylinders / 2 heads / 18 sectors** geometry, probed from the inserted floppy, was accepted interactively. With the default 1024-byte maximum payload, the server returned **one 512-byte sector per request**.

| Capture result | Observed |
| --- | --- |
| Disk | 1.44 MB, 80/2/18, 2880 × 512-byte sectors |
| Captured | **2880 / 2880** sectors |
| Missing / failed / skipped | **0 / 0 / 0** |
| Suspect / conflicting | **0 / 0** |
| Progress map | One contiguous `captured` range, `[0, 2880)`; `attempts: 1`, `retries: 3` |
| Start / finish (UTC) | 2026-12-01 04:44:37 / 04:54:49 (**10 min 12 s** elapsed) |
| Image size | **1,474,560 bytes** |
| Image SHA-256 (manifest) | `c2e79fcd352baa74123f7f7eb05715cad20791327a8fc4f51b0c59890399f6f5` |

The three output artifacts (`julian-disc-a-img`, `.map`, and `.json`) were subsequently available on `athena` as `julian-disc-a.img`, `julian-disc-a.img.map`, and `julian-disc-a.img.json`. The manifest's `image` field retains the original `julian-disc-a-img` name; rename all related artifacts consistently before attempting resume. The SHA-256 above is **reported by the manifest**, not a separately supplied `sha256sum` comparison after copying.

**Post-capture checks on `athena`:**

- `file julian-disc-a.img` identified an MS-DOS FAT12 boot sector (OEM `MSDOS5.0`), 2880 sectors, 18 sectors/track, and volume label **`STAR16`**.
- `mdir -i julian-disc-a.img ::` listed the root entries `NET/`, `MTCP/`, `BIN/`, and `COMMAND.COM`, with 88,576 bytes free.
- `fsck.fat -vn julian-disc-a.img` completed without reporting errors: **42 files, 2674/2847 clusters**. `-n` prevented modification.
- `mcopy -s -i julian-disc-a.img '::*' julian-floppy/` extracted the filesystem. In `julian-floppy/BIN`, `md5sum -c MD5SUM` reported **22/22 OK**, including `SPROCKET.EXE`, `TERM16.EXE`, and the other DOS tools. An initial `md5sum -c` attempt couldn't open the files because the checksum list used lowercase names while mtools extracted uppercase DOS 8.3 names; after accounting for filename case, every listed checksum matched.

**Scope of validation:** This is an end-to-end **real floppy → BIOS INT 13h reads → DOS SPROCKET → 115200-baud serial link → Linux raw image → FAT12 extraction → file-content checksum** success. It verifies all sectors were captured without *reported* errors and the 22 listed files match the disk's checksum manifest. It is not an independent byte-for-byte comparison with a second physical read of the floppy, and the file hashes do not validate unused sectors or files outside the manifest. The `retries: 3` map field records the retry allowance, not observed failures. The 10:12 elapsed capture is greater than the wire-time estimate because the default request size is one sector and includes BIOS reads and request/response turnaround; no component-by-component timing was measured.

### Real hardware: IBM PS/2 Model 50 (`julian`) hard-disk imaging (2026-11-30)

After the [successful floppy capture](#real-hardware-ibm-ps2-model-50-julian-floppy-imaging-2026-11-30), the same DOS `SPROCKET SERVER COM1 115200 /D` on `julian` served its **physical C: hard disk**, BIOS **80h**, to the Linux host `twintwist` via `/dev/ttyS1` at **115200 baud**. The host command was:

```sh
sprocket image --port /dev/ttyS1 --baud 115200 --device 1 --output julian-disc-c-img
```

The server reported a fixed **29.0 MiB** drive with BIOS geometry **29 cylinders / 64 heads / 32 sectors**, **59,392 sectors × 512 bytes = 30,408,704 bytes**. This is the geometry exposed by the BIOS, not necessarily the drive's physical geometry. The operator accepted it for the capture. At the default payload size, SPROCKET requested **one sector per request**.

**Capture result:** the terminal reported `image complete: 59392 units captured`, writing `julian-disc-c-img`, `julian-disc-c-img.map`, and `julian-disc-c-img.json`. Its immediately preceding throttled progress line was `59391/59392 units (99%), 0 failed`; that was **not** a missing sector, because the subsequent completion message reported all 59,392 captured. The misleading final progress display is tracked in [issue #37](https://github.com/plicease/sprocket/issues/37). The capture screen showed **0 failed**. A full hard-disk JSON manifest, with any additional `suspect` or `conflicting` counts and a digest, was not supplied for this test.

**Post-capture validation on `athena`:** the image's first partition was available as `/dev/loop1p1`, mounted at `/home/ollisg/test/sprocket/julian-disc-c`. `df .` reported a **29M filesystem, 27M used, 2.1M available (93% used)**. A recursive `ls -aR` successfully traversed the mounted filesystem, showing MS-DOS system files and directories including `DOS/`, `BIN/`, `MTCP/`, `123R3/` (Lotus 1-2-3), `WP51/` (WordPerfect), `BC/` (Battle Chess), `GLOBAL/`, and `NEW/` (AGI software and resources).

A read-only filesystem check returned **without reporting errors**:

```text
sudo fsck.fat -vn /dev/loop1p1
System ID "IBM  5.0"
Media byte 0xf8 (hard disk)
512 bytes per logical sector
2048 bytes per cluster
2 FATs, 16 bit entries
32 sectors/track, 64 heads
32 hidden sectors
59360 sectors total
/dev/loop1p1: 1724 files, 13753/14802 clusters
```

The **59,360-sector FAT16 partition** plus **32 hidden sectors** accounts for the **59,392-sector whole-disk image**. This independently confirms the partition offset and filesystem geometry agree with the BIOS image dimensions. The filesystem check used `-n` and did not repair or alter the image.

**Scope of validation:** This establishes a **complete SPROCKET-reported physical hard-disk capture over a sustained serial session**, a mountable partition, readable directory tree, and a FAT16 filesystem check with no reported errors. It does **not** establish that every file's data matches an independent source checksum or that a separately captured image is byte-for-byte identical. Unlike the floppy test, no whole-file checksum comparison was supplied for C:.

### Real hardware: Model 70 (`miles`) vs Model 50 (`julian`) — same STAR16 floppy (2026-12-01)

On **2026-12-01**, the same physical **STAR16** 1.44 MB floppy was imaged first on `julian` (IBM PS/2 Model 50, 80286) and then twice on `miles` (IBM PS/2 Model 70, 80386) through SPROCKET's DOS BIOS-disk server. The Linux host was `twintwist` using `/dev/ttyS1`, the same null-modem cable and host serial hardware; the user moved the connections from one PC to the other without reconfiguring the host. All three disk-image manifests identify DOS SPROCKET **0.6.0**, host SPROCKET **0.4.0**, BIOS device **00h** (A:), **80 cylinders × 2 heads × 18 sectors**, and **2,880 × 512-byte units**. The successful `julian` run used **115200 baud**; the two archived `miles` floppy runs used **57600 baud**.

The following results were independently checked against the **three image, map, and JSON manifest triples** (`julian-disc-a-img`, `miles-disc-star16.img`, and `miles-disc-star16-2.img`) from the supplied `sprocket-floppy.tar.gz` test archive:

| Capture | Manifest status | Captured | Failed | Missing | Manifest image SHA-256 |
| --- | --- | ---: | ---: | ---: | --- |
| `julian-disc-a-img` | complete | **2880** | **0** | 0 | `c2e79fcd352baa74123f7f7eb05715cad20791327a8fc4f51b0c59890399f6f5` |
| `miles-disc-star16.img` | incomplete | **2864** | **16** | 0 | `c44973e51d30980e4043324f2ab401da25ee47f9f9c11ee17fca812791eefded` |
| `miles-disc-star16-2.img` | incomplete | **2870** | **10** | 0 | `43d2be74c97b6f1f258b5321ba352f31ee70b927bd92c9726f2782c612f5a16f` |

Each image's independently recomputed SHA-256 matched the hash in its manifest. Comparisons of each **successfully captured `miles` sector** against the corresponding 512-byte sector from the `julian` image produced **zero mismatches**: 2,864 + 2,870 = **5,734 successful sector reads**. All recorded failed-sector positions in the two `miles` images are zero-filled. The manifests report **no suspect or conflicting sectors**. Zero-filled failed positions were **excluded**, not treated as successful matches.

The failure locations (zero-based unit indices, derived from the maps' half-open `[start,end)` ranges) were:

- **`miles` run 1 (16):** `2719, 2720, 2723, 2754, 2768, 2769, 2786, 2801, 2803, 2804, 2831, 2833, 2835, 2862, 2863, 2865`.
- **`miles` run 2 (10):** `2737, 2754, 2803, 2804, 2817, 2833, 2835, 2862, 2863, 2865`.
- **Failed both times (8):** `2754, 2803, 2804, 2833, 2835, 2862, 2863, 2865`.
- **Union:** 18 unique failed sectors; across the two runs, **2,872 distinct sectors** were captured successfully by `miles`.

Every failed sector is between units **2719 and 2865**, corresponding to floppy **cylinders 75–79** (higher cylinder numbers lie nearer the *inner* edge of a 3.5-inch disk); the eight repeatedly failed units are in cylinders **76–79**. All failed reads returned BIOS status **`0x0010`**, conventionally the INT 13h CRC/ECC read error. Those are BIOS disk-read failures reported by the DOS server—not a transport checksum mismatch in the saved images.

**Separate serial observation:** During an earlier **115200-baud** imaging attempt on `miles`, the host showed intermittent pauses estimated at **30 seconds or longer**, with no noticeable drive activity, and the DOS server reportedly showed some dropped frames (exact counter values not recorded). The user observed no comparable pauses when lowering `miles` to **57600 baud**, and successfully tested resuming an interrupted **hard-disk** image at that changed rate. `julian` had previously imaged successfully at 115200. These serial observations are **not** evidenced by the three floppy image manifests; they are contemporaneous operator observations and should not be taken as a proven diagnosis or conflated with the BIOS CRC failures. In particular, the floppy read failures persisted at 57600.

**Interpretation and limits:** The successful-sector comparisons strongly support correct transfer and persistence of the bytes that BIOS returned. The repeated, end-of-disk BIOS `0x10` errors on `miles` suggest a **drive/media interaction**, potentially the Model 70's floppy drive, head positioning, or marginal media, but do not establish which is responsible. `julian`'s success on the same disk argues against the disk being universally unreadable. The image comparison is **not** an independently measured hardware-error root cause, a guarantee about failed sectors, or proof that the 115200-baud pauses and floppy failures share a cause.

**Potential follow-up:** Try a second known-good floppy in `miles`, compare the drive's read results near cylinders 75–79, collect per-session serial/dropped-frame counters, and use host traces to diagnose the separate 115200-baud pauses. Retain the partial images/maps as recovery and resume fixtures; do not silently consider a zero-filled failed sector valid data.

### Real hardware: P75 (`smokey`)

Run on 2026-10-22: `smokey`, an IBM ThinkPad 755CX (Pentium 75), running DOS. Linked to `twintwist` (`/dev/ttyS0`) by a null-modem cable. Each run was `sprocket hello --baud <rate> --port /dev/ttyS0 --trace trace.log`: `HELLO`, three 1024-byte pings and `CLOSE`.

| Baud | Result | Time per ping (1 KB each way) |
| --- | --- | --- |
| 9600 | clean | 2.173 s |
| 38400 | clean | 0.554 s |
| 115200 | clean | 0.200–0.202 s |

Each run negotiated protocol 1.0 with client 0.1.0 (DOS/x86), a 1024-byte maximum payload and no capabilities, and closed normally. Each ping time is close to the wire time for two 1 KB frames. 19200 and 57600 were not run. The corrected `BENCH.EXE` has not been run there yet (issue #9).

## First end-to-end emulator milestone

**Acceptance:** DOSBox-X boots a DOS environment, runs the Open Watcom-built `SPROCKET.EXE`, exchanges a version/capability handshake with the Rust host over the emulated COM1 link, and completes a small verified file transfer. Follow with a repeat under 86Box configured as an 8088-class PC.

## Terminal file server and standard protocols

`sprocket send` and `sprocket serve` talk to ordinary terminal programs rather than the SPROCKET client, so they are tested at every tier without any DOS build.

**Tier 0: automated (`cargo test`).** In-memory transports with test receivers:

- XMODEM: checksum and CRC modes, 1K blocks and fallback, corrupted blocks (NAK and resend), lost ACKs (timeout, duplicate discarded), NAKed EOT, receiver cancel, no receiver, sequence wrap, empty file.
- ZMODEM: exact length, filename and timestamp against the `zmodem2` receiver; corrupted data subpacket (ZRPOS recovery); receiver CAN cancel; no receiver; ZRQINIT repetition.
- Commands: `ls` (alphabetical, sizes, `-R`, symlink loops, Ctrl-C with typeahead kept), `cd`/`pwd` path handling, hidden files refused, Tab completion, command history, `set editing` and `--editing=off` basic input, `get` wildcards (batch order, stop after a failure), line editing, error messages, idle timeout, the `protocol` command, ZMODEM and XMODEM downloads returning to the prompt, a cancelled ZMODEM returning to the prompt, no-receiver errors, and disconnect.
- File tree: `..`, absolute paths, and symlinks leading outside the root are refused; symlinks inside it are allowed; hidden and escaping entries are not listed.

**Tier 0: interoperability (manual).** Run `sprocket` against lrzsz's `rz`/`rx` over a `socat` PTY pair. lrzsz is a test receiver only, never a SPROCKET dependency; it can be unpacked locally with `apt-get download lrzsz && dpkg-deb -x`, without installing it.

```sh
socat pty,raw,echo=0,link=/tmp/ptyA pty,raw,echo=0,link=/tmp/ptyB &
(cd recv && rz -q < /tmp/ptyB > /tmp/ptyB) &
sprocket send --protocol zmodem --port /tmp/ptyA FILE
cmp recv/FILE FILE        # exact bytes, name and mtime preserved
```

For `serve`, a script on `/tmp/ptyB` presses ENTER, types `get FILE`, starts `rz` when it sees the ZRQINIT signature `**\x18B00` (simulating auto-download), and checks that the prompt returns. For XMODEM it runs `rx`, and compares the received prefix and padded length.

**Tier 1: DOSBox-X.** Run a DOS terminal program (e.g. Telix or Procomm Plus, obtained separately and not vendored) with COM1 as a transparent null-modem, and point `sprocket serve --port tcp://…` at it. Check:

- Auto-download: with auto-ZMODEM enabled, `get FILE` starts the download with no further keys. With it disabled, a manual ZMODEM receive works.
- Fallback: XMODEM and XMODEM-1K via the terminal's manual receive; padding is reported correctly.
- Cancellation from the terminal (Ctrl-X / abort key) during ZMODEM and XMODEM returns to the prompt.
- Tab completion: the terminal sends Tab (0x09) rather than expanding it locally, and the backspace redraw looks right.
- Wildcards: `get *.EXE` with auto-ZMODEM receives every match without further keys.
- Interrupted transfers: kill the emulator or drop the link mid-transfer. The host must log the loss, reopen the port, and present a fresh banner; a partial file is never reported as complete.
- Integrity: compare received files with the host originals byte-for-byte (ZMODEM) or after truncation to the reported length (XMODEM).
- Path traversal: typed paths are resolved lexically and cannot climb above the top; the `files` layer then refuses `..`, hidden names, and symlinks that escape the root or lead to hidden files. The `files` unit tests cover direct traversal attempts.

**Tier 2/3.** Repeat auto-download and fallback on 86Box and on `smokey`/NuXT with real UARTs, at 9600 baud first, then higher rates. Windows 95 HyperTerminal on `smokey` has been verified to auto-download ZMODEM from `sprocket serve` at 38400 baud, with matching MD5 sums (2026-10-20). Its manual XMODEM and XMODEM-1K receives through the menu were also verified (MD5 match after truncation), with the menu returning after each. `sprocket send` over XMODEM to HyperTerminal also matched by MD5 after truncation, and a cancel in HyperTerminal mid-transfer was reported cleanly by the sender. Cancellation through the menu remains to be checked, and DOS-mode terminals still need testing.

The first ZMODEM download after an XMODEM receive was skipped by HyperTerminal (#3). A `--trace` capture showed byte-identical ZFILE frames for the skipped attempt and the successful retry: HyperTerminal answered the first with ZSKIP and the second with ZRPOS. Setting *Transfer → Receive File* back to Zmodem after the XMODEM receive avoided the skip. When retesting the bootstrap-then-serve sequence, reset that setting, or expect and accept one skip.

## Open questions

- Exact DOSBox-X and 86Box versions, launch/configuration commands and ROM provisioning strategy.
- Whether emulator CI can run reliably without an interactive display.
- Which disk formats and geometries to use for the first canonical fixtures.
- Whether to support PTY as a first-class host CLI transport or only as a test adapter.
