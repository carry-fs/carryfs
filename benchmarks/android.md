# Android USB benchmark

The benchmark opens both filesystems through Android's Storage Access
Framework. It runs in an independent app and measures each provider and its
storage driver together. See the [run instructions](../android/README.md#compare-usb-filesystems)
and [per-round data](android.tsv).

## Samsung Galaxy S25 Ultra

Measured on November 24, 2026, on a Galaxy S25 Ultra running Android 17.
Both runs used existing 8 GiB partitions on the same OCZ Vertex 4 SSD and
USB connection. CarryFS used its userspace Bulk-Only Transport driver.
Android mounted exFAT over UAS with `dirsync`. The benchmark reused the
partitions and removed its own files after each round.

Each cell shows the median and the range. The runs were grouped by
filesystem, with CarryFS 0.2.0 measured first using the APK already on the
phone. The exact source commit of that APK is unknown. These are preliminary
results for this setup. A follow-up with build `d5802bd` hit a USB timeout
before it could mount the CarryFS partition.

| Android workload | CarryFS, 3 rounds | exFAT, 5 rounds |
| --- | ---: | ---: |
| Write 512 MiB and sync (MiB/s) | 79.42 (68.12–84.29) | 211.52 (207.80–212.43) |
| Read 512 MiB immediately after write (MiB/s) | 99.86 (95.32–101.15) | 5,582.68 (5,412.53–6,119.69) |
| Create and write 1,000 files (files/s) | 57.70 (57.50–59.05) | 329.37 (300.03–333.53) |
| List the names and sizes of 1,000 files (ms) | 59.90 (52.85–66.78) | 15.97 (15.53–17.79) |
| Remove 1,000 files (ms) | 1,461.44 (1,449.75–1,486.10) | 1,790.09 (1,784.31–2,035.64) |

The read includes the effect of each provider's cache. Kernel disk
counters recorded under 2 MiB of reads over USB during the exFAT session,
while the benchmark read and checked 2,560 MiB. Small-file operations use
ordinary document calls without a separate sync step. The desktop suite
uses different cache controls and sync points.

## Ten-round USB comparison

The same phone, SSD, and adapter ran ten rounds per build with 128 KiB
requests. The run order was exFAT, CarryFS at `d5802bd`, and the two
CarryFS candidates. Each cell shows the median and distance to the observed
minimum and maximum. See the [per-round USB data](android-usb-128k.tsv).

| Workload | Unit | CarryFS baseline | Initial candidate | Revised candidate | exFAT |
| --- | --- | ---: | ---: | ---: | ---: |
| Write 512 MiB and sync | MiB/s | 145.6 (−7.8/+2.8) | 134.3 (−8.2/+4.9) | 130.0 (−4.8/+0.8) | 211.0 (−3.6/+1.3) |
| Read 512 MiB after write | MiB/s | 157.3 (−10.2/+5.4) | 145.2 (−6.6/+1.5) | 140.0 (−1.3/+1.2) | 5,280.1 (−425.3/+229.2) |
| Create and write 1,000 files | files/s | 83.3 (−4.8/+3.6) | 81.0 (−3.7/+3.4) | 79.2 (−1.2/+1.5) | 297.1 (−22.3/+37.2) |
| List 1,000 files | ms | 22.1 (−2.4/+9.8) | 34.4 (−10.6/+8.3) | 32.2 (−9.5/+14.1) | 18.4 (−1.0/+0.5) |
| Remove 1,000 files | ms | 856.8 (−31.0/+101.5) | 935.5 (−49.1/+120.8) | 1,041.9 (−17.3/+5.0) | 2,020.8 (−270.0/+135.2) |

Both candidates regressed on USB and were reverted. The initial candidate
moved reclamation out of every written file's close. The revision restored
reclamation for dirty closes and skipped a redundant barrier after an
explicit fsync. A simulated USB transport counted 3,000 durability barriers
to create 1,000 files, which helps explain the cost of small-file writes.
Android's cache served the large exFAT read, so that row measures
read-after-write through each provider.

### USB transfer experiment

After the SSD reconnected in a later session, a separate build raised
the SCSI read limit from 64 KiB to 128 KiB and the USB write transfer size
from 16 KiB to 32 KiB. The provider used the original code. A fake USB
transport verified the readback and counted half as many read transfers
and 47% fewer outbound transfers for a 32 MiB write. Those counts measure
USB calls, without the device's transfer latency.

| Workload | Unit | Wider transfers |
| --- | --- | ---: |
| Write 512 MiB and sync | MiB/s | 80.1 (−0.9/+12.6) |
| Read 512 MiB after write | MiB/s | 73.0 (−0.9/+9.3) |
| Create and write 1,000 files | files/s | 57.2 (−6.0/+3.6) |
| List 1,000 files | ms | 51.0 (−27.5/+16.4) |
| Remove 1,000 files | ms | 865.4 (−26.5/+16.4) |

The repeat with the original transfer sizes failed on its first sequential
read after a USB-port reset. usbfs returned `ENOMEM` and then protocol
errors. Linux allocates a kernel buffer for every synchronous bulk transfer
and can reject the allocation before submitting it. [Linux USB implementation](https://raw.githubusercontent.com/torvalds/linux/v6.6/drivers/usb/core/devio.c)

The driver now retries a rejected read in 16 KiB pieces and keeps that
limit for the connection. An injected failure verified that every byte
arrives in order and a short packet still ends the read. The default
transfer sizes remain in place.

## Initial provider experiment on an internal image

The table compares the CarryFS provider at `d5802bd` with an experiment that
used bounded document-name lookups and publication-only close and fsync. Both
builds ran the same [instrumented workload](../android/README.md#test) on the
same phone, each starting with a fresh copy of a 1 GiB CarryFS image on internal storage.
The native library used the release profile in both builds. The client sent
128 KiB sequential requests and checked every byte on readback.

Each cell shows the median and the observed spread below and above it.
Each build completed ten rounds. The [raw samples](android-image.tsv) contain
all five measurements from each round.

| Workload | Unit | Baseline | Candidate |
| --- | --- | ---: | ---: |
| Write 512 MiB and sync | MiB/s | 401.2 (−92.1/+153.5) | 433.6 (−88.7/+59.3) |
| Read 512 MiB after write | MiB/s | 421.5 (−45.9/+26.9) | 435.7 (−20.1/+13.9) |
| Create and write 1,000 files | files/s | 274.3 (−20.1/+6.6) | 290.9 (−3.3/+5.6) |
| List 1,000 files | ms | 11.7 (−1.9/+5.3) | 11.2 (−0.9/+3.8) |
| Remove 1,000 files | ms | 441.2 (−173.9/+20.6) | 363.1 (−9.4/+58.4) |

Creation improved by 6.1% at the median, with no overlap between the observed
ranges. Removal took 17.7% less time at the median, with overlap. The
sequential and listing measurements also overlapped. These runs isolate the
provider and CarryFS core on internal storage.

## Small-file deletion on Android

The Android provider now gets the parent directory from the delete operation.
This avoids a second document lookup and lets it notify the parent that
actually contained the removed document.

The baseline was `ceaf137`. Both builds used the release native library on
the same phone and alternated in batches of five rounds, each starting with
a fresh 1 GiB CarryFS image on internal storage. The instrumented workload
ran with `-e smallOnly true` and checked that the listing contained all
1,000 names and sizes and that every removal succeeded. The table shows the
median and observed spread over ten rounds per build. The
[raw samples](android-image.tsv) use the `delete-baseline` and
`delete-single-lookup` labels.

| Workload | Unit | Baseline | Single lookup |
| --- | --- | ---: | ---: |
| Create and write 1,000 files | files/s | 290.53 (−11.69/+8.80) | 287.57 (−7.16/+4.66) |
| List 1,000 files | ms | 13.71 (−3.69/+3.69) | 13.91 (−3.93/+5.83) |
| Remove 1,000 files | ms | 448.64 (−14.65/+15.97) | 428.03 (−9.21/+6.81) |

Median removal time fell by 4.6%. Creation and listing varied within the
observed spread. A separate USB diagnostic run spent 5.9 seconds in 2,940
SCSI cache flushes during the 17-second creation phase. Reordering and
buffering metadata did not cut the number of SCSI writes for creation in
the simulated transport, so the adapter keeps its existing write and
durability behavior. Both builds timed out during USB mount in the
follow-up comparison, so the deletion result is for internal storage.

## November 28 comparison

Measured on a Galaxy S25 Ultra (SM-S938B) running Android 17 build
`S938BXXUDDZJB`. The OCZ Vertex 4 sat in its usual enclosure (USB ID
`13fd:5917`) and linked at SuperSpeed. Both filesystems used the same 8 GiB
partitions as before and ran ten rounds each through the benchmark app,
exFAT first. The first CarryFS run used `adfe776` with the document-lookup
and USB-handoff changes described below. The second also had read-ahead and
ran about an hour later. See the [per-round data](android-2026-11-28.tsv).

| Workload | Unit | CarryFS, first | CarryFS, read-ahead | exFAT, first | exFAT, second |
| --- | --- | ---: | ---: | ---: | ---: |
| Write 512 MiB and sync | MiB/s | 70.1 (−1.3/+4.8) | 151.8 (−4.3/+1.4) | 211.0 (−13.7/+2.0) | 210.8 (−13.8/+2.4) |
| Read 512 MiB, wall time | MiB/s | — | 215.4 (−117.5/+4.7) | — | 824.9 (−75.2/+101.7) |
| Read 512 MiB, time in reads | MiB/s | 75.6 (−3.2/+11.8) | 440.5 (−315.7/+5.2) | 6,270.0 (−1,383.7/+1,199.1) | 7,280.2 (−446.2/+1,656.2) |
| Create and write 1,000 files | files/s | 56.2 (−3.4/+5.1) | 91.2 (−2.2/+2.0) | 327.4 (−35.7/+23.8) | 341.9 (−33.2/+17.1) |
| List 1,000 files | ms | 48.0 (−18.3/+38.8) | 26.6 (−9.3/+11.6) | 18.1 (−2.4/+2.3) | 17.7 (−2.1/+1.0) |
| Remove 1,000 files | ms | 757.9 (−9.1/+23.1) | 691.7 (−6.3/+30.7) | 1,760.3 (−71.6/+345.1) | 1,789.7 (−60.5/+180.9) |

The drive's state moved CarryFS's results more than any code change did. In
the read-ahead comparison below, the same build wrote at 139–152 MiB/s in
its first batch and at 69–95 MiB/s fifteen rounds later, after about 8 GiB of
writes. Small-file creation fell from 97 to 68–76 files/s over the same
batches. The first CarryFS run, and the November 28 runs of `d5802bd` at
69 MiB/s, caught it in the slow state. The slow state reaches CarryFS only:
in the [current-build runs](#current-build), exFAT wrote at 208–212 MiB/s
in the minutes right after a CarryFS batch at 67–75 MiB/s. The drive likely
answers each command more slowly while it is busy inside. Android's UAS
driver hides that by queueing commands, and Bulk-Only Transport, which
sends one command at a time, cannot. Compare builds only within alternating
batches.

The workload originally timed only `readFully`. With read-ahead the provider
keeps reading while the client checks each chunk, so that figure can exceed
the link. The wall time includes the checks and is the figure to compare.
The checks also bound exFAT's wall time.

### Current build

The build with read-ahead, 256 KiB transfers and the transfer-memory
fallback below ran later on November 28. The order was exFAT ten rounds,
CarryFS ten, CarryFS five, exFAT five, then CarryFS five. The middle CarryFS
batch caught the slow state from round one, so its rounds are listed apart.
The phone was on battery at 29–35 °C.

| Workload | Unit | CarryFS, 15 rounds | CarryFS, slow batch | exFAT, 15 rounds |
| --- | --- | ---: | ---: | ---: |
| Write 512 MiB and sync | MiB/s | 148.6 (−4.7/+56.9) | 68.9 (−1.8/+6.5) | 210.9 (−4.1/+2.7) |
| Read 512 MiB, wall time | MiB/s | 209.2 (−113.7/+25.3) | 94.7 (−28.0/+111.4) | 712.5 (−295.1/+176.2) |
| Create and write 1,000 files | files/s | 79.7 (−4.2/+11.8) | 54.7 (−1.3/+9.9) | 306.5 (−78.0/+44.2) |
| List 1,000 files | ms | 34.0 (−14.5/+13.5) | 42.7 (−20.1/+31.3) | 17.7 (−1.6/+5.7) |
| Remove 1,000 files | ms | 748.6 (−56.3/+91.1) | 765.1 (−30.5/+46.9) | 1,868.7 (−192.2/+566.0) |

Against the read-ahead run earlier that day, CarryFS matched on writes and
reads in its fast state. It created files 13% more slowly and listed 28% more
slowly. exFAT also created files 10% more slowly and read 14% more slowly
than in its earlier run, so the phone, which warmed during these runs, likely
accounts for part of that. Writes still reach about 70% of exFAT, and removal
still takes 40% of exFAT's time.

**Transfer memory.** The first run of the 256 KiB build failed in its first
round: usbfs returned `ENOMEM` for a 256 KiB bulk OUT transfer, and the
volume faulted. The kernel allocates each usbfs transfer as one contiguous
buffer, and a 64-page allocation can fail once memory is fragmented. The
next run logged the same failure in round one. CarryFS now drops to 16 KiB
pieces for the rest of the mount, as reads already did. In the fast state
that cost nothing: the batch that fell back wrote at 145–153 MiB/s. In the
slow state, 16 KiB pieces wrote at about 70 MiB/s against 93 MiB/s, as in
[Transfer size](#transfer-size).

Later runs fell back within seconds of most mounts, for reads too. The
synchronous `USBDEVFS_BULK` ioctl copies through one `kmalloc` of the whole
transfer. CarryFS now submits each transfer as an asynchronous URB and waits
for it. The kernel then splits a large buffer into 16 KiB scatter-gather
pieces on xHCI controllers, so no large allocation is needed. The fallback
stays for controllers without scatter-gather. Builds with the synchronous
ioctl and with URBs ran the full instrumented workload in alternating
five-round batches, all in the drive's slow state:

| Workload | Unit | Synchronous ioctl | URBs |
| --- | --- | ---: | ---: |
| Write 512 MiB and sync | MiB/s | 81.4 (−12.4/+20.2) | 92.0 (−3.0/+3.8) |
| Read 512 MiB, wall time | MiB/s | 217.1 (−159.2/+2.9) | 215.8 (−156.0/+2.7) |
| Create and write 1,000 files | files/s | 69.6 (−1.7/+5.8) | 73.3 (−1.1/+1.2) |

The synchronous build wrote at 89–102 MiB/s in its first batch and fell back
in its second, which then wrote at 69–74 MiB/s. The URB build never fell
back and wrote at 89–96 MiB/s in both batches. Each batch had one read
round near 60 MiB/s, whatever the build.

Sending each coalesced 1 MiB run as one WRITE command, in 256 KiB pieces,
made no difference: 141 against 145 MiB/s in a fast-state pair. Every batch
of that comparison fell back to 16 KiB pieces, so it did not get a cleaner
rerun.

### Publishing on the tick

Closing a written file published it at once, with three SYNCHRONIZE CACHE
commands. Creates, renames and deletes already waited for the maintenance
tick, which publishes about once a second. Closed files now wait for it
too, and fsync and eject still publish at once. In alternating five-round
batches of the instrumented small-file workload, creation rose from 61–77 to
401–419 files/s, and listing 1,000 files fell from 31–60 ms to 8–14 ms.

The benchmark app then ran this build with URB transfers against exFAT,
exFAT first and last.

| Workload | Unit | CarryFS | exFAT |
| --- | --- | ---: | ---: |
| Write 512 MiB and sync | MiB/s | 118.9 (−33.7/+85.2) | 212.0 (−5.1/+1.2) |
| Read 512 MiB, wall time | MiB/s | 203.5 (−133.1/+16.3) | 797.5 (−354.2/+96.3) |
| Create and write 1,000 files | files/s | 290.7 (−12.2/+32.9) | 316.9 (−87.3/+48.0) |
| List 1,000 files | ms | 13.0 (−2.0/+15.3) | 18.8 (−2.6/+6.9) |
| Remove 1,000 files | ms | 793.5 (−85.6/+40.9) | 1,951.6 (−271.4/+309.5) |

CarryFS now lists and removes faster than exFAT and creates files within
exFAT's spread. Its first batch wrote at 200–204 MiB/s in four of five
rounds, close to exFAT's 207–213, with 256 KiB transfers that no longer fall
back. The second batch caught the drive's slow state and wrote at
85–92 MiB/s. Reads remain bound by AppFuse on CarryFS's side and by the page
cache on exFAT's.

A closed file can now be lost if the drive is pulled within about a second
without an eject. Android's exFAT driver does not flush the drive on close
either.

### UAS

CarryFS now speaks UAS to drives that offer it. It finds the UAS
alternate setting and its pipes in the device's raw descriptors, allocates
up to 16 bulk streams, and queues each batch of READs or WRITEs on them,
one stream per command. Drives without UAS, or where setting it up fails,
keep Bulk-Only Transport. There is no task management yet: a transport
error faults the volume until Eject resets the drive.

Builds with Bulk-Only Transport and with UAS, both publishing on the tick,
ran the full instrumented workload in alternating five-round batches. A
second comparison then raised write coalescing from 1 MiB to 4 MiB, which
puts 16 WRITEs in flight instead of 4. All batches ran in the drive's slow
state.

| Workload | Unit | Bulk-Only | UAS, 1 MiB | UAS, 1 MiB, second run | UAS, 4 MiB |
| --- | --- | ---: | ---: | ---: | ---: |
| Write 512 MiB and sync | MiB/s | 89.2 (−1.4/+13.2) | 109.8 (−7.4/+10.4) | 103.2 (−3.2/+11.1) | 113.6 (−3.3/+8.5) |
| Read 512 MiB, wall time | MiB/s | 216.0 (−2.3/+1.6) | 218.6 (−122.2/+2.0) | 219.1 (−5.7/+2.3) | 219.2 (−4.4/+1.3) |
| Create and write 1,000 files | files/s | 416.1 (−7.8/+4.1) | 413.9 (−13.9/+3.8) | 395.7 (−13.8/+6.5) | 399.0 (−14.9/+11.4) |

UAS wrote 23% faster than Bulk-Only Transport, and 4 MiB coalescing added
another 10%. It also lost the slow read round that most Bulk-Only batches
showed. exFAT, through the kernel's UAS driver, still writes at about
210 MiB/s in the slow state. Its page cache lets it keep far more data in
flight than one 4 MiB run.

Unplugging the drive in the middle of a UAS write failed that write with
`ESHUTDOWN` and raised no unsafe-removal alert, since Android had nothing
mounted from it. After replugging, CarryFS mounted it again over UAS.

### Where CarryFS loses time

A profiling build timed every SCSI command and every AppFuse callback over
the instrumented workload.

**Small files.** Each created file is one publish. A publish sends three
SYNCHRONIZE CACHE commands: after the data and tree pages, after root A and
after root B. One round sent 3,022 for 1,000 files, at 2.0 ms each. That is
6 ms per file, and about 8 WRITE commands add 1.3 ms. The drive alone caps
creation near 135 files/s. Linux's exFAT driver waits for its directory
writes but does not flush the drive's cache for them. Publishing on the
tick now shares those barriers among all files closed within a second; see
[Publishing on the tick](#publishing-on-the-tick). Fewer barriers per publish
would still need a core change.

**Sequential writes.** Bulk-Only Transport runs one command at a time, and
CarryFS sends each 256 KiB WRITE as 16 KiB synchronous transfers. In three
rounds per size in the same drive state, 16 KiB pieces wrote at 71 MiB/s,
64 KiB pieces at 90–93 and 256 KiB pieces at 93–95. The 16 KiB limit protects
a Lexar stick that dropped off the bus with larger transfers. Drives that also
offer UAS, such as this enclosure, now use 256 KiB pieces and 256 KiB READs
until the kernel runs short of transfer memory; see
[Transfer size](#transfer-size) and [Current build](#current-build). The remaining gap is Bulk-Only Transport
itself: the kernel's UAS driver, which exFAT uses, queues several commands.
Closing it would take a UAS driver in CarryFS. usbfs offers what one
needs: the bridge's alternate setting 1, bulk streams through
`USBDEVFS_ALLOC_STREAMS`, and URBs tagged with a stream ID. That replaces
the transport and its error recovery, and this enclosure is the only UAS
device tested so far, so it has not been attempted. A probe build confirmed
the host side on the Galaxy S25 Ultra: after selecting alternate setting 1,
`USBDEVFS_ALLOC_STREAMS` granted 2, 16 and 32 streams (32 being the bridge's
limit) on its status, data-in and data-out endpoints, and alternate setting
0 then mounted normally. Queueing would also hide
the drive's slow state, which only Bulk-Only Transport exposes.

**Sequential reads.** exFAT's read after write comes from Android's page
cache. On November 24 the kernel disk counters recorded under 2 MiB of USB
reads, and 7,280 MiB/s is beyond USB 3.2 Gen 1. No USB driver can match that
without caching the whole file in memory. CarryFS reads through AppFuse,
which passes the provider 64 KiB per callback. Without read-ahead, each
callback waited about 375 µs for its USB READ and spent about 350 µs more in
AppFuse. CarryFS now fetches the next 256 KiB on a worker thread while the
current callback returns.

**Listing.** The second run listed in 26.6 ms against exFAT's 17.7 ms, and
the first run's spread covers both. Timing inside the provider split each
1,000-entry listing about evenly between the native page reads (15–31 ms)
and building cursor rows (14–23 ms). Both halves rose and fell together
from round to round, which points to CPU clock and scheduling on the
provider's binder thread rather than one slow call. Looking up the MIME
type once per row instead of twice made no measurable difference.

### Transfer size

Drives that offer UAS now take 256 KiB bulk OUT transfers and 256 KiB READ
commands. Builds with and without that change, both with read-ahead, ran
the full instrumented workload in alternating five-round batches.

| Workload | Unit | 16 KiB pieces, 64 KiB reads | 256 KiB transfers |
| --- | --- | ---: | ---: |
| Write 512 MiB and sync | MiB/s | 70.0 (−1.8/+27.7) | 93.5 (−2.8/+33.5) |
| Read 512 MiB, wall time | MiB/s | 189.1 (−136.3/+24.6) | 221.8 (−166.4/+4.2) |
| Create and write 1,000 files | files/s | 73.0 (−5.6/+2.3) | 72.7 (−2.9/+4.9) |

Each batch agreed: 16 KiB batches wrote at 68–74 MiB/s after their first
round, and 256 KiB batches at 90–95.

### Read-ahead

Builds `8a073a5` and read-ahead ran the full instrumented workload in
alternating five-round batches.

| Workload | Unit | Without | Read-ahead |
| --- | --- | ---: | ---: |
| Read 512 MiB, wall time | MiB/s | 78.3 (−38.6/+41.5) | 178.3 (−123.4/+34.1) |
| Read 512 MiB, time in reads | MiB/s | 119.6 (−45.7/+46.5) | 386.0 (−274.4/+66.5) |

Within each drive state, read-ahead read faster: 175–197 MiB/s in four of
five rounds against 114–119 MiB/s while the drive was fast, and 54–212
against 39–42 MiB/s once it slowed.
Writes, creation and removal followed the drive's state, not the build.

### Document lookup

`isChildDocument` now asks the native layer for the parent ID only, and the
session remembers the name of the document it created or found last. The
instrumented small-file workload alternated builds in five-round batches.

| Workload | Unit | USB, `adfe776` | USB, lookup | Image, `adfe776` | Image, lookup |
| --- | --- | ---: | ---: | ---: | ---: |
| Create and write 1,000 files | files/s | 73.2 (−5.4/+6.8) | 74.7 (−4.2/+3.7) | 326.6 (−1.5/+2.9) | 332.0 (−3.4/+30.4) |
| List 1,000 files | ms | 46.0 (−17.2/+24.0) | 49.2 (−17.5/+26.8) | 11.8 (−2.9/+6.0) | 11.2 (−2.0/+9.2) |
| Remove 1,000 files | ms | 399.6 (−9.3/+13.7) | 391.2 (−66.8/+15.6) | 388.6 (−12.3/+13.6) | 370.3 (−3.0/+7.5) |

On the internal image, creation rose 1.6% and removal took 4.7% less time at
the median. On USB the differences stayed inside the spread.

### Handing the drive between Android and CarryFS

This bridge fails Bulk-Only commands after Android's UAS driver has used it.
The first command times out after 20 seconds, and later attempts alternate
between timeouts and `EPROTO`. A Bulk-Only reset and cleared halts do not
recover it, but a USB reset does. A reset makes the kernel rebind its UAS
driver, so CarryFS now resets the device after claiming it and claims it
again before Android can mount anything. Eleven mounts in a row succeeded on
the first command in 4–5 seconds. The last was a replug with CarryFS set to
open automatically, which mounted half a second after the drive appeared.

Releasing the drive had the opposite problem. Without a reset, Android's UAS
driver took 30–60 seconds to find the disk again, or never did until the
drive was replugged. CarryFS now resets the drive when it releases it, and
Android remounted exFAT within 2 seconds after each of nine releases.

Claiming the drive while Android has a volume mounted from it removes that
volume without an unmount. Samsung then shows **Restart your phone**, the
same unsafe-removal alert (`BAD_REMOVAL_USB`) it shows when the cable is
pulled while Android has the volume mounted. Unmounting another volume takes
a permission only system apps get, so CarryFS asks first and offers
**Mount anyway**. Unmount the volume in the Files app (on Samsung: My Files,
USB storage, ⋮, Unmount) or with `adb shell sm unmount public:8,67`. The
storage settings intent opened a chooser and a page without USB volumes on
this phone. After a CarryFS eject, Android mounts the volume again, so
unmount it there before pulling the cable.
