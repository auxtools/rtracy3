# RTracy server

Vendored from [`Absolucy/rtracy`](https://github.com/Absolucy/rtracy) (a fork of
`Dimach/rtracy`) at commit `455a64f`, on 2026-09-17. `tooling/rtracy` is the
checkout it came from and is no longer where changes go - edit this copy.

This is a server for streaming `.utracy` capture files into the
[Tracy](https://github.com/wolfpld/tracy) profiler.

Works with Tracy 0.14 (protocol 82)

This server allow partial streaming of large snapshots to prevent huge memory usage

## The file it reads

Only `.utracy` **v3**, which is what `crates/byond_tracy` writes: chunked, with
the proc table in the body. `profiling/utracy_v3.md` is its spec, and `src/v3.rs`
reads it. Anything else is rejected at the header with the version it found.

Timestamps are not stored whole. Each one is a variable-width delta against the
previous timestamp in the same chunk, which is about half the file's bytes. The
chain restarts at every chunk, so resuming at a chunk boundary still rebuilds
the real times, and a delta the reader cannot decode stops the replay the same
way an unknown record tag does.

Zone colors say how the proc ran - interpreted, resumed after a sleep, dmeow's
compiled code, BYOND's own work, or dmeow building the proc rather than running
it - and a zone recolors as it closes if a runtime error unwound through it, a
compiled body handed its frame back, or the capture stopped while it was still
running (grey, so it does not read as a proc that returned right at the stop). A
stretch the recorder had to throw away shows up as its own grey zone saying how
much went missing, and the ticks it lost still count toward `-s` and `-l`.

A zone's name says the same thing in words, so nothing depends on remembering
what a color means. A proc's name gains ` [resumed]`, ` [jit]` or ` [building]`
for the kinds that are not a plain interpreted call, and gains a second label as
it closes if it did not simply return: ` [error]`, ` [restart]`, ` [deopt]` or
` [cut]`. An interpreted call that returned keeps its bare path.

That also fixes the Statistics window. rtracy already gives each (proc, kind)
pair its own source location, so Tracy already counted a proc's interpreted and
JIT calls in separate rows - it just showed the same name on both, which made
the split useless. Now the rows say which is which.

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
capture and caps the family - see `crates/byond_tracy/README.md` § Messages.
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
What writes them: `crates/byond_tracy/README.md` § Plots and § Sections.

## Fibers

`--fibers` puts each sleeping proc's wake-ups on a Tracy row of its own, named
after the proc, instead of leaving them among everything else that ran between
naps. It is off by default.

It is worked out here rather than recorded, so a capture already on disk gets it
with no re-record: a resumed zone with nothing but engine zones open above it is
the scheduler waking a proc, because BYOND unwinds the C stack when a proc
sleeps. That same test keeps the two lookalikes off the rows - an inner frame of
the same wake-up has the root open above it, and dmeow handing a half-run frame
back always sits inside the JIT zone it bailed from.

One row per proc path, not per sleeping task: BYOND allocates a fresh execution
context on every suspend, so nothing the recorder can see identifies a task
across naps, and Tracy costs 64 KiB per row.

The honest limit: a chain's **first** segment is a fresh call, not a resume, so
it stays on `Main`. Only the wake-ups after each sleep land on the fiber row.

Checked live on 2026-09-18 against the 73.7 MB Oculis capture: with `--fibers`
on, `tracy-capture` still loads it clean at 6858 frames and 22,584,068 zones,
the same counts as without it. That matters because one row end Tracy never saw
a start for fails the whole load rather than one row.

The v2 reader, for the C byond-tracy's format, was removed on 2026-09-17. It had
never streamed an event since the `Wire`/`Lookup` refactor - no v2 capture exists
here to test it with. `git log` on this crate has it if it is ever wanted again;
`profiling/byond_tracy_architecture.md` still describes the format itself.

The v3 reader has been checked against Tracy 0.14 itself: a capture from a live
DreamDaemon replays with every zone named, and the per-proc call counts Tracy
reports match what the DM source calls.

The per-thread split was checked the same way, replaying
`tests/fixtures/capture.utracy`: `tracy-csvexport -u` has a `thread` column, and
the compile zones come back on a different thread from `server_tick`, with the
durations the fixture wrote. It prints Tracy's own numeric thread index rather
than the name, so the name itself is covered by `thread_name` in `src/v3.rs`'s
tests and by looking at the GUI.

Checking a replay without a human looking at it, which is how the above was
done:

```bash
rtracy capture.utracy -p 8086 &
tracy-capture -o out.tracy -a 127.0.0.1 -p 8086 -f -s 10
tracy-csvexport out.tracy     # every zone name, with its call count
```

`-s` matters: Tracy only asks for zone names once it has parsed the zones, so a
client that hangs up immediately leaves every name reading `???`.

# Usage
Just run rtracy with .utracy file as arg and connect using capture or tracy

Server support multiple connection at the same time

Optional arguments
| Arg | Info |
| --- | ------------- |
| -p port | Port on wich server will be run  |
| -s skip | Skip desired amount of frames from snapshot begin |
| -l limit | Limit desired amount of frames to be streamed |
| -r dir | Checkout the capture's `.dm` paths are relative to |
| --fibers | Put each sleeping proc's wake-ups on a row of its own |

For example if you want to stream 30 minutes of data after 10 minutes from start (assuming you snapshot written at 10 frames per second) run ./rtracy you_file.utracy -s 6000 -l 18000

# Why
RTracy created to resolve two main problems of @AffectedArc07 ParaTracyReplay script (https://github.com/AffectedArc07/ParaTracyReplay): 
1. Query handling while loading, wich allow you to stop load snapshot at any time without getting ??? on all callsights
2. Partial file streaming wich allow to open 100GB snapshots without 128GB of ram

Also this server slightly faster

# Contributing
Please do
