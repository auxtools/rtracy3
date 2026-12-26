# `.utracy` v3

The capture file
[byond-tracy](https://github.com/auxtools/byond-runtime/blob/main/crates/byond-tracy/README.md)
writes, on BYOND 516.1659 to 516.1687, Windows and
Linux. rtracy replays it into Tracy. v3 shares only its magic with v2, the C
byond-tracy's format. Everything after the magic is different.

This file is the contract. rtracy's reader (`src/v3.rs`) implements it from
scratch, so any change here needs a matching change there and in byond-tracy's
writer (`crates/byond-tracy` in
[auxtools/byond-runtime](https://github.com/auxtools/byond-runtime)).

**v3 is released**, so every capture written to it has to keep opening. Two
kinds of change stay in v3: a new header field after the last one (a reader
skips what `header_len` says it does not know), and a new record tag (an older
reader loses the rest of each chunk holding one, see "Records"). Anything that
changes the meaning or layout of an existing field or record is a v4.

Every integer and float is little-endian at its stated width. Nothing is padded.

## Layout

```text
header
chunk*
```

A crash can leave a partly written chunk at the end. A reader stops at the
first chunk it cannot read in full or cannot decompress. It keeps every record
before that chunk and reports how many it kept. Nothing points back into the
file, so the writer never needs to hold anything in memory for the whole
capture.

A capture started with a split size is written as `x.utracy.001`, `.002`, ...
Those parts are this same byte stream cut at a size limit, wherever it lands,
including inside a chunk. Joined in order they are a normal file, and nothing in
the format changes.

## Header

| Field | Type | Meaning |
|---|---|---|
| magic | `[u8; 8]` | `utracydm` |
| version | `u32` | `3` |
| header_len | `u32` | Bytes from the start of the file to the first chunk, magic included. A reader skips any fields past the ones it knows |
| ns_per_tsc | `f64` | Nanoseconds per clock tick. Calibrated when the capture starts on the TSC, exactly `1.0` on the OS clock |
| resolution_ns | `u64` | Smallest gap between two back-to-back clock reads. At least 1 |
| epoch_unix_ns | `u64` | Wall clock when `epoch_tsc` was read, nanoseconds since the Unix epoch |
| epoch_tsc | `u64` | The TSC at `epoch_unix_ns`. Events can carry an earlier TSC than this |
| byond_version | `u32` | e.g. `516` |
| byond_build | `u32` | e.g. `1687` |
| platform | `u8` | `0` Windows, `1` Linux |
| dmeow_linked | `u8` | `1` when the profiler is linked into dmeow, so JIT zones can exist |
| profiler_version_len | `u16` | |
| profiler_version | bytes | UTF-8, the `byond-tracy` crate version |
| dmeow_commit_len | `u16` | |
| dmeow_commit | bytes | UTF-8, the commit the dmeow it is linked into was built from, the same string dmeow logs as `git_commit` when it starts. Empty when `dmeow_linked` is `0` |
| dmeow_built_at | `u64` | When that dmeow was built, unix seconds. `0` when `dmeow_linked` is `0` |
| chunk_totals | `u8` | `1` when every chunk carries a totals table after its records (see "Chunks") |

Captures from older writers end the header at `profiler_version`, or after
`dmeow_built_at`. A reader takes each later field only when `header_len` leaves
room for it. A capture with no `chunk_totals` field has the older chunk framing.

Every timestamp in the file is a raw reading of one clock, the same for every
record: the TSC by default, or the OS monotonic clock in nanoseconds when
`BYOND_TRACY_CLOCK=os` is set (see
[byond-tracy's README](https://github.com/auxtools/byond-runtime/blob/main/crates/byond-tracy/README.md#recording)). The field names say
TSC either way. A timestamp's wall-clock time is
`epoch_unix_ns + (ts - epoch_tsc) * ns_per_tsc`, done in signed arithmetic.

## Chunks

| Field | Type |
|---|---|
| compressed_len | `u32` |
| raw_len | `u32` |
| totals_len | `u32` |
| totals_raw_len | `u32` |
| frame | `compressed_len` bytes: one zstd frame with its content checksum and content size set |
| totals | `totals_len` bytes: a zstd frame like `frame`, decompressing to `totals_raw_len` bytes. Absent, with both lengths `0`, when no zone closed in the chunk |

Without `chunk_totals` in the header, a chunk is only `compressed_len`,
`raw_len` and `frame`.

The frame decompresses to exactly `raw_len` bytes of records. Each frame stands
alone, with no dictionary or state shared across chunks. A record never spans
two chunks. The writer aims for about 1 MiB of records per chunk, at zstd
level 3.

A chunk counts only when all of it is there, totals included.

### Totals table

The totals let a reader add up time per location without decompressing a
single record: rtracy's ranking at startup, and offline per-proc weighting scripts.
It is one row per `(loc_id, kind)` that had a zone close in this chunk, sorted
by `kind` and then `loc_id`:

| Field | Type | Meaning |
|---|---|---|
| loc_id | `u32` | As in ZoneBegin |
| kind | `u8` | As in ZoneBegin |
| incl | `u64` | Clock ticks from each zone's begin to its close, added up |
| self | `u64` | The same, minus the time of the zones nested directly inside each one, of any kind. Never below zero per zone |
| zones | `u32` | How many zones closed |

A zone belongs to the chunk holding the record that closes it. That record is
one of three:

- its own ZoneEnd, a reason `4` cut included
- a Gap on its thread, which closes it at `ts_start`
- EndOfCapture, for a zone still open on any thread, which closes it at its
  `ts`

Each close is `end - begin`, at zero if that would be negative. A zone's time
is added to its parent's nested time when it closes, a Gap's closes included.
Gap zones are a reader's own and have no row.

A file cut short loses the zones whose close was in the lost chunk. A chunk
whose records are corrupt but whose table reads still counts for a reader of
the tables, where a replay stops at it.

## Records

Each record is a `u8` tag followed by that tag's fields.

| Tag | Record | Fields |
|---|---|---|
| `1` | ProcCatalog | `u32 proc_id`, `u16 path_len`, path bytes, `u16 file_len`, file bytes, `u32 line` |
| `2` | ZoneBegin | `ts ts`, `u32 loc_id`, `u8 kind` |
| `3` | ZoneEnd | `ts ts`, `u8 reason` |
| `4` | FrameMark | `ts ts` |
| `5` | Gap | `ts ts_start`, `ts ts_end`, `u64 dropped`, `u64 frames_dropped` |
| `6` | EndOfCapture | `ts ts`, `u64 total_dropped`, `u8 stop_reason` |
| `7` | ThreadContext | `u32 thread_id` |
| `8` | ThreadName | `u32 thread_id`, `u16 name_len`, name bytes |
| `9` | Message | `ts ts`, `u8 severity`, `u16 text_len`, text bytes |
| `10` | PlotConfig | `u16 plot_id`, `u8 format`, `u8 flags`, `u32 color`, `u16 name_len`, name bytes |
| `11` | PlotSample | `ts ts`, `u16 plot_id`, `f64 value` |
| `12` | SectionSetup | `u16 category`, `u16 name_len`, name bytes |
| `13` | SectionEnter | `ts ts`, `u32 section_id`, `u16 category`, `u16 text_len`, text bytes |
| `14` | SectionLeave | `ts ts`, `u32 section_id` |
| `15` | ExternalName | `u32 id`, `u16 library_len`, library bytes, `u16 function_len`, function bytes |

`ts` is not a fixed width. See "Timestamps" below.

A reader that meets an unknown tag cannot find where the next record starts. It
treats the rest of that chunk as unreadable. So a reader older than a tag loses
the rest of every chunk that holds one: a capture with `call_ext` zones needs a
reader that knows ExternalName (rtracy does).

### Timestamps

A `ts` field is the difference between the timestamp it stands for and the last
timestamp written **in the same chunk**, as a zigzag varint. The encoding is
the one the `vint64` crate implements: the number of trailing zero bits in the
first byte gives the total length, 1 to 9 bytes, and the value is zigzagged so
a small step backwards costs one byte just like a small step forwards. A
reader rejects a value written longer than it needs to be, and treats that the
same way it treats a record it cannot read.

Four rules, and any record type added later follows all four:

- **The running value starts at zero in every chunk.** So a chunk's first
  timestamp is the whole clock reading (the 9-byte form, on the TSC), and a chunk
  can be read with nothing before it. That is what keeps a capture readable up
  to its last whole chunk after a crash, and what lets a reader resume at any
  chunk boundary.
- **The arithmetic wraps, in both directions.** Encoding is
  `ts.wrapping_sub(last) as i64` and decoding is `last.wrapping_add(delta as
  u64)`. A backwards step is normal rather than corruption: the writer sorts
  each drain pass by thread, so a switch from BYOND's thread to a compile
  worker can step back by up to one drain interval.
- **Each field updates the running value as it is written.** A record with two
  of them (Gap) writes `ts_start` against whatever came before, then `ts_end`
  against `ts_start`.
- **A record with no timestamp leaves the running value alone.** ProcCatalog,
  ThreadContext, ThreadName, PlotConfig, SectionSetup and ExternalName never
  touch it.
  Message does carry one, so it advances the running value like any other
  timestamped record.

This is what the format costs most of its bytes on. Measured on a 156 MB
capture on 2026-09-18, absolute timestamps were 60.1% of the raw, uncompressed
record bytes; the same records with delta timestamps come to 47.1% of that
uncompressed total. Both formats still get zstd-compressed per chunk before
they hit disk, so this percentage is about the timestamp encoding, not file
size.

Confirmed live the same day, two Oculis gradient rounds on the same seed,
recording for the whole round: the
on-disk, zstd-compressed file went from 156.7 MB to 74.5 MB, 47.5%. Neither round dropped an event. The
larger chunk does make the writer fall further behind while one chunk
compresses - the most events ever waiting in the ring went from 12,558 to
16,764 - but that is 1.0% of the 1,677,721 the default 64 MiB ring holds.

### ThreadContext and ThreadName

Every record belongs to a thread. A file starts on thread `1`, BYOND's own
thread, and a ThreadContext record moves the ones after it to another thread
until the next one. The writer emits it once per run of records rather than per
event, so the game thread's hot path pays nothing for it.

ThreadName gives a thread a name, and comes before any of that thread's zones.
Thread `1` has no record: a reader calls it `Main`.

Zones nest per thread. So does everything that depends on a zone being open: a
ZoneEnd closes the innermost zone open *on its own thread*, and a Gap closes
that thread's zones and says nothing about any other's.

A thread other than the game thread only produces events while a capture is
recording, so its first zone always comes after the first FrameMark, and
skipping ticks with `-s` drops its zones the same way it drops the game
thread's.

### ProcCatalog

One record per proc, for the whole proc table, before any other record. On a
large codebase this spans many chunks.

- `path` is the proc's path as BYOND has it: `/datum/foo/proc/name`,
  `/mob/verb/name`, `/datum/foo/name` for an override, and `/proc/name` for a
  global proc. Older writers left out `/proc/` and `/verb/`: `/datum/foo/name`,
  and `/name` for a global proc. Strings are BYOND's own bytes, UTF-8 on 516.
- `file` is empty when the proc's bytecode does not start with a file marker.
- `line` comes from the line marker right after the file marker. That is
  usually the proc's first statement, not its declaration. It is `0xFFFFFFFF`
  when no line marker is there.

### ZoneBegin and ZoneEnd

Zones nest. A ZoneEnd closes the innermost open zone.

`kind`:

| Value | Kind | Where it comes from |
|---|---|---|
| `0` | interpreted | a fresh call running in BYOND's interpreter |
| `1` | resumed | the interpreter picking up a frame that already had a context: a sleep resuming, a `spawn` body, or dmeow handing a half-run frame back. The file does not say which |
| `2` | JIT | a proc running as dmeow's compiled code |
| `3` | engine | BYOND's own work, not a DM proc |
| `4` | compile | dmeow building this proc, rather than running it |
| `5` | external | a `call_ext` into a native library, from DM or from dmeow's compiled code |

For kinds 0 to 2 and kind 4, `loc_id` is a `proc_id` from the catalog. For kind
5 it is an `id` from an ExternalName record (see below), which is never a proc
id. For kind 3 it indexes this table instead:

| `loc_id` | Engine zone |
|---|---|
| `0` | `server_tick` |
| `1` | `send_maps` |
| `2` | `dmeow compile`: the game thread doing build work inside a proc call, which BYOND would never have paid for |
| `3` | `dmeow emit`: bytecode to LLVM IR |
| `4` | `dmeow optimize`: the LLVM pass pipeline |
| `5` | `dmeow codegen`: instruction selection and installing the code |
| `6` | `map client send` |
| `7` | `map atom changes` |
| `8` | `map mob changes` |
| `9` | `map turfmap updates` |
| `10` | `map animations` |
| `11` | `map worker dispatch and wait` |
| `12` | `erase_ref`: the cleanup for one hard-deleted object |
| `13` | `erase_image_ref`: inside `erase_ref`, for a turf or area, the look through every image |
| `14` | `scan_mem`: the walk over globals, variables and lists. Inside `erase_ref`, or alone on a map resize |
| `15` | `rebalance_strings`: BYOND rebuilding its string tree balanced, inside whatever string lookup tripped it |
| `16` | `replay tick`: the replay recorder's whole per-tick work. A sibling just before `send_maps` inside `server_tick`, not a child of it |
| `17` | `replay atoms`: inside `replay tick`, the walk over every obj and mob |
| `18` | `replay turfs`: inside `replay tick`, reading the map cells the turf hooks noted (every cell on the first tick and after a resize). A capture from a recorder before the turf hooks timed every cell each tick |
| `19` | `replay vis_contents`: inside `replay tick` |
| `20` | `replay clients`: inside `replay tick`, every connected client's view, screen and images |
| `21` | `replay animations`: inside `replay tick` |
| `22` | `turf_slot_gc`: BYOND freeing unused turf slots (Linux only) |
| `23` | `pathfind_step_dir`: BYOND's built-in pathfinder (`step_to`, `get_step_to`, `get_steps_to`, `walk_to`; Linux only) |
| `24` | `pathfind setup`: inside `pathfind_step_dir`, `byond-speedups`'s fast-path gate, coord resolution, and view-box setup |
| `25` | `pathfind tile check`: inside `pathfind_step_dir`, BYOND's single-turf passability check per unique tile |
| `26` | `pathfind pixel scan`: inside `pathfind_step_dir`, the turf contents scan checking for pixel-mover obstacles |
| `27` | `pathfind fallback`: inside `pathfind_step_dir`, stock BYOND fallback when the fast path bails out |
| `28` | `json_encode`: BYOND's `json_encode()` builtin (outermost call only on Linux, top-level entry on Windows) |
| `29` | `json_decode`: BYOND's `json_decode()` builtin (outermost call only on Linux, top-level entry on Windows) |
| `30` | `map changes consume`: inside `send_maps`, initial map-change housekeeping (`map_changes_consume`; Linux 516.1687) |
| `31` | `map deleted images`: inside `send_maps`, per-client deleted-image flush (Linux 516.1687) |
| `32` | `map hud update`: inside `send_maps`, per-client HUD update pass (Linux 516.1687) |
| `33` | `map statpanel`: inside `send_maps`, per-client statpanel update (Linux 516.1687) |
| `34` | `map client prep`: inside `send_maps`, per-client eye/view preparation before worker dispatch (Linux 516.1687) |
| `35` | `map worker callbacks`: inside `send_maps`, main-thread `DungThreadManager::ProcessCallbacks` drain after worker dispatch (Linux 516.1687) |
| `36` | `map update chunks`: inside `map client send`, chunk bookkeeping (Linux 516.1687) |
| `37` | `map changed turfs`: inside `map client send`, sending changed turfs (Linux 516.1687) |
| `38` | `map turf chunk info`: inside `map client send`, sending turf chunk descriptors (Linux 516.1687) |
| `39` | `map vis check`: inside `map client send`, clearing seen flags and scanning HUD/image/screen `vis_contents` and queued atoms (Linux 516.1687) |
| `40` | `map turf loop`: inside `map client send`, scanning turfs in view, tracking movables, and checking unseen nodes (Linux 516.1687) |

Locations 2 through 5 come from a dmeow built with the `tracy` feature. Locations
3 through 5 nest inside a compile zone (kind 4) on a compile worker's thread, or
inside `dmeow compile` when the game thread builds a proc itself. Locations 0, 1,
and 6 through 15 also work with the standalone profiler. Map phase locations
6 through 11 are enabled only on Linux 516.1687. Hard-delete locations 12
through 14 are optional on every build; 13 only exists on 516.1687 to 1689.
Location 15 is optional and Linux only.
Locations 16 through 21 come from the replay recorder, a separate
library that finds byond-tracy's `byond_tracy_replay_begin` and
`byond_tracy_replay_end` exports at `start`. They appear in any byond-tracy
that has those exports and are absent if no recorder is recording. The
recorder's per-call hooks (frees, `flick`, `animate()`) get no zone, so their
cost stays in the self time of the proc that made the call.
Their additions leave the v3 record layout and existing location IDs unchanged.

`reason`:

| Value | Reason |
|---|---|
| `0` | normal return |
| `1` | a DM runtime error unwound through the zone |
| `2` | a compiled body asked for a whole-proc restart; the interpreter then runs the proc again as a sibling zone |
| `3` | a compiled body handed its frame to the interpreter; the resumed zone nested inside is the rest of the call |
| `4` | cut: the capture stopped while the zone was open |

### FrameMark

The start of one `server_tick`. It comes right before that tick's `server_tick`
engine zone.

### Gap

Whatever the thread it belongs to hands its events to filled up, so its events
were thrown away between `ts_start` and `ts_end`. For the game thread that is
the ring to the writer; for any other it is the shared buffer.

- Every zone that thread still had open at `ts_start` is over. Its ZoneEnd may
  have been dropped, so a reader closes that thread's open zones at `ts_start`.
  No other thread is affected.
- `dropped` counts lost ZoneBegin and ZoneEnd records.
- `frames_dropped` counts lost FrameMarks. Add it to the frame count to keep
  tick numbers true. Only the game thread ever loses one.
- Recording resumes only with no zone open on that thread: a tick for the game
  thread, between builds for a compile worker. So no ZoneEnd after a Gap
  belongs to a zone that began before it. The game thread's next FrameMark
  follows its Gap directly.

A Gap can also be the last thing before EndOfCapture: the capture stopped while
still dropping. Then `ts_end` is the stop time and no FrameMark follows.

### Message

A log line pinned to the timeline, for something worth saying that is not a
zone: dmeow refusing to compile a proc, demoting one it already compiled, a
compiled proc handing its frame back and why, or a proc the auto-tier never
tried to compile.

The text rides inline rather than through a string table. The proc catalog is
written before anything else, and a message arrives mid-capture saying something
nobody knew in advance.

It belongs to the current ThreadContext like every other record, and it updates
the running timestamp like every other record that carries one.

`severity` mirrors Tracy's own levels: `0` trace, `1` debug, `2` info, `3`
warning, `4` error, `5` fatal. A reader clamps anything higher into range. The
file carries no color; a reader picks one from the severity, the way it already
picks zone colors from kinds.

A writer that has to throw messages away says so in a Warning message of its
own, so a thinned-out log does not read as a quiet session.

### PlotConfig and PlotSample

A plot is a number graphed under the timeline: `world.tick_usage`, active
turfs, whatever a caller wants to watch over a round. `plot_id` is small and
local to the file; PlotConfig is what gives it its name.

- `format` is how Tracy labels the y axis: `0` plain number, `1` memory, `2`
  percentage.
- `flags` bit 0 draws the plot as steps rather than a line, bit 1 fills under
  it.
- `color` is `0xRRGGBB`, `0` letting Tracy pick.

Four rules:

1. A plot's PlotConfig comes before its first sample, in every capture. A
   capture that starts after the plot already exists writes the config again.
2. **Samples for one plot are in increasing timestamp order.** Tracy appends
   them without sorting, so an out-of-order sample draws a garbage line. That
   means one producer per plot.
3. A non-finite value is never written. Tracy drops those silently, so a
   written one is a dead sample costing 12 bytes.
4. A sample belongs to the current ThreadContext like every other timestamped
   record, and advances the running timestamp.

### SectionSetup, SectionEnter and SectionLeave

A section is a named band drawn above the zones, saying what was going on
rather than what was running: which A/B window was live, which subsystem was
firing. A category is one row of bands, and SectionSetup names it.

- A section id is unique among the sections open at the same time.
- **Every Leave has its Enter earlier in the same capture.** A reader that did
  not see the Enter must not send the Leave on to Tracy: an unmatched Leave is
  filed as pending and waits for an Enter with that id, so a stray one silently
  steals the next band that reuses the number rather than failing loudly.
- Sections left open when a capture stops stay open in the file. The reader
  closes them.
- The recorder's API is a switch - entering a band in a category ends that
  category's live band - so bands in one category never nest. Different
  categories overlap freely.

### ExternalName

Names the `id` that kind-5 zones carry as `loc_id`. A zone is the call into the
library function, nested in the proc that made it, and its name is `function`.
`library` is the library string as written in DM, and a reader shows it as the
zone's file. Both are raw bytes, since a DM string is not necessarily UTF-8.

- An id's ExternalName comes before the first ZoneBegin that uses it, in every
  capture. A capture that starts after the name exists writes it again.
- Id `0` means the writer could not name the call: a handle made before the
  profiler loaded, or a library function that never resolved on Linux. Its
  record has an empty library and the function `call_ext`.
- `function` is the whole string, prefixes included (`byond:name`, `@name`).
- Windows opens the zone around BYOND's one resolve-and-invoke function, so it
  includes looking the function up. Linux opens it around the invoke half only.

### EndOfCapture

The last record of a capture that stopped cleanly.

`stop_reason`:

| Value | Reason |
|---|---|
| `0` | `byond_tracy_stop` was called |
| `1` | the world shut down |

Before it, the writer cuts every zone the game thread still has open, with
ZoneEnd reason `4`. It skips that when a Gap came right before, since the Gap
already closed them.

It does not cut any other thread's zones: reading another thread's depth while
that thread is mid-build is a race, and a reader closes what is left open at
EndOfCapture anyway. Such a zone was cut too, so a reader shows it the same way
it shows a reason `4` end.

A file with no EndOfCapture ended some other way: DreamDaemon crashed, or a
write failed. A write failure stops recording and leaves whatever reached the
disk.
