# RTracy server

A fork of [`Dimach/rtracy`](https://github.com/Dimach/rtracy) that reads the
`.utracy` v3 captures
[byond-tracy](https://github.com/auxtools/byond-runtime/blob/main/crates/byond-tracy/README.md)
writes. The binary is `rtracy3`.

This is a server for streaming `.utracy` capture files into the
[Tracy](https://github.com/wolfpld/tracy) profiler.

Works with Tracy 0.14 and 0.15 (protocol 82 and 83)

This server allow partial streaming of large snapshots to prevent huge memory usage

## The file it reads

Only `.utracy` **v3**, which is what byond-tracy writes: chunked, with
the proc table in the body. [`docs/utracy_v3.md`](docs/utracy_v3.md) is its spec, and `src/v3.rs`
reads it. Anything else is rejected at the header with the version it found.

Timestamps are not stored whole. Each one is a variable-width delta against the
previous timestamp in the same chunk, which is about half the file's bytes. The
chain restarts at every chunk, so resuming at a chunk boundary still rebuilds
the real times, and a delta the reader cannot decode stops the replay the same
way an unknown record tag does.

Zone colors say how the proc ran - interpreted, resumed after a sleep, dmeow's
compiled code, BYOND's own work, dmeow building the proc rather than running
it, or a `call_ext` into a native library - and a zone recolors as it closes if a runtime error unwound through it, a
compiled body handed its frame back, or the capture stopped while it was still
running (grey, so it does not read as a proc that returned right at the stop). A
stretch the recorder had to throw away shows up as its own grey zone saying how
much went missing, and the ticks it lost still count toward `-s` and `-l`.

A zone's name says the same thing in words, so nothing depends on remembering
what a color means. A proc's name gains ` [resumed]`, ` [jit]` or ` [building]`
for the kinds that are not a plain interpreted call, and gains a second label as
it closes if it did not simply return: ` [error]`, ` [restart]`, ` [deopt]` or
` [cut]`. An interpreted call that returned keeps its bare path.

A `call_ext` zone is named after the library function it called, with the
library as its file. The name comes from an ExternalName record
([spec](docs/utracy_v3.md#externalname)), so it is the one zone kind whose name
is not in the proc catalog.

The Statistics window gives each (proc, kind) pair its own named row, so
interpreted and compiled calls can be compared separately.

With `--plain-names` every zone of a proc goes out under its bare path, so the
proc has one row, with all its zones added up: interpreted, resumed and compiled
calls, and dmeow's builds of it. A proc under a stand-in still has no row of its
own ([below](#more-zone-names-than-tracy-holds)). No zone gets a second label as
it closes. The colors stay, so the timeline still tells most zones apart; a
` [restart]` zone has no color of its own and looks like a normal return. Use it
for tools that look procs up by name, or to compare with a capture of the C
byond-tracy.

Linux 516.1687 map-send captures also name six engine phases: per-client sending,
atom changes, mob changes, turfmap updates, animations, and worker dispatch/wait.
Map workers retain separate thread rows; serial sends stay on `Main`. These are
v3 engine locations, with no file-version change. The recording behavior and
supported build are documented in
[byond-tracy's README](https://github.com/auxtools/byond-runtime/blob/main/crates/byond-tracy/README.md#linux-map-send-phases).

Captures that include a hard delete also name three engine zones: `erase_ref`,
`erase_image_ref` and `scan_mem`. They work on both platforms. Linux captures
can also hold `rebalance_strings`, BYOND rebuilding its string tree.

A capture taken while the replay recorder runs also names six more:
`replay tick` and the five phases inside it, `replay atoms`, `replay turfs`,
`replay vis_contents`, `replay clients` and `replay animations`.

## More zone names than Tracy holds

Tracy 0.14 and 0.15 keep a zone's source location in 16 bits, so one trace holds about
32,765 static ones, and about as many allocated ones in a separate list. rtracy
uses one per (proc, kind) pair, or one per proc with `--plain-names`. A full
round has more pairs than the first list holds: a 97-minute capture of a live
round has 50,316. One past a list's limit and `tracy-capture` stops with "Too
many source locations", while the GUI crashes.

So before it listens, rtracy reads the part of the capture it is going to replay
once and adds up the time spent in each location's zones. The 32,000 that took
the most get a static source location. The next 32,000 get an allocated one:
Tracy gets its file, line and name in a small message ahead of each of its
zones, and gives it a Statistics row like any other. Only what is left after
that goes out under a stand-in, one per kind (`other procs`,
`other procs [jit]`, `other procs [resumed]`, `other procs [building]`,
`other call_ext zones`), and
each of those zones is renamed to what it really is, so the timeline reads the
same in all three cases. Capture gaps always share one `capture gaps` stand-in,
since each gap's text is its own.

What changes for a proc under a stand-in, which takes more than about 64,000
locations:

- The Statistics window has no row for it, only the stand-in's.
- Find Zone finds it under the stand-in's name, with "Group by: Zone name"
  splitting the procs back out.
- Clicking its zone opens no source.

A 30,000-tick window of that capture (`-l 30000`) has 39,838 locations. It
replays into `tracy-capture` with every one named and no stand-in, and
`tracy-csvexport` lists 39,838 rows for it.

The writer stores those per-location totals in a small table beside each chunk
([spec](docs/utracy_v3.md#totals-table)), so for the whole capture rtracy reads
the tables and decompresses no records. A capture from a writer without the
tables, or a `-s`/`-l` window, still reads the records through. On the 3.4 GB
capture, which predates the tables, that takes 63 seconds on this machine,
during which rtracy says what it is doing and accepts no connection. How long
the tables take on a capture that size is not measured yet.

It goes by time rather than by how often a proc ran because dmeow builds a proc
once or twice. Keeping the most-called put nearly every build under a stand-in,
505 seconds of that capture.

## Seeing the DM source

`--source-root <dir>` (or `-r`) points rtracy at a checkout. Clicking a zone in
Tracy then opens the `.dm` file with the recorded line highlighted. Without it
every source request is answered "not available", which is what rtracy did
before.

The paths in a capture are whatever auxtools reported when it was recorded, and
nothing checks them against the checkout. Replay against a different commit and
Tracy shows the wrong lines with nothing warning you. A file that does not
exist, reaches outside the root, or runs to 256 KiB or more is refused, and
Tracy falls back to its own "source not available".

## Messages

The message log carries dmeow's decisions, pinned to the tick they happened on:
a proc it refused to compile with the reason, a proc it demoted after too many
deopts, a compiled proc handing its frame back and why, and a proc the auto-tier
never tried. The last two would repeat forever, so dmeow says each one once per
capture and caps the family - see byond-tracy's README, under
[Messages](https://github.com/auxtools/byond-runtime/blob/main/crates/byond-tracy/README.md#messages).
They are colored by severity. A capture recorded without dmeow, or with a dmeow
built without the `tracy` feature, has none.

BYOND's own thread is `Main`. dmeow's compile workers each get their own Tracy
thread, named the way dmeow names them (`dmeow-compile-0`), carrying one zone
per proc built with `emit`, `optimize` and `codegen` nested inside it.

## Plots and sections

Both come straight out of the capture. A plot is a number graphed under the
timeline; a section is a named band drawn above the zones, one row per category.
A band the capture leaves open at the stop is closed at the stop time, and a
band whose start is behind `-s` is dropped whole rather than sent as a lone end.
What writes them: byond-tracy's README, under
[Plots](https://github.com/auxtools/byond-runtime/blob/main/crates/byond-tracy/README.md#plots) and
[Sections](https://github.com/auxtools/byond-runtime/blob/main/crates/byond-tracy/README.md#sections).

## Reading a wake-up

A sleeping proc waking up shows as a run of ` [resumed]` zones back to back
under `server_tick`, and the **last** of them is the proc that slept. BYOND
parks a sleeper's callers along with it, restarts the outermost one, and that
one replays its callee before doing anything else. The outermost is usually a `waitfor = 0` wrapper such as `InvokeAsync`
or `StartProcessing`, because that is where the parked chain stops.

To see every wake-up of one proc, use Tracy's Find Zone on its ` [resumed]`
name, which `--plain-names` leaves out. There is no Tracy row per sleeping task: BYOND makes a fresh copy of the
frame on every sleep, so nothing identifies one task across its naps, and a row
per proc name is what Find Zone already is.

rtracy reads v3 only. A reader for v2, the C byond-tracy's format, is in this
repo's `git log` if it is ever wanted.

The v3 reader has been checked against Tracy 0.14 itself: a capture from a live
DreamDaemon replays with every zone named, and the per-proc call counts Tracy
reports match what the DM source calls. Tracy 0.15's `tracy-capture` has only
replayed `tests/fixtures/capture.utracy`, which came back with all its zones.

The per-thread split was checked the same way, replaying
`tests/fixtures/capture.utracy`: `tracy-csvexport -u` has a `thread` column, and
the compile zones come back on a different thread from `server_tick`, with the
durations the fixture wrote. It prints Tracy's own numeric thread index rather
than the name, so the name itself is covered by `thread_name` in `src/v3.rs`'s
tests and by looking at the GUI.

Checking a replay without a human looking at it, which is how the above was
done:

```bash
rtracy3 capture.utracy -p 8086 &
tracy-capture -o out.tracy -a 127.0.0.1 -p 8086 -f -s 10
tracy-csvexport out.tracy     # every zone name, with its call count
```

`-s` matters: Tracy only asks for zone names once it has parsed the zones, so a
client that hangs up immediately leaves every name reading `???`.

# Usage
Just run `rtracy3` with a .utracy file as arg and connect using capture or tracy.

A capture byond-tracy split into `x.utracy.001`, `.002`, ... opens the same way:
give `x.utracy` or any one part, and rtracy3 reads the parts as one file.
The binary is `rtracy3` so it can sit on PATH beside the old `rtracy`, which
reads v2.

Server support multiple connection at the same time

Optional arguments
| Arg | Info |
| --- | ------------- |
| -p port | Port on wich server will be run  |
| -s skip | Skip desired amount of frames from snapshot begin |
| -l limit | Limit desired amount of frames to be streamed |
| -r dir | Checkout the capture's `.dm` paths are relative to |
| --plain-names | One name and one Statistics row per proc, without ` [resumed]`, ` [jit]`, ` [error]` and the like |

For example if you want to stream 30 minutes of data after 10 minutes from start (assuming you snapshot written at 10 frames per second) run ./rtracy3 you_file.utracy -s 6000 -l 18000

# Why
RTracy created to resolve two main problems of @AffectedArc07 ParaTracyReplay script (https://github.com/AffectedArc07/ParaTracyReplay): 
1. Query handling while loading, wich allow you to stop load snapshot at any time without getting ??? on all callsights
2. Partial file streaming wich allow to open 100GB snapshots without 128GB of ram

Also this server slightly faster

# Contributing
Please do
