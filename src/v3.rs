//! Reads `.utracy` v3, the format byond-tracy writes.
//!
//! `docs/utracy_v3.md` is the contract. This reader
//! was written from it rather than from the writer, so a bug on one side cannot
//! hide behind a matching bug on the other.
//!
//! v3 is a header plus a run of independent zstd chunks. Nothing points back
//! into the file, so a capture cut short by a crash still reads up to its last
//! whole chunk.

use std::{
	collections::{HashMap, HashSet, VecDeque},
	hash::{DefaultHasher, Hash, Hasher},
	io::{self, BufReader, Read, Seek, SeekFrom},
	path::{Path, PathBuf},
	sync::mpsc::{self, Receiver},
	thread,
};

use rustc_hash::FxHashMap;

use crate::{
	parts::Parts,
	structs::{NetworkHeader, SourceLocation},
};

pub const VERSION: u32 = 3;
pub const MAGIC: &[u8; 8] = b"utracydm";

const TAG_PROC_CATALOG: u8 = 1;
const TAG_ZONE_BEGIN: u8 = 2;
const TAG_ZONE_END: u8 = 3;
const TAG_FRAME_MARK: u8 = 4;
const TAG_GAP: u8 = 5;
const TAG_END_OF_CAPTURE: u8 = 6;
const TAG_THREAD_CONTEXT: u8 = 7;
const TAG_THREAD_NAME: u8 = 8;
const TAG_MESSAGE: u8 = 9;
const TAG_PLOT_CONFIG: u8 = 10;
const TAG_PLOT_SAMPLE: u8 = 11;
const TAG_SECTION_SETUP: u8 = 12;
const TAG_SECTION_ENTER: u8 = 13;
const TAG_SECTION_LEAVE: u8 = 14;
const TAG_EXTERNAL_NAME: u8 = 15;

const REASON_RUNTIME_ERROR: u8 = 1;
const REASON_RESTARTED: u8 = 2;
const REASON_DEOPTED: u8 = 3;
const REASON_CUT: u8 = 4;
const KIND_ENGINE: u8 = 3;
const KIND_COMPILE: u8 = 4;
const KIND_EXTERNAL: u8 = 5;
const NO_LINE: u32 = u32::MAX;
/// Bits in a PlotConfig record's `flags`.
const PLOT_STEPS: u8 = 1;
const PLOT_FILL: u8 = 2;

/// BYOND's own thread, which the file belongs to until a ThreadContext record
/// says otherwise.
pub const GAME_THREAD: u32 = 1;
const GAME_THREAD_NAME: &str = "Main";

/// Tag bits on a location id, so proc zones, engine zones and gap zones share
/// one number space without a table big enough to hold all three.
const TAG_BITS: u32 = 3;
const TAG_MASK: u64 = (1 << TAG_BITS) - 1;
const TAG_ENGINE: u64 = 3;
const TAG_GAP_ZONE: u64 = 4;
const TAG_COMPILE: u64 = 5;
/// Stands in for the locations [`Capture::share_cheapest_locations`] left out,
/// and for every capture gap. Its payload is the tag those zones would have
/// carried, so each kind keeps its own stand-in, color and Statistics row.
const TAG_SHARED: u64 = 6;
/// A `call_ext`. Its name comes from an ExternalName record, not the catalog.
const TAG_EXTERNAL: u64 = 7;

/// How many locations get a static Tracy source location. Tracy 0.14 and 0.15
/// keep a zone's source location in 16 bits and hands out 32,765 static ones.
/// One more and tracy-capture stops with "Too many source locations", while the
/// GUI crashes. The slack is for the stand-ins.
pub const LOCATION_BUDGET: usize = 32_000;

/// How many more get an allocated one, which Tracy counts in a separate list of
/// the same size. An allocated location costs a payload message before each of
/// its zones, so the ones that matter most keep the static kind.
pub const PAYLOAD_BUDGET: usize = 32_000;

/// Where a location's zones go when the capture holds more locations than
/// [`LOCATION_BUDGET`]. A location with no entry keeps a static one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Placement {
	Allocated,
	StandIn,
}

/// The id a zone is sent under when its location has none of its own: one per
/// tag, named by [`SHARED_NAMES`].
fn stand_in(location: u64) -> u64 {
	((location & TAG_MASK) << TAG_BITS) | TAG_SHARED
}

/// What each tag's stand-in is called, in tag order.
const SHARED_NAMES: [&str; 8] = [
	"other procs",
	"other procs [resumed]",
	"other procs [jit]",
	"other engine zones",
	"capture gaps",
	"other procs [building]",
	// the stand-in tag itself, which is never stood in for. It keeps the table
	// indexable by tag.
	"other locations",
	"other call_ext zones",
];

const COLOR_INTERPRETED: [u8; 3] = [0xAF, 0x44, 0x44];
const COLOR_RESUMED: [u8; 3] = [0x44, 0x44, 0xAF];
const COLOR_JIT: [u8; 3] = [0x44, 0xAF, 0xAF];
const COLOR_ENGINE: [u8; 3] = [0x44, 0xAF, 0x44];
const COLOR_GAP: [u8; 3] = [0x66, 0x66, 0x66];
/// Recolored as the zone closes: the compiled body ran part way and handed the
/// rest of the frame to the interpreter.
const COLOR_DEOPTED: [u8; 3] = [0xFF, 0x88, 0x00];
/// Recolored as the zone closes: a DM runtime error unwound through it.
const COLOR_ERROR: [u8; 3] = [0xFF, 0x22, 0x22];
/// Recolored as the zone closes: the capture stopped while it was still open,
/// so its right-hand edge is the stop, not a return. Every clean capture ends
/// with a few of these, and uncolored they would read as procs that finished.
const COLOR_CUT: [u8; 3] = [0x70, 0x70, 0x70];
/// dmeow building a proc rather than running one.
const COLOR_COMPILE: [u8; 3] = [0x88, 0x44, 0xAF];
/// A call into a native library.
const COLOR_EXTERNAL: [u8; 3] = [0xAF, 0xAF, 0x44];

/// What a zone is drawn in until something recolors it.
fn tag_color(tag: u64) -> [u8; 3] {
	match tag {
		0 => COLOR_INTERPRETED,
		1 => COLOR_RESUMED,
		TAG_ENGINE => COLOR_ENGINE,
		TAG_GAP_ZONE => COLOR_GAP,
		TAG_COMPILE => COLOR_COMPILE,
		TAG_EXTERNAL => COLOR_EXTERNAL,
		_ => COLOR_JIT,
	}
}

/// Appended to a proc's name so the timeline and the Statistics window say what
/// a zone is without anyone having to remember what its color means. Kind 0 is
/// a plain interpreted call and reads fine unlabelled; engine zones are already
/// named for what they are.
fn kind_suffix(tag: u64) -> Option<&'static str> {
	Some(match tag {
		1 => " [resumed]",
		2 => " [jit]",
		TAG_COMPILE => " [building]",
		_ => return None,
	})
}

/// Appended when a zone ended some way other than returning. Reason 2 gets a
/// label but no recolor - a restart is not a failure, just worth spotting.
fn reason_suffix(reason: u8) -> Option<&'static str> {
	Some(match reason {
		REASON_RUNTIME_ERROR => " [error]",
		REASON_RESTARTED => " [restart]",
		REASON_DEOPTED => " [deopt]",
		REASON_CUT => " [cut]",
		_ => return None,
	})
}

/// The location a proc's plain interpreted calls have, for any zone of that
/// proc. Other zones keep theirs.
fn bare_location(location: u64) -> u64 {
	match kind_suffix(location & TAG_MASK) {
		Some(_) => location & !TAG_MASK,
		None => location,
	}
}

fn recolor(reason: u8) -> Option<[u8; 3]> {
	Some(match reason {
		REASON_RUNTIME_ERROR => COLOR_ERROR,
		REASON_DEOPTED => COLOR_DEOPTED,
		REASON_CUT => COLOR_CUT,
		_ => return None,
	})
}

/// One per severity, trace through fatal, since the file carries no color of
/// its own. Tracy's message log shows the text in whatever it is sent.
const MESSAGE_COLORS: [[u8; 3]; 6] = [
	[0x88, 0x88, 0x88],
	[0x99, 0x99, 0x99],
	[0xEE, 0xEE, 0xEE],
	[0xFF, 0xBB, 0x33],
	[0xFF, 0x44, 0x44],
	[0xFF, 0x00, 0x00],
];

const ENGINE_NAMES: [&str; 41] = [
	"server_tick",
	"send_maps",
	"dmeow compile",
	"dmeow emit",
	"dmeow optimize",
	"dmeow codegen",
	"map client send",
	"map atom changes",
	"map mob changes",
	"map turfmap updates",
	"map animations",
	"map worker dispatch and wait",
	"erase_ref",
	"erase_image_ref",
	"scan_mem",
	"rebalance_strings",
	"replay tick",
	"replay atoms",
	"replay turfs",
	"replay vis_contents",
	"replay clients",
	"replay animations",
	"turf_slot_gc",
	"pathfind_step_dir",
	"pathfind setup",
	"pathfind tile check",
	"pathfind pixel scan",
	"pathfind fallback",
	"json_encode",
	"json_decode",
	"map changes consume",
	"map deleted images",
	"map hud update",
	"map statpanel",
	"map client prep",
	"map worker callbacks",
	"map update chunks",
	"map changed turfs",
	"map turf chunk info",
	"map vis check",
	"map turf loop",
];
/// Stands in for an engine zone from a writer newer than this reader.
const ENGINE_UNKNOWN: &str = "engine";

pub struct Header {
	pub ns_per_tsc: f64,
	pub resolution_ns: u64,
	pub epoch_unix_ns: u64,
	pub epoch_tsc: u64,
	pub byond_version: u32,
	pub byond_build: u32,
	pub platform: u8,
	pub dmeow_linked: bool,
	pub profiler_version: String,
	/// Empty when dmeow is not linked in, or the capture predates the field.
	pub dmeow_commit: String,
	/// Unix seconds, 0 in the same cases.
	pub dmeow_built_at: u64,
	/// Every chunk carries a table of per-location totals after its records.
	/// False for captures from older writers.
	pub chunk_totals: bool,
	pub header_len: u64,
}

impl Header {
	/// e.g. `dmeow 95a07d2091a8+dirty built 2026-10-22 14:58 UTC`, or `None`
	/// when the capture does not say.
	pub fn dmeow_build(&self) -> Option<String> {
		if self.dmeow_commit.is_empty() {
			return None;
		}
		Some(format!(
			"dmeow {} built {}",
			self.dmeow_commit,
			utc_minute(self.dmeow_built_at)
		))
	}
}

/// `YYYY-MM-DD HH:MM UTC`. Howard Hinnant's `civil_from_days`, since one
/// timestamp is not worth a date crate.
fn utc_minute(unix_secs: u64) -> String {
	let days = (unix_secs / 86_400) as i64 + 719_468;
	let era = days.div_euclid(146_097);
	let day_of_era = days - era * 146_097;
	let year_of_era =
		(day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
	let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
	let shifted_month = (5 * day_of_year + 2) / 153;
	let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
	let month = if shifted_month < 10 {
		shifted_month + 3
	} else {
		shifted_month - 9
	};
	let year = year_of_era + era * 400 + i64::from(month <= 2);
	let minute_of_day = unix_secs % 86_400 / 60;
	format!(
		"{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
		minute_of_day / 60,
		minute_of_day % 60
	)
}

#[derive(Debug, PartialEq)]
pub enum Record {
	Catalog {
		proc_id: u32,
		path: String,
		file: String,
		line: u32,
	},
	Begin {
		ts: u64,
		loc_id: u32,
		kind: u8,
	},
	End {
		ts: u64,
		reason: u8,
	},
	FrameMark {
		ts: u64,
	},
	Gap {
		ts_start: u64,
		ts_end: u64,
		dropped: u64,
		frames_dropped: u64,
	},
	EndOfCapture {
		ts: u64,
	},
	ThreadContext {
		thread_id: u32,
	},
	ThreadName {
		thread_id: u32,
		name: String,
	},
	Message {
		ts: u64,
		severity: u8,
		text: String,
	},
	PlotConfig {
		plot_id: u16,
		format: u8,
		flags: u8,
		color: u32,
		name: String,
	},
	PlotSample {
		ts: u64,
		plot_id: u16,
		value: f64,
	},
	SectionSetup {
		category: u16,
		name: String,
	},
	SectionEnter {
		ts: u64,
		section_id: u32,
		category: u16,
		text: String,
	},
	SectionLeave {
		ts: u64,
		section_id: u32,
	},
	ExternalName {
		id: u32,
		library: String,
		function: String,
	},
}

impl Record {
	fn ts(&self) -> Option<u64> {
		match *self {
			Record::Catalog { .. }
			| Record::ThreadContext { .. }
			| Record::ThreadName { .. }
			| Record::PlotConfig { .. }
			| Record::SectionSetup { .. }
			| Record::ExternalName { .. } => None,
			Record::Begin { ts, .. }
			| Record::End { ts, .. }
			| Record::FrameMark { ts }
			| Record::Message { ts, .. }
			| Record::PlotSample { ts, .. }
			| Record::SectionEnter { ts, .. }
			| Record::SectionLeave { ts, .. }
			| Record::EndOfCapture { ts } => Some(ts),
			Record::Gap { ts_end, .. } => Some(ts_end),
		}
	}

	/// Where the record's own span begins. A gap is the only one whose start
	/// and end differ.
	fn start_ts(&self) -> Option<u64> {
		match *self {
			Record::Gap { ts_start, .. } => Some(ts_start),
			ref other => other.ts(),
		}
	}
}

/// One message for Tracy. A [`Replay`] hands these out already expanded, so the
/// server never has to know what a gap is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Out {
	/// `alloc` is a location Tracy gets as a payload sent ahead of the zone
	/// rather than as a source location it asks about.
	Begin {
		ts: u64,
		location: u64,
		alloc: bool,
	},
	End {
		ts: u64,
	},
	/// Recolors the innermost open zone.
	Color {
		rgb: [u8; 3],
	},
	/// Renames the innermost open zone. Ahead of an [`Out::End`] it puts the
	/// end reason on the timeline rather than only in the color. Right after
	/// an [`Out::Begin`] on a stand-in location, with reason 0, it gives the
	/// zone the name the stand-in could not. The server resolves the text with
	/// [`Replay::zone_label`].
	Name {
		location: u64,
		reason: u8,
	},
	FrameMark {
		ts: u64,
	},
	/// A log line for the message log, pinned to the current thread. Its
	/// timestamp goes to Tracy whole rather than as a delta, so it leaves the
	/// zones around it alone.
	Message {
		ts: u64,
		pointer: u64,
		rgb: [u8; 3],
		severity: u8,
	},
	/// The zones after this belong to thread `id`. Frame marks do not: Tracy
	/// reads their timestamp whole rather than against a thread's last one.
	Thread {
		id: u32,
	},
	/// How one plot is drawn. `name` is the pointer Tracy asks about with
	/// `ServerQueryPlotName`, so it doubles as the plot's identity.
	PlotConfig {
		name: u64,
		format: u8,
		steps: u8,
		fill: u8,
		color: u32,
	},
	PlotSample {
		ts: u64,
		name: u64,
		value: f64,
	},
	/// What one category of bands is called. `text` is a string pointer the
	/// server sends inline just before the message.
	SectionSetup {
		category: u16,
		text: u64,
	},
	SectionEnter {
		ts: u64,
		id: u32,
		category: u16,
		text: u64,
	},
	SectionLeave {
		ts: u64,
		id: u32,
	},
}

struct Cursor<'a> {
	data: &'a [u8],
	at: usize,
	/// What the next timestamp delta is measured against. It starts at zero in
	/// every chunk, so a chunk reads on its own even if the one before it was
	/// never written.
	last_ts: u64,
}

impl<'a> Cursor<'a> {
	fn take(&mut self, n: usize) -> Option<&'a [u8]> {
		let out = self.data.get(self.at..self.at.checked_add(n)?)?;
		self.at += n;
		Some(out)
	}

	fn u8(&mut self) -> Option<u8> {
		Some(self.take(1)?[0])
	}

	fn u16(&mut self) -> Option<u16> {
		Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
	}

	fn u32(&mut self) -> Option<u32> {
		Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
	}

	fn u64(&mut self) -> Option<u64> {
		Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
	}

	fn f64(&mut self) -> Option<f64> {
		Some(f64::from_le_bytes(self.take(8)?.try_into().ok()?))
	}

	fn string(&mut self) -> Option<String> {
		let len = self.u16()? as usize;
		Some(String::from_utf8_lossy(self.take(len)?).into_owned())
	}

	/// A zigzag varint delta against the last timestamp read. `None` for a
	/// truncated or non-canonical one, which takes the same path as a record
	/// this reader cannot read.
	fn ts(&mut self) -> Option<u64> {
		let mut rest = self.data.get(self.at..)?;
		let before = rest.len();
		let delta = vint64::signed::decode(&mut rest).ok()?;
		self.at += before - rest.len();
		self.last_ts = self.last_ts.wrapping_add(delta as u64);
		Some(self.last_ts)
	}

	fn record(&mut self) -> Option<Record> {
		Some(match self.u8()? {
			TAG_PROC_CATALOG => Record::Catalog {
				proc_id: self.u32()?,
				path: self.string()?,
				file: self.string()?,
				line: self.u32()?,
			},
			TAG_ZONE_BEGIN => Record::Begin {
				ts: self.ts()?,
				loc_id: self.u32()?,
				kind: self.u8()?,
			},
			TAG_ZONE_END => Record::End {
				ts: self.ts()?,
				reason: self.u8()?,
			},
			TAG_FRAME_MARK => Record::FrameMark { ts: self.ts()? },
			TAG_GAP => Record::Gap {
				ts_start: self.ts()?,
				ts_end: self.ts()?,
				dropped: self.u64()?,
				frames_dropped: self.u64()?,
			},
			TAG_END_OF_CAPTURE => {
				let ts = self.ts()?;
				let _total_dropped = self.u64()?;
				let _stop_reason = self.u8()?;
				Record::EndOfCapture { ts }
			}
			TAG_THREAD_CONTEXT => Record::ThreadContext {
				thread_id: self.u32()?,
			},
			TAG_THREAD_NAME => Record::ThreadName {
				thread_id: self.u32()?,
				name: self.string()?,
			},
			TAG_MESSAGE => Record::Message {
				ts: self.ts()?,
				severity: self.u8()?,
				text: self.string()?,
			},
			TAG_PLOT_CONFIG => Record::PlotConfig {
				plot_id: self.u16()?,
				format: self.u8()?,
				flags: self.u8()?,
				color: self.u32()?,
				name: self.string()?,
			},
			TAG_PLOT_SAMPLE => Record::PlotSample {
				ts: self.ts()?,
				plot_id: self.u16()?,
				value: self.f64()?,
			},
			TAG_SECTION_SETUP => Record::SectionSetup {
				category: self.u16()?,
				name: self.string()?,
			},
			TAG_SECTION_ENTER => Record::SectionEnter {
				ts: self.ts()?,
				section_id: self.u32()?,
				category: self.u16()?,
				text: self.string()?,
			},
			TAG_SECTION_LEAVE => Record::SectionLeave {
				ts: self.ts()?,
				section_id: self.u32()?,
			},
			TAG_EXTERNAL_NAME => Record::ExternalName {
				id: self.u32()?,
				library: self.string()?,
				function: self.string()?,
			},
			// records carry no length, so there is no way to find the next one
			_ => return None,
		})
	}
}

/// Takes the whole file's opening bytes, magic included.
pub fn read_header(bytes: &[u8]) -> Result<Header, String> {
	let mut cursor = Cursor {
		data: bytes,
		at: 0,
		last_ts: 0,
	};
	let short = || "utracy header ends early".to_owned();
	if cursor.take(MAGIC.len()).ok_or_else(short)? != MAGIC {
		return Err("not a utracy file".to_owned());
	}
	let version = cursor.u32().ok_or_else(short)?;
	if version != VERSION {
		return Err(format!("expected utracy version {VERSION}, got {version}"));
	}
	let header_len = u64::from(cursor.u32().ok_or_else(short)?);
	let mut header = Header {
		ns_per_tsc: cursor.f64().ok_or_else(short)?,
		resolution_ns: cursor.u64().ok_or_else(short)?,
		epoch_unix_ns: cursor.u64().ok_or_else(short)?,
		epoch_tsc: cursor.u64().ok_or_else(short)?,
		byond_version: cursor.u32().ok_or_else(short)?,
		byond_build: cursor.u32().ok_or_else(short)?,
		platform: cursor.u8().ok_or_else(short)?,
		dmeow_linked: cursor.u8().ok_or_else(short)? != 0,
		profiler_version: cursor.string().ok_or_else(short)?,
		dmeow_commit: String::new(),
		dmeow_built_at: 0,
		chunk_totals: false,
		header_len,
	};
	// older writers stop before these
	if (cursor.at as u64) < header_len {
		header.dmeow_commit = cursor.string().ok_or_else(short)?;
		header.dmeow_built_at = cursor.u64().ok_or_else(short)?;
	}
	if (cursor.at as u64) < header_len {
		header.chunk_totals = cursor.u8().ok_or_else(short)? != 0;
	}
	if header.ns_per_tsc <= 0.0 {
		return Err(format!("nonsense tsc multiplier {}", header.ns_per_tsc));
	}
	if header_len < cursor.at as u64 {
		return Err(format!("header_len {header_len} is inside the header"));
	}
	if header_len > bytes.len() as u64 {
		return Err(format!(
			"header_len {header_len} is past the {} bytes read for it",
			bytes.len()
		));
	}
	Ok(header)
}

/// Walks one file's chunks, handing back a record at a time. It stops at the
/// first chunk it cannot read in full, which is what a capture cut short by a
/// crash looks like.
pub struct ChunkStream {
	/// Chunks arrive already decompressed from a thread that reads ahead, so
	/// the walk never waits on zstd.
	chunks: Receiver<Fetched>,
	raw: Vec<u8>,
	at: usize,
	/// Carried between records of the current chunk, and reset by `fill`.
	last_ts: u64,
	finished: bool,
	/// Where the chunk currently being handed out starts, and how many of its
	/// records have come out. Together they are a resume point.
	pub chunk_start: u64,
	pub index_in_chunk: usize,
	/// Set when the file ended in a way the spec does not call clean.
	pub problem: Option<String>,
}

enum Fetched {
	Chunk {
		start: u64,
		raw: Vec<u8>,
	},
	/// Carries the problem, if the end was not a clean one.
	End(Option<String>),
}

/// How many decompressed chunks the read-ahead thread may hold. Each is about
/// 1 MiB.
const READ_AHEAD: usize = 4;

impl ChunkStream {
	pub fn open(path: &Path, header: &Header, offset: u64) -> io::Result<Self> {
		let mut file = BufReader::new(Parts::open(path)?);
		file.seek(SeekFrom::Start(offset))?;
		let totals = header.chunk_totals;
		let (sender, chunks) = mpsc::sync_channel(READ_AHEAD);
		// The thread ends when a send fails, which is what dropping this stream
		// before the end of the file does.
		thread::spawn(move || {
			let mut start = offset;
			loop {
				let fetched = match read_chunk(&mut file, totals) {
					Ok(Some((raw, size))) => {
						let chunk = Fetched::Chunk { start, raw };
						start += size;
						chunk
					}
					Ok(None) => Fetched::End(None),
					Err(problem) => Fetched::End(Some(problem)),
				};
				let last = matches!(fetched, Fetched::End(_));
				if sender.send(fetched).is_err() || last {
					return;
				}
			}
		});
		Ok(Self {
			chunks,
			raw: Vec::new(),
			at: 0,
			last_ts: 0,
			finished: false,
			chunk_start: offset,
			index_in_chunk: 0,
			problem: None,
		})
	}

	fn stop(&mut self, problem: Option<String>) -> bool {
		self.finished = true;
		self.problem = problem;
		false
	}

	/// `false` once no further chunk can be read, for any reason.
	fn fill(&mut self) -> bool {
		if self.finished {
			return false;
		}
		match self.chunks.recv() {
			Ok(Fetched::Chunk { start, raw }) => {
				self.chunk_start = start;
				self.raw = raw;
				self.at = 0;
				self.last_ts = 0;
				self.index_in_chunk = 0;
				true
			}
			Ok(Fetched::End(problem)) => self.stop(problem),
			Err(_) => self.stop(Some("the chunk reader stopped early".to_owned())),
		}
	}
}

/// The next chunk's records and how many bytes it took in the file. `None` when
/// the file ends where a chunk would start, or inside one: the writer was still
/// mid-chunk when the process died.
///
/// With `totals`, the chunk's table is read past rather than used, but it still
/// has to be all there: [`Capture::share_cheapest_locations`] drops a chunk
/// whose table was cut, so the replay drops it too.
fn read_chunk(file: &mut BufReader<Parts>, totals: bool) -> Result<Option<(Vec<u8>, u64)>, String> {
	let read_failed = |err: io::Error| format!("read failed: {err}");
	let mut lengths = [0u8; 16];
	let framing = if totals { 16 } else { 8 };
	if !read_fully(file, &mut lengths[..framing]).map_err(read_failed)? {
		return Ok(None);
	}
	let len_at = |at: usize| u32::from_le_bytes(lengths[at..at + 4].try_into().unwrap()) as usize;
	let (compressed_len, raw_len, table_len) = (len_at(0), len_at(4), len_at(8));
	let mut compressed = vec![0u8; compressed_len + table_len];
	if !read_fully(file, &mut compressed).map_err(read_failed)? {
		return Ok(None);
	}
	let raw = zstd::bulk::decompress(&compressed[..compressed_len], raw_len)
		.map_err(|err| format!("a chunk would not decompress: {err}"))?;
	Ok(Some((raw, (framing + compressed.len()) as u64)))
}

impl Iterator for ChunkStream {
	type Item = Record;

	fn next(&mut self) -> Option<Record> {
		while self.at >= self.raw.len() {
			if !self.fill() {
				return None;
			}
		}
		let mut cursor = Cursor {
			data: &self.raw,
			at: self.at,
			last_ts: self.last_ts,
		};
		match cursor.record() {
			Some(record) => {
				self.at = cursor.at;
				self.last_ts = cursor.last_ts;
				self.index_in_chunk += 1;
				Some(record)
			}
			None => {
				self.stop(Some(
					"a chunk holds a record this reader cannot read".to_owned(),
				));
				None
			}
		}
	}
}

/// `false` when the file ran out before `buf` was full.
fn read_fully(file: &mut BufReader<Parts>, buf: &mut [u8]) -> io::Result<bool> {
	let mut filled = 0;
	while filled < buf.len() {
		match file.read(&mut buf[filled..])? {
			0 => return Ok(false),
			read => filled += read,
		}
	}
	Ok(true)
}

#[derive(Clone, Copy)]
struct Proc {
	path: u64,
	file: u64,
	line: u32,
}

/// The proc table, the strings Tracy asks for by pointer, and where in the file
/// the first zone lives. Read once and shared by every connection.
pub struct Catalog {
	procs: HashMap<u32, Proc>,
	pub strings: HashMap<u64, String>,
	engine: [u64; ENGINE_NAMES.len() + 1],
	shared: [u64; SHARED_NAMES.len()],
	/// What a `call_ext` zone is called when its ExternalName record never
	/// arrived, e.g. a chunk lost to a crash.
	unnamed_external: u64,
	pub events_chunk_at: u64,
	pub skip_records: usize,
	/// The first event's TSC. Tracy subtracts the welcome message's
	/// `init_begin` from every timestamp it is sent, so anything earlier than
	/// that lands at a negative time, ahead of the two base frames Tracy puts
	/// at zero. Such a zone still arrives and is still counted, but the trace
	/// reads as spanning no time and `tracy-csvexport` lists none of them.
	pub first_ts: u64,
}

/// A string's "pointer" is its hash, so a collision between two different
/// strings would hand Tracy the wrong text. Walk to the next free slot.
fn intern(strings: &mut HashMap<u64, String>, text: &str) -> u64 {
	if text.is_empty() {
		return 0;
	}
	let pointer = free_slot(text, |at| strings.get(&at).is_some_and(|held| held != text));
	strings.insert(pointer, text.to_owned());
	pointer
}

fn free_slot(text: &str, taken: impl Fn(u64) -> bool) -> u64 {
	let mut hasher = DefaultHasher::new();
	text.hash(&mut hasher);
	let mut pointer = hasher.finish().max(1);
	while taken(pointer) {
		pointer += 1;
	}
	pointer
}

impl Catalog {
	/// Reads every ProcCatalog record. The spec puts them before any other
	/// record, so this stops at the first record that is not one.
	pub fn load(path: &Path, header: &Header) -> io::Result<(Self, Option<String>)> {
		let mut stream = ChunkStream::open(path, header, header.header_len)?;
		let mut procs = HashMap::new();
		let mut strings = HashMap::new();
		strings.insert(0, String::new());
		let (mut events_chunk_at, mut skip_records) = (stream.chunk_start, 0);
		// a capture with nothing but a catalog has no event to pin this to
		let mut first_ts = header.epoch_tsc;
		while let Some(record) = stream.next() {
			events_chunk_at = stream.chunk_start;
			let starts_at = record.start_ts();
			let Record::Catalog {
				proc_id,
				path,
				file,
				line,
			} = record
			else {
				// this record belongs to the replay, so a client starts on it
				skip_records = stream.index_in_chunk - 1;
				// A thread record carries no time of its own, so read on until
				// one does rather than falling back to the epoch, which the
				// calibration can take after recording already started. The
				// resume point is already saved, and `replay` opens its own
				// stream, so running this one further costs nothing.
				first_ts = starts_at
					.or_else(|| stream.find_map(|next| next.start_ts()))
					.unwrap_or(first_ts);
				break;
			};
			procs.insert(proc_id, Proc {
				path: intern(&mut strings, &path),
				file: intern(&mut strings, &file),
				// a line of 0 is Tracy's "no line", which is what an absent
				// line marker means here too
				line: if line == NO_LINE { 0 } else { line },
			});
			skip_records = stream.index_in_chunk;
		}
		let mut engine = [0u64; ENGINE_NAMES.len() + 1];
		for (slot, name) in engine
			.iter_mut()
			.zip(ENGINE_NAMES.iter().chain([&ENGINE_UNKNOWN]))
		{
			*slot = intern(&mut strings, name);
		}
		let shared = SHARED_NAMES.map(|name| intern(&mut strings, name));
		let unnamed_external = intern(&mut strings, "call_ext");
		Ok((
			Self {
				procs,
				strings,
				engine,
				shared,
				unnamed_external,
				events_chunk_at,
				skip_records,
				first_ts,
			},
			stream.problem,
		))
	}

	pub fn procs(&self) -> usize {
		self.procs.len()
	}

	/// `None` for a gap zone, which belongs to one client rather than the file.
	pub fn source_location(&self, id: u64) -> Option<SourceLocation> {
		let payload = id >> TAG_BITS;
		let (function, file, line, color) = match id & TAG_MASK {
			TAG_GAP_ZONE => return None,
			TAG_ENGINE => {
				let slot = usize::try_from(payload).unwrap_or(usize::MAX);
				(
					self.engine[slot.min(ENGINE_NAMES.len())],
					0,
					0,
					COLOR_ENGINE,
				)
			}
			TAG_EXTERNAL => (self.unnamed_external, 0, 0, COLOR_EXTERNAL),
			TAG_SHARED => {
				// the id comes off the socket, so the payload can be anything
				let slot = usize::try_from(payload).unwrap_or(usize::MAX);
				(*self.shared.get(slot)?, 0, 0, tag_color(payload))
			}
			tag => {
				let color = tag_color(tag);
				let proc = self
					.procs
					.get(&u32::try_from(payload).unwrap_or(u32::MAX))
					.copied()
					.unwrap_or(Proc {
						path: 0,
						file: 0,
						line: 0,
					});
				(proc.path, proc.file, proc.line, color)
			}
		};
		Some(SourceLocation {
			// Tracy names a zone after `function` when `name` is empty, which
			// is how a proc path should read
			name: 0,
			function,
			file,
			line,
			color_r: color[0],
			color_g: color[1],
			color_b: color[2],
		})
	}
}

fn location_id(loc_id: u32, kind: u8) -> u64 {
	// A kind this reader does not know is read as engine, where the unknown
	// name stands in for it. A proc kind's loc_id would be looked up in the
	// proc table with nothing there, and read as `???`.
	let tag = match kind {
		KIND_COMPILE => TAG_COMPILE,
		KIND_EXTERNAL => TAG_EXTERNAL,
		_ if kind >= KIND_ENGINE => TAG_ENGINE,
		_ => u64::from(kind),
	};
	(u64::from(loc_id) << TAG_BITS) | tag
}

/// Turns the file's records into the messages Tracy gets. It owns the two
/// things a gap needs - closing every zone still open, and keeping the tick
/// count honest across the ticks nobody recorded - and the skip/limit window,
/// so the depth it closes is exactly what Tracy has open.
pub struct Replay<'l> {
	stream: ChunkStream,
	catalog: &'l Catalog,
	/// Locations that do not get a static one. A stand-in zone has its own name
	/// sent as a rename. Empty unless the capture holds more locations than
	/// Tracy has static ones.
	shared: &'l FxHashMap<u64, Placement>,
	/// See [`Capture::plain_names`].
	plain_names: bool,
	pending: VecDeque<Out>,
	/// Zones open per thread, innermost last. Each thread has its own stack in
	/// Tracy, so a single counter would let one thread's end close another's
	/// zone. It holds location ids, which a closing rename needs for its text.
	open: FxHashMap<u32, Vec<u64>>,
	/// Whose records the file is on, and whose Tracy has been told about. The
	/// two differ while records ahead of the skip point are being walked.
	thread: u32,
	sent_thread: u32,
	thread_names: HashMap<u32, String>,
	last_ts: u64,
	skip: u64,
	last_frame: u64,
	gap_locations: HashMap<u64, SourceLocation>,
	/// Each `call_ext` zone's location, from the ExternalName records walked so
	/// far. The record names a library function, so it cannot live in the
	/// catalog.
	external_locations: HashMap<u64, SourceLocation>,
	/// This replay's own strings: gap labels and kind-suffixed proc names. The
	/// catalog's are shared between connections and stay as they were read.
	strings: HashMap<u64, String>,
	/// Location id to the suffixed name pointer standing in for the catalog's.
	/// Filled the first time a tagged location shows up, since a real proc
	/// table runs to six figures and most procs never run as more than one
	/// kind.
	functions: FxHashMap<u64, u64>,
	/// A plot's file-local id to the string pointer Tracy knows it by.
	plot_names: HashMap<u16, u64>,
	/// Sections whose Enter has gone out. A Leave for anything else must not be
	/// sent: Tracy files an unmatched one as pending and hands it the next band
	/// that reuses the number.
	open_sections: HashSet<u32>,
	gaps: u64,
	done: bool,
	pub frame: u64,
	pub clean_end: bool,
}

impl<'l> Replay<'l> {
	pub fn new(
		stream: ChunkStream,
		catalog: &'l Catalog,
		shared: &'l FxHashMap<u64, Placement>,
		plain_names: bool,
		skip: u64,
		limit: u64,
	) -> Self {
		Self {
			stream,
			catalog,
			shared,
			plain_names,
			pending: VecDeque::new(),
			open: FxHashMap::default(),
			thread: GAME_THREAD,
			sent_thread: GAME_THREAD,
			thread_names: HashMap::new(),
			last_ts: 0,
			skip,
			last_frame: skip.saturating_add(limit),
			gap_locations: HashMap::new(),
			external_locations: HashMap::new(),
			strings: HashMap::new(),
			functions: FxHashMap::default(),
			plot_names: HashMap::new(),
			open_sections: HashSet::new(),
			gaps: 0,
			done: false,
			frame: 0,
			clean_end: false,
		}
	}

	pub fn problem(&self) -> Option<&str> {
		self.stream.problem.as_deref()
	}

	pub fn catalog(&self) -> &Catalog {
		self.catalog
	}

	fn gap_location(&self, id: u64) -> Option<SourceLocation> {
		self.gap_locations.get(&id).copied()
	}

	fn gap_string(&self, pointer: u64) -> Option<&str> {
		self.strings.get(&pointer).map(String::as_str)
	}

	/// What Tracy gets back when it asks about a string pointer. Gap labels and
	/// suffixed proc names belong to this replay; the rest come from the shared
	/// catalog.
	pub fn string(&self, pointer: u64) -> Option<String> {
		self.gap_string(pointer)
			.map(str::to_owned)
			.or_else(|| self.catalog.strings.get(&pointer).cloned())
	}

	pub fn source_location(&self, pointer: u64) -> Option<SourceLocation> {
		if let Some(own) = self
			.gap_location(pointer)
			.or_else(|| self.external_locations.get(&pointer).copied())
		{
			return Some(own);
		}
		let mut location = self.catalog.source_location(pointer)?;
		if let Some(function) = self.functions.get(&pointer) {
			location.function = *function;
		}
		Some(location)
	}

	/// What a rename calls a zone: its location's name, plus what happened to
	/// it when it ended some way other than returning.
	pub fn zone_label(&self, location: u64, reason: u8) -> Option<String> {
		let at = self.source_location(location)?;
		Some(self.string(at.function)? + reason_suffix(reason).unwrap_or(""))
	}

	/// Gives a location its own suffixed name, once. An interpreted call and an
	/// engine zone read fine as they are, and a gap zone already carries a
	/// whole source location of its own that this would fight with.
	fn label_kind(&mut self, location: u64) {
		let Some(suffix) = kind_suffix(location & TAG_MASK) else {
			return;
		};
		if self.functions.contains_key(&location) {
			return;
		}
		let Some(base) = self
			.catalog
			.source_location(location)
			.and_then(|at| self.catalog.strings.get(&at.function))
			.cloned()
		else {
			return;
		};
		let pointer = self.intern(base + suffix);
		self.functions.insert(location, pointer);
	}

	/// Puts a string in this replay's own table and hands back the pointer
	/// Tracy will ask for it by.
	fn intern(&mut self, text: String) -> u64 {
		// a slot holding this same text is the answer, or every repeat of a
		// message would walk one slot further than the last and store a copy
		let pointer = free_slot(&text, |at| {
			let held = self
				.catalog
				.strings
				.get(&at)
				.or_else(|| self.strings.get(&at));
			held.is_some_and(|held| *held != text)
		});
		self.strings.insert(pointer, text);
		pointer
	}

	/// Tracy asks by thread id, after the context message that named it, so the
	/// record is always walked by then. BYOND's own thread has no record.
	pub fn thread_name(&self, thread_id: u32) -> &str {
		match self.thread_names.get(&thread_id) {
			Some(name) => name,
			None if thread_id == GAME_THREAD => GAME_THREAD_NAME,
			None => "unnamed thread",
		}
	}

	/// Tracy keys a zone to whichever thread it last heard about, so every
	/// begin, end and recolor has to be preceded by the thread it belongs to.
	fn on_thread(&mut self) {
		if self.sent_thread == self.thread {
			return;
		}
		self.sent_thread = self.thread;
		self.pending.push_back(Out::Thread { id: self.thread });
	}

	fn begin(&mut self, ts: u64, location: u64) {
		let kind = location & TAG_MASK;
		let location = if self.plain_names {
			bare_location(location)
		} else {
			location
		};
		self.label_kind(location);
		self.on_thread();
		self.open.entry(self.thread).or_default().push(location);
		// a gap's text is unique to it, so it never earns a location of its own
		let placement = match location & TAG_MASK {
			TAG_GAP_ZONE => Some(Placement::StandIn),
			_ => self.shared.get(&location).copied(),
		};
		match placement {
			None | Some(Placement::Allocated) => self.pending.push_back(Out::Begin {
				ts,
				location,
				alloc: placement.is_some(),
			}),
			Some(Placement::StandIn) => {
				self.pending.push_back(Out::Begin {
					ts,
					location: stand_in(location),
					alloc: false,
				});
				// every proc under a stand-in would read as the stand-in
				// otherwise
				self.pending.push_back(Out::Name {
					location,
					reason: 0,
				});
			}
		}
		// the location no longer says how the proc ran, so the zone has to
		if location & TAG_MASK != kind {
			self.pending.push_back(Out::Color {
				rgb: tag_color(kind),
			});
		}
	}

	/// The recolor and the rename apply to the zone this closes, so they go out
	/// only when one is actually open. An end whose begin is behind the skip
	/// point has none, and a stray one would land on whatever Tracy does have
	/// open.
	fn end(&mut self, ts: u64, reason: Option<u8>) {
		let Some(location) = self.open.entry(self.thread).or_default().pop() else {
			return;
		};
		self.on_thread();
		if let Some(reason) = reason {
			if let Some(rgb) = recolor(reason) {
				self.pending.push_back(Out::Color { rgb });
			}
			if !self.plain_names && reason_suffix(reason).is_some() {
				self.pending.push_back(Out::Name { location, reason });
			}
		}
		self.pending.push_back(Out::End { ts });
	}

	fn open_here(&self) -> usize {
		self.open.get(&self.thread).map_or(0, Vec::len)
	}

	/// Only this thread's zones. A gap belongs to the thread whose events were
	/// thrown away, and says nothing about any other.
	fn close_all(&mut self, ts: u64) {
		while self.open_here() > 0 {
			self.end(ts, None);
		}
	}

	/// Every thread, for the two endings that stop the whole replay. A zone
	/// still open then did not return - the replay stopped inside it - so it
	/// gets the same grey the writer's own cut ends get. Sections still open
	/// end here too, since the file leaves them open on purpose.
	fn close_every_thread(&mut self, ts: u64) {
		let threads: Vec<(u32, usize)> = self
			.open
			.iter()
			.map(|(thread, open)| (*thread, open.len()))
			.collect();
		for (thread, open) in threads {
			self.thread = thread;
			for _ in 0..open {
				self.end(ts, Some(REASON_CUT));
			}
		}
		// sorted, so replaying one file twice gives Tracy the same stream
		let mut sections: Vec<u32> = self.open_sections.drain().collect();
		sections.sort_unstable();
		for id in sections {
			self.pending.push_back(Out::SectionLeave { ts, id });
		}
	}

	/// Every zone open at `ts_start` really ended around there - its end was
	/// one of the records thrown away - so leaving them open would stretch them
	/// across the rest of the capture in Tracy.
	fn gap(&mut self, ts_start: u64, ts_end: u64, dropped: u64, frames_dropped: u64, live: bool) {
		if live {
			self.close_all(ts_start);
			let pointer = self.intern(format!(
				"capture gap: {dropped} events and {frames_dropped} ticks thrown away"
			));
			let id = (self.gaps << TAG_BITS) | TAG_GAP_ZONE;
			self.gap_locations.insert(id, SourceLocation {
				name: 0,
				function: pointer,
				file: 0,
				line: 0,
				color_r: COLOR_GAP[0],
				color_g: COLOR_GAP[1],
				color_b: COLOR_GAP[2],
			});
			self.gaps += 1;
			self.begin(ts_start, id);
			self.end(ts_end, None);
		}
		self.frame += frames_dropped;
	}
}

impl Iterator for Replay<'_> {
	type Item = Out;

	fn next(&mut self) -> Option<Out> {
		loop {
			if let Some(out) = self.pending.pop_front() {
				return Some(out);
			}
			if self.done {
				return None;
			}
			let Some(record) = self.stream.next() else {
				self.done = true;
				return None;
			};
			if let Some(ts) = record.ts() {
				self.last_ts = ts;
			}
			// records before the skip point are neither sent nor counted
			let live = self.frame > self.skip;
			match record {
				Record::Catalog { .. } => {}
				Record::Begin { ts, loc_id, kind } => {
					if live {
						self.begin(ts, location_id(loc_id, kind));
					}
				}
				Record::End { ts, reason } => {
					if live {
						self.end(ts, Some(reason));
					}
				}
				Record::FrameMark { ts } => {
					self.frame += 1;
					if self.frame > self.skip && self.frame <= self.last_frame {
						self.pending.push_back(Out::FrameMark { ts });
					}
				}
				Record::Gap {
					ts_start,
					ts_end,
					dropped,
					frames_dropped,
				} => self.gap(ts_start, ts_end, dropped, frames_dropped, live),
				Record::EndOfCapture { ts } => {
					self.close_every_thread(ts);
					self.clean_end = true;
					self.done = true;
				}
				Record::Message { ts, severity, text } => {
					if live {
						// Tracy asserts on a severity it does not know, and the
						// file is written by whatever version recorded it
						let severity = severity.min(MESSAGE_COLORS.len() as u8 - 1);
						let pointer = self.intern(text);
						self.on_thread();
						self.pending.push_back(Out::Message {
							ts,
							pointer,
							rgb: MESSAGE_COLORS[usize::from(severity)],
							severity,
						});
					}
				}
				// Neither carries a time, so both go out whatever the skip
				// window: they describe things the records after them refer to.
				Record::PlotConfig {
					plot_id,
					format,
					flags,
					color,
					name,
				} => {
					let name = self.intern(name);
					self.plot_names.insert(plot_id, name);
					self.pending.push_back(Out::PlotConfig {
						name,
						format,
						steps: u8::from(flags & PLOT_STEPS != 0),
						fill: u8::from(flags & PLOT_FILL != 0),
						color,
					});
				}
				// No time either, and the zones that use it come after it.
				Record::ExternalName {
					id,
					library,
					function,
				} => {
					let location = SourceLocation {
						name: 0,
						function: self.intern(function),
						file: self.intern(library),
						line: 0,
						color_r: COLOR_EXTERNAL[0],
						color_g: COLOR_EXTERNAL[1],
						color_b: COLOR_EXTERNAL[2],
					};
					self.external_locations
						.insert(location_id(id, KIND_EXTERNAL), location);
				}
				Record::SectionSetup { category, name } => {
					let text = self.intern(name);
					self.pending.push_back(Out::SectionSetup { category, text });
				}
				Record::PlotSample { ts, plot_id, value } => {
					// a sample whose config never arrived has no name to send
					if let (true, Some(&name)) = (live, self.plot_names.get(&plot_id)) {
						self.pending.push_back(Out::PlotSample { ts, name, value });
					}
				}
				Record::SectionEnter {
					ts,
					section_id,
					category,
					text,
				} => {
					if live {
						let text = self.intern(text);
						self.open_sections.insert(section_id);
						self.pending.push_back(Out::SectionEnter {
							ts,
							id: section_id,
							category,
							text,
						});
					}
				}
				Record::SectionLeave { ts, section_id } => {
					if self.open_sections.remove(&section_id) {
						self.pending
							.push_back(Out::SectionLeave { ts, id: section_id });
					}
				}
				Record::ThreadContext { thread_id } => self.thread = thread_id,
				Record::ThreadName { thread_id, name } => {
					self.thread_names.insert(thread_id, name);
				}
			}
			if !self.done && self.frame > self.last_frame {
				let ts = self.last_ts;
				self.close_every_thread(ts);
				self.done = true;
			}
		}
	}
}

fn fixed<const N: usize>(text: &str) -> [u8; N] {
	let mut out = [0u8; N];
	let bytes = text.as_bytes();
	let len = bytes.len().min(N - 1);
	out[..len].copy_from_slice(&bytes[..len]);
	out
}

/// The welcome message Tracy expects. v3 does not carry most of these, so what
/// is not in the file is either derived or left at zero, the same way the C
/// profiler leaves its own placeholders.
pub fn network_header(header: &Header, first_ts: u64) -> NetworkHeader {
	// Tracy makes `init_begin` the trace's zero and drops anything before it,
	// so it has to be the first event rather than `epoch_tsc`, which the
	// calibration can read after recording already started. Moving the zero
	// moves the wall clock that sits on it by the same amount.
	let drift_ns = (first_ts as i64 - header.epoch_tsc as i64) as f64 * header.ns_per_tsc;
	let epoch_seconds = (header.epoch_unix_ns as i64 + drift_ns as i64) / 1_000_000_000;
	let epoch_seconds = epoch_seconds.max(0) as u64;
	NetworkHeader {
		multiplier: header.ns_per_tsc,
		// v3 has no separate init bounds, so both sit on the first event
		init_begin: first_ts,
		init_end: first_ts,
		// Tracy wants this in counter ticks, the way the C profiler measured
		// it, while v3 stores it already converted to nanoseconds
		resolution: ((header.resolution_ns as f64 / header.ns_per_tsc) as u64).max(1),
		epoch: epoch_seconds,
		exec_time: epoch_seconds,
		process_id: 0,
		sampling_period: 0,
		flags: 0,
		// BYOND is a 32-bit x86 process
		cpu_arch: 1,
		cpu_manufacturer: [0; 12],
		cpu_id: 0,
		program_name: fixed(&format!(
			"DreamDaemon {}.{}",
			header.byond_version, header.byond_build
		)),
		host_info: fixed(&format!(
			"byond_tracy {} on {}\ndmeow: {}\n",
			header.profiler_version,
			if header.platform == 0 {
				"Windows"
			} else {
				"Linux"
			},
			match (header.dmeow_linked, header.dmeow_build()) {
				(true, Some(build)) => format!("linked in, so JIT zones can appear\n{build}"),
				(true, None) => "linked in, so JIT zones can appear".to_owned(),
				(false, _) => "not loaded".to_owned(),
			}
		)),
	}
}

/// What [`Capture::share_cheapest_locations`] did with the locations past the
/// static budget. `locations`, `zones` and `ticks` count the ones under
/// stand-ins, which lose their Statistics row.
pub struct Shared {
	pub allocated: usize,
	pub locations: usize,
	pub zones: u64,
	pub ticks: u64,
}

/// Everything a client needs, read once at startup.
pub struct Capture {
	pub path: PathBuf,
	pub header: Header,
	pub catalog: Catalog,
	shared: FxHashMap<u64, Placement>,
	/// Sends every zone of a proc under one location and its bare name, so
	/// Tracy adds them up in one Statistics row. Set it before
	/// [`Capture::share_cheapest_locations`], which counts locations.
	pub plain_names: bool,
}

impl Capture {
	pub fn open(path: PathBuf) -> Result<(Self, Option<String>), String> {
		let mut opening = [0u8; 1024];
		let read = Parts::open(&path)
			.and_then(|mut file| file.read(&mut opening))
			.map_err(|err| format!("{err}"))?;
		let header = read_header(&opening[..read])?;
		let (catalog, problem) =
			Catalog::load(&path, &header).map_err(|err| format!("reading the catalog: {err}"))?;
		Ok((
			Self {
				path,
				header,
				catalog,
				shared: FxHashMap::default(),
				plain_names: false,
			},
			problem,
		))
	}

	/// Picks which locations go without a static Tracy source location when the
	/// window holds more than `static_budget`. The `payload_budget` after them
	/// get an allocated one, which Tracy counts separately, and only what is
	/// left goes under a stand-in. Time decides the order: the locations whose
	/// zones add up to the least are the ones that lose most, so what the
	/// Statistics window loses is what mattered least to it.
	///
	/// Adding them up means reading the whole window before anyone can
	/// connect. Two cheaper rules were measured on a 97-minute round with
	/// 50,316 locations, and both lose more. Handing locations out in the
	/// order they show up left 28 million zones under a stand-in, some from
	/// procs called 2.4 million times. Keeping the most-called put nearly every
	/// proc dmeow built under one, since a proc is built once or twice: 505
	/// seconds' worth. This rule left 2.3 seconds.
	///
	/// A capture whose chunks carry totals skips the replay for the whole
	/// capture. A window still replays, since a chunk's table cannot be split
	/// at a tick.
	pub fn share_cheapest_locations(
		&mut self,
		skip: u64,
		limit: u64,
		static_budget: usize,
		payload_budget: usize,
	) -> io::Result<Shared> {
		let whole_capture = skip == 0 && limit >= u64::from(u32::MAX);
		let used = if self.header.chunk_totals && whole_capture {
			self.used_from_totals()?
		} else {
			self.used_by_replay(skip, limit)?
		};
		let mut ranked: Vec<(u64, u64, u64)> = used
			.into_iter()
			.map(|(location, (ticks, zones))| (ticks, zones, location))
			.collect();
		// most time first. the id settles a tie, so two runs pick the same ones
		ranked.sort_unstable_by(|a, b| b.cmp(a));
		let past_static = ranked.get(static_budget..).unwrap_or_default();
		let (allocated, stood_in) = past_static.split_at(payload_budget.min(past_static.len()));
		self.shared = allocated
			.iter()
			.map(|(.., location)| (*location, Placement::Allocated))
			.chain(
				stood_in
					.iter()
					.map(|(.., location)| (*location, Placement::StandIn)),
			)
			.collect();
		Ok(Shared {
			allocated: allocated.len(),
			locations: stood_in.len(),
			zones: stood_in.iter().map(|(_, zones, _)| zones).sum(),
			ticks: stood_in.iter().map(|(ticks, ..)| ticks).sum(),
		})
	}

	/// Location to the ticks spent inside its zones and how many there were.
	fn used_by_replay(&self, skip: u64, limit: u64) -> io::Result<FxHashMap<u64, (u64, u64)>> {
		let mut used: FxHashMap<u64, (u64, u64)> = FxHashMap::default();
		let mut open: FxHashMap<u32, Vec<(u64, u64)>> = FxHashMap::default();
		let mut thread = GAME_THREAD;
		for out in self.replay(skip, limit)? {
			match out {
				Out::Thread { id } => thread = id,
				Out::Begin { ts, location, .. } => {
					open.entry(thread).or_default().push((location, ts))
				}
				Out::End { ts } => {
					if let Some((location, began)) = open.entry(thread).or_default().pop() {
						let (ticks, zones) = used.entry(location).or_default();
						*ticks += ts.saturating_sub(began);
						*zones += 1;
					}
				}
				_ => {}
			}
		}
		// zones the capture never closed are sent too
		for (location, _) in open.into_values().flatten() {
			used.entry(location).or_default().1 += 1;
		}
		// gaps already go out under their stand-in, which has nothing to rank
		used.retain(|location, _| location & TAG_MASK != TAG_SHARED);
		Ok(used)
	}

	/// The same map out of the chunks' tables, without decompressing a single
	/// record. It stops where the replay stops for a cut file, at the first
	/// chunk that is not all there. A chunk whose records are corrupt but whose
	/// table reads still counts here, where the replay would stop at it.
	fn used_from_totals(&self) -> io::Result<FxHashMap<u64, (u64, u64)>> {
		let mut file = BufReader::new(Parts::open(&self.path)?);
		file.seek(SeekFrom::Start(self.header.header_len))?;
		let mut used: FxHashMap<u64, (u64, u64)> = FxHashMap::default();
		let mut lengths = [0u8; 16];
		let mut table = Vec::new();
		while read_fully(&mut file, &mut lengths)? {
			let len_at =
				|at: usize| u32::from_le_bytes(lengths[at..at + 4].try_into().unwrap()) as usize;
			let (compressed_len, table_len, table_raw_len) = (len_at(0), len_at(8), len_at(12));
			file.seek_relative(compressed_len as i64)?;
			table.resize(table_len, 0);
			if !read_fully(&mut file, &mut table)? {
				break;
			}
			if table_len == 0 {
				continue;
			}
			let Ok(rows) = zstd::bulk::decompress(&table, table_raw_len) else {
				break;
			};
			// u32 loc_id, u8 kind, u64 incl, u64 self, u32 zones
			for row in rows.as_chunks::<25>().0 {
				let loc_id = u32::from_le_bytes(row[0..4].try_into().unwrap());
				let incl = u64::from_le_bytes(row[5..13].try_into().unwrap());
				let zones = u32::from_le_bytes(row[21..25].try_into().unwrap());
				let mut location = location_id(loc_id, row[4]);
				if self.plain_names {
					location = bare_location(location);
				}
				let (ticks, count) = used.entry(location).or_default();
				*ticks += incl;
				*count += u64::from(zones);
			}
		}
		Ok(used)
	}

	/// A fresh stream positioned at the first record that is not a catalog
	/// entry, so a second connection does not decompress the catalog again.
	pub fn replay(&self, skip: u64, limit: u64) -> io::Result<Replay<'_>> {
		let mut stream = ChunkStream::open(&self.path, &self.header, self.catalog.events_chunk_at)?;
		for _ in 0..self.catalog.skip_records {
			stream.next();
		}
		Ok(Replay::new(
			stream,
			&self.catalog,
			&self.shared,
			self.plain_names,
			skip,
			limit,
		))
	}
}

#[cfg(test)]
mod tests {
	use std::{fs, path::PathBuf};

	use std::collections::{HashMap, HashSet};

	use super::{COLOR_CUT, COLOR_DEOPTED, COLOR_ERROR, Capture, GAME_THREAD, Out, read_header};

	/// Matches byond-tracy's `src/fixture.rs`.
	const WORKER: u32 = 2;

	/// Built by byond-tracy's `src/fixture.rs`: three chunks, one gap that
	/// swallowed three ticks, and a zone the stop cut.
	const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/capture.utracy");

	fn capture(bytes: &[u8], name: &str) -> Capture {
		let path: PathBuf = std::env::temp_dir().join(name);
		fs::write(&path, bytes).unwrap();
		let (capture, problem) = Capture::open(path).unwrap();
		assert_eq!(problem, None, "the catalog should read cleanly");
		capture
	}

	/// Where each chunk starts, walking the 16-byte framing the fixture uses.
	fn chunk_starts(bytes: &[u8]) -> Vec<usize> {
		let len_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
		let mut starts = Vec::new();
		let mut at = len_at(12);
		while at < bytes.len() {
			starts.push(at);
			at += 16 + len_at(at) + len_at(at + 8);
		}
		starts
	}

	fn marks(out: &[Out]) -> usize {
		out.iter()
			.filter(|item| matches!(item, Out::FrameMark { .. }))
			.count()
	}

	/// Per thread, because Tracy keeps a zone stack per thread. Balanced
	/// overall says nothing: an end sent while the wrong thread is current
	/// closes that thread's zone and leaves this one's open, and the two
	/// mistakes cancel in a single counter.
	fn assert_balanced(out: &[Out]) {
		let mut thread = GAME_THREAD;
		let mut open: HashMap<u32, i32> = HashMap::new();
		for item in out {
			let step = match item {
				Out::Thread { id } => {
					thread = *id;
					continue;
				}
				Out::Begin { .. } => 1,
				Out::End { .. } => -1,
				_ => continue,
			};
			let here = open.entry(thread).or_default();
			*here += step;
			assert!(*here >= 0, "an end with no begin on thread {thread}");
		}
		for (thread, left) in open {
			assert_eq!(left, 0, "a zone was left open on thread {thread}");
		}
	}

	/// The fixture closes zones every way the spec allows - a gap, a cut, and
	/// the end of the capture on a worker - so a table that disagrees with the
	/// replay about any of them shows here.
	#[test]
	fn the_chunk_tables_add_up_to_what_the_replay_does() {
		let capture = capture(FIXTURE, "rtracy_v3_totals.utracy");
		assert!(capture.header.chunk_totals);
		let from_totals = capture.used_from_totals().unwrap();
		assert!(!from_totals.is_empty());
		let by_replay = capture.used_by_replay(0, u64::from(u32::MAX)).unwrap();
		assert_eq!(from_totals, by_replay);
	}

	#[test]
	fn the_header_and_catalog_read_back() {
		let capture = capture(FIXTURE, "rtracy_v3_header.utracy");
		assert_eq!(capture.header.byond_build, 1687);
		assert!(capture.header.dmeow_linked);
		assert_eq!(
			capture.header.dmeow_build().as_deref(),
			Some("dmeow 95a07d2091a8+dirty built 2026-10-22 14:58 UTC")
		);
		assert_eq!(capture.catalog.procs(), 3);
		// the catalog fills its own chunk, so a client starts on the next one
		assert_eq!(capture.catalog.skip_records, 0);
		assert!(capture.catalog.events_chunk_at > capture.header.header_len);
	}

	/// Expected values from Python's `datetime`.
	#[test]
	fn build_dates_land_on_the_right_day() {
		assert_eq!(super::utc_minute(0), "1970-01-01 00:00 UTC");
		assert_eq!(super::utc_minute(951_782_400), "2000-02-29 00:00 UTC");
		assert_eq!(super::utc_minute(4_107_542_399), "2100-02-28 23:59 UTC");
	}

	/// Captures from before the dmeow build fields still open, with no build.
	#[test]
	fn a_header_without_the_dmeow_build_still_reads() {
		let header_len = read_header(FIXTURE).unwrap().header_len as usize;
		// the fixture's commit string, its length prefix, the u64 after it, and
		// the chunk_totals byte
		let old_len = header_len - (2 + "95a07d2091a8+dirty".len() + 8 + 1);
		let mut old = FIXTURE[..old_len].to_vec();
		old[12..16].copy_from_slice(&(old_len as u32).to_le_bytes());
		let header = read_header(&old).unwrap();
		assert!(header.dmeow_linked);
		assert_eq!(header.dmeow_build(), None);
		assert!(!header.chunk_totals);
		assert_eq!(header.header_len, old_len as u64);
	}

	/// Tracy makes the welcome message's `init_begin` the trace's zero. A
	/// capture whose calibration ran after recording started would put every
	/// zone ahead of it, at a negative time, where the trace reads as spanning
	/// no time and `tracy-csvexport` lists nothing.
	#[test]
	fn nothing_lands_before_the_trace_starts() {
		let capture = capture(FIXTURE, "rtracy_v3_zero.utracy");
		let zero = super::network_header(&capture.header, capture.catalog.first_ts).init_begin;
		assert!(
			zero < capture.header.epoch_tsc,
			"the fixture's events run ahead of its epoch, which is the case worth guarding"
		);
		for item in capture.replay(0, u64::MAX).unwrap() {
			let ts = match item {
				Out::Begin { ts, .. }
				| Out::End { ts }
				| Out::FrameMark { ts }
				| Out::Message { ts, .. }
				| Out::PlotSample { ts, .. }
				| Out::SectionEnter { ts, .. }
				| Out::SectionLeave { ts, .. } => ts,
				Out::Color { .. }
				| Out::Name { .. }
				| Out::Thread { .. }
				| Out::PlotConfig { .. }
				| Out::SectionSetup { .. } => continue,
			};
			assert!(ts >= zero, "{item:?} is before the trace starts at {zero}");
		}
	}

	#[test]
	fn a_gap_closes_what_it_swallowed_and_keeps_the_tick_count() {
		let capture = capture(FIXTURE, "rtracy_v3_gap.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert!(replay.clean_end);
		assert_balanced(&out);

		// four marks are in the file; the gap accounts for the other three
		assert_eq!(marks(&out), 4);
		assert_eq!(replay.frame, 7);

		// the first gap's id: ordinal 0 shifted over its tag
		let gap_id = super::TAG_GAP_ZONE;
		let gap_at = out
			.iter()
			.position(|item| {
				*item
					== Out::Begin {
						ts: 4_000,
						location: super::stand_in(gap_id),
						alloc: false,
					}
			})
			.expect("no gap zone");
		// the tick that was open when the ring filled gets closed first
		assert_eq!(out[gap_at - 1], Out::End { ts: 4_000 });
		// a gap goes out under the shared "capture gaps" row, named by a rename
		assert_eq!(out[gap_at + 1], Out::Name {
			location: gap_id,
			reason: 0
		});
		assert_eq!(out[gap_at + 2], Out::End { ts: 8_000 });
		let location = replay.gap_location(gap_id).unwrap();
		assert_eq!(
			replay.gap_string(location.function),
			Some("capture gap: 11 events and 3 ticks thrown away")
		);
	}

	#[test]
	fn an_abnormal_end_recolors_and_renames_the_zone_it_closes() {
		let capture = capture(FIXTURE, "rtracy_v3_colors.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		let colors: Vec<[u8; 3]> = out
			.iter()
			.filter_map(|item| match *item {
				Out::Color { rgb } => Some(rgb),
				_ => None,
			})
			.collect();
		// the last two are cut zones, which have to stop looking like procs
		// that returned at stop time: one the writer cut on the game thread,
		// and the worker's build, which only the end of the capture closes
		assert_eq!(colors, vec![
			COLOR_DEOPTED,
			COLOR_ERROR,
			COLOR_CUT,
			COLOR_CUT
		]);

		// exactly the zones above: a normal return keeps the name it began
		// with, so every label here is a zone that ended some other way. A
		// reason of 0 is the other kind of rename, the one a stand-in zone gets
		// when it begins.
		let names: Vec<String> = out
			.iter()
			.filter_map(|item| match *item {
				Out::Name { location, reason } if reason != 0 => {
					Some(replay.zone_label(location, reason).unwrap())
				}
				_ => None,
			})
			.collect();
		assert_eq!(names, [
			"/datum/controller/proc/fire [jit] [deopt]",
			"/datum/gas_mixture/proc/react [error]",
			"/global_thing [cut]",
			"/datum/gas_mixture/proc/react [building] [cut]",
		]);

		// both apply to whatever zone the end after them closes, so a rename
		// that drifted away from its end would land on the wrong zone
		for (at, item) in out.iter().enumerate() {
			if matches!(item, Out::Name { reason, .. } if *reason != 0) {
				assert!(matches!(out[at - 1], Out::Color { .. }), "{at}");
				assert!(matches!(out[at + 1], Out::End { .. }), "{at}");
			}
		}
	}

	/// Tracy keys a Statistics row to the source location pointer, and rtracy
	/// already packs the kind into that pointer - so a proc's interpreted and
	/// JIT calls are already separate rows, both showing the same name. Naming
	/// them is what makes the split readable.
	#[test]
	fn a_procs_kinds_get_their_own_names() {
		let capture = capture(FIXTURE, "rtracy_v3_kinds.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		let zones = zones_by_thread(&replay, &out);
		let game: Vec<&str> = zones
			.iter()
			.filter(|(thread, _)| *thread == GAME_THREAD)
			.map(|(_, name)| name.as_str())
			.collect();
		assert!(
			game.contains(&"/datum/controller/proc/fire [jit]"),
			"{game:?}"
		);
		assert!(
			game.contains(&"/datum/controller/proc/fire [resumed]"),
			"{game:?}"
		);
		// an ordinary interpreted call needs no label
		assert!(game.contains(&"/datum/gas_mixture/proc/react"), "{game:?}");

		let name = |kind: u8| {
			let at = replay.source_location(super::location_id(9, kind)).unwrap();
			(at.function, replay.string(at.function).unwrap())
		};
		let (jit, jit_name) = name(2);
		let (resumed, resumed_name) = name(1);
		assert_ne!(jit, resumed, "both kinds share one name pointer");
		assert_eq!(jit_name, "/datum/controller/proc/fire [jit]");
		assert_eq!(resumed_name, "/datum/controller/proc/fire [resumed]");
	}

	/// Every zone's name and color once it closed, in closing order.
	fn closed_zones(capture: &Capture) -> Vec<(String, [u8; 3])> {
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_balanced(&out);
		let mut thread = GAME_THREAD;
		let mut open: HashMap<u32, Vec<_>> = HashMap::new();
		let mut closed = Vec::new();
		for item in &out {
			let here = open.entry(thread).or_default();
			match *item {
				Out::Thread { id } => thread = id,
				Out::Begin { location, .. } => {
					let at = replay.source_location(location).unwrap();
					let name = replay.string(at.function).unwrap();
					here.push((name, [at.color_r, at.color_g, at.color_b]));
				}
				Out::Name { location, reason } => {
					here.last_mut().unwrap().0 = replay.zone_label(location, reason).unwrap();
				}
				Out::Color { rgb } => here.last_mut().unwrap().1 = rgb,
				Out::End { .. } => closed.push(here.pop().unwrap()),
				_ => {}
			}
		}
		closed
	}

	/// The locations each proc's zones began under, by the name they closed with.
	fn sent_locations(capture: &Capture) -> HashMap<String, HashSet<(u64, bool)>> {
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		let mut thread = GAME_THREAD;
		let mut open: HashMap<u32, Vec<_>> = HashMap::new();
		let mut sent: HashMap<String, HashSet<(u64, bool)>> = HashMap::new();
		for item in &out {
			let here = open.entry(thread).or_default();
			match *item {
				Out::Thread { id } => thread = id,
				Out::Begin {
					location, alloc, ..
				} => {
					let at = replay.source_location(location).unwrap();
					here.push((replay.string(at.function).unwrap(), (location, alloc)));
				}
				Out::Name { location, reason } => {
					here.last_mut().unwrap().0 = replay.zone_label(location, reason).unwrap();
				}
				Out::End { .. } => {
					let (name, at) = here.pop().unwrap();
					sent.entry(name).or_default().insert(at);
				}
				_ => {}
			}
		}
		sent
	}

	/// Tracy has one Statistics row per location, so a proc's zones add up only
	/// when they are all sent under the same one.
	#[test]
	fn plain_names_send_a_proc_under_one_location_and_keep_its_colors() {
		let mut capture = capture(FIXTURE, "rtracy_v3_plain.utracy");
		let locations = |capture: &Capture, wanted: &str| -> HashSet<u64> {
			let mut replay = capture.replay(0, u64::MAX).unwrap();
			let out: Vec<Out> = replay.by_ref().collect();
			out.iter()
				.filter_map(|item| match *item {
					Out::Begin { location, .. } => Some(location),
					_ => None,
				})
				.filter(|location| {
					let at = replay.source_location(*location).unwrap();
					replay.string(at.function).unwrap().starts_with(wanted)
				})
				.collect()
		};
		const FIRE: &str = "/datum/controller/proc/fire";
		assert!(locations(&capture, FIRE).len() > 1);
		let bare: Vec<_> = closed_zones(&capture)
			.into_iter()
			.map(|(name, color)| (name.split(" [").next().unwrap().to_owned(), color))
			.collect();

		capture.plain_names = true;
		assert_eq!(locations(&capture, FIRE).len(), 1);
		assert_eq!(closed_zones(&capture), bare);

		// the table has to be added up under the locations the zones are sent
		// under, or the budget is spent on ones that never go out
		let from_totals = capture.used_from_totals().unwrap();
		let by_replay = capture.used_by_replay(0, u64::from(u32::MAX)).unwrap();
		assert_eq!(from_totals, by_replay);

		// no static location and at most one allocated, so the rest are under
		// stand-ins, which must not split a proc by kind either
		for allocated in [0, 1] {
			capture
				.share_cheapest_locations(0, u64::MAX, 0, allocated)
				.unwrap();
			assert_eq!(closed_zones(&capture), bare);
			for (name, sent) in sent_locations(&capture) {
				assert_eq!(sent.len(), 1, "{name} went out under {sent:?}");
			}
		}
	}

	/// Tracy holds about 32,000 static source locations and as many allocated
	/// ones, and a real round can have more than both, so the ones that took
	/// the least time go out under a stand-in. A zone in either of the lower
	/// tiers has to keep its own name, or it reads as "other procs" on the
	/// timeline.
	#[test]
	fn a_location_past_the_budget_keeps_its_name_in_the_lower_tiers() {
		const STATIC: usize = 3;
		const PAYLOAD: usize = 1;
		// each zone as the location it was sent under, whether it went out as
		// an allocated one, and the name Tracy shows
		let zones = |capture: &Capture| -> Vec<(u64, bool, String)> {
			let mut replay = capture.replay(0, u64::MAX).unwrap();
			let out: Vec<Out> = replay.by_ref().collect();
			assert_balanced(&out);
			out.iter()
				.enumerate()
				.filter_map(|(at, item)| {
					let Out::Begin {
						location: sent,
						alloc,
						..
					} = *item
					else {
						return None;
					};
					let name = match out.get(at + 1) {
						Some(&Out::Name {
							location,
							reason: 0,
						}) => replay.zone_label(location, 0).unwrap(),
						_ => {
							let at = replay.source_location(sent).unwrap();
							replay.string(at.function).unwrap()
						}
					};
					Some((sent, alloc, name))
				})
				.collect()
		};
		let stood_in = |location: u64| location & super::TAG_MASK == super::TAG_SHARED;

		let mut capture = capture(FIXTURE, "rtracy_v3_shared.utracy");
		let plain = zones(&capture);
		assert!(plain.iter().all(|(_, alloc, _)| !alloc));
		let shared = capture
			.share_cheapest_locations(0, u64::MAX, STATIC, PAYLOAD)
			.unwrap();
		let sent = zones(&capture);

		// A gap is under its stand-in either way, and has no location to rank.
		let gap = |name: &str| name.starts_with("capture gap");
		let locations: HashSet<u64> = plain
			.iter()
			.filter(|(_, _, name)| !gap(name))
			.map(|(location, ..)| *location)
			.collect();
		assert_eq!(shared.allocated, PAYLOAD);
		assert_eq!(shared.locations, locations.len() - STATIC - PAYLOAD);
		let under_stand_ins = sent
			.iter()
			.filter(|(location, _, name)| stood_in(*location) && !gap(name));
		assert_eq!(under_stand_ins.count() as u64, shared.zones);

		let names = |zones: &[(u64, bool, String)]| -> Vec<String> {
			zones.iter().map(|(.., name)| name.clone()).collect()
		};
		assert_eq!(names(&sent), names(&plain));
		assert!(
			sent.iter()
				.any(|(location, _, name)| stood_in(*location)
					&& name.starts_with("capture gap: 11"))
		);

		// What keeps a static location is time, not how often it ran: the four
		// server ticks add up to 3700 counter ticks, the build the stop cut is
		// 1300 in its one zone, and /datum/gas_mixture/proc/react ran twice for
		// 700. Going by zone count would drop that build for a proc that ran
		// twice. The next one down, 300 ticks, ties between two procs, and the
		// higher location id wins.
		let tier = |alloc: bool, stand_in: bool| -> Vec<&str> {
			let mut names: Vec<&str> = sent
				.iter()
				.filter(|(location, zone_alloc, name)| {
					*zone_alloc == alloc && stood_in(*location) == stand_in && !gap(name)
				})
				.map(|(.., name)| name.as_str())
				.collect();
			names.sort_unstable();
			names.dedup();
			names
		};
		assert_eq!(tier(false, false), [
			"/datum/gas_mixture/proc/react",
			"/datum/gas_mixture/proc/react [building]",
			"server_tick",
		]);
		assert_eq!(
			tier(true, false),
			["/datum/controller/proc/fire [building]"]
		);
	}

	/// A message or section label that repeats all capture long used to take a
	/// fresh slot every time, so the n-th copy cost n probes.
	#[test]
	fn the_same_text_interned_twice_is_one_entry() {
		let capture = capture(FIXTURE, "rtracy_v3_intern.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let first = replay.intern("dmeow gave up on /global_thing".to_owned());
		let again = replay.intern("dmeow gave up on /global_thing".to_owned());
		assert_eq!(first, again);
		assert_eq!(replay.strings.len(), 1);
		let other = replay.intern("something else".to_owned());
		assert_ne!(first, other);
		assert_eq!(replay.string(other).as_deref(), Some("something else"));
	}

	/// Every zone in the replay, as the thread it was sent under and the name
	/// Tracy would show for it.
	fn zones_by_thread(replay: &super::Replay<'_>, out: &[Out]) -> Vec<(u32, String)> {
		let mut thread = GAME_THREAD;
		let mut zones = Vec::new();
		for item in out {
			match item {
				Out::Thread { id } => thread = *id,
				Out::Begin { location, .. } => {
					let at = replay
						.source_location(*location)
						.expect("no source location");
					zones.push((thread, replay.string(at.function).unwrap_or_default()));
				}
				_ => {}
			}
		}
		zones
	}

	/// A compile zone is named from the proc catalog but is not a proc call, so
	/// a reader that folds its kind in with the engine zones looks its proc id
	/// up in the engine table and shows the wrong name or none.
	#[test]
	fn a_workers_builds_replay_under_its_own_thread() {
		let capture = capture(FIXTURE, "rtracy_v3_threads.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_balanced(&out);
		assert_eq!(replay.thread_name(WORKER), "dmeow-compile-0");
		assert_eq!(replay.thread_name(GAME_THREAD), "Main");

		let zones = zones_by_thread(&replay, &out);
		let named = |want: u32| -> Vec<&str> {
			zones
				.iter()
				.filter(|(thread, _)| *thread == want)
				.map(|(_, name)| name.as_str())
				.collect()
		};
		assert_eq!(named(WORKER), [
			"/datum/controller/proc/fire [building]",
			"dmeow emit",
			"dmeow optimize",
			"dmeow codegen",
			// the stop landed inside this one
			"/datum/gas_mixture/proc/react [building]",
		]);
		let game = named(GAME_THREAD);
		assert!(game.contains(&"server_tick"), "{game:?}");
		assert!(!game.contains(&"dmeow emit"), "{game:?}");
	}

	/// Every message in the replay, as the thread it was sent under.
	fn messages(replay: &super::Replay<'_>, out: &[Out]) -> Vec<(u32, u64, String, [u8; 3])> {
		let mut thread = GAME_THREAD;
		let mut found = Vec::new();
		for item in out {
			match *item {
				Out::Thread { id } => thread = id,
				Out::Message {
					ts, pointer, rgb, ..
				} => found.push((thread, ts, replay.string(pointer).unwrap(), rgb)),
				_ => {}
			}
		}
		found
	}

	/// The fixture writes one on each thread. A message is pinned to whichever
	/// thread Tracy last heard about, so one sent under the wrong one lands in
	/// the log against a thread that never said it.
	#[test]
	fn a_message_lands_on_its_own_thread_with_its_severity_color() {
		let capture = capture(FIXTURE, "rtracy_v3_messages.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_eq!(messages(&replay, &out), [
			(
				GAME_THREAD,
				2_650,
				"dmeow gave up on /global_thing".to_owned(),
				super::MESSAGE_COLORS[4]
			),
			(
				WORKER,
				8_650,
				"demoted /datum/controller/proc/fire after 3 deopts".to_owned(),
				super::MESSAGE_COLORS[3]
			),
		]);
	}

	/// A message is gated on the skip point the same way a zone is, so a `-s`
	/// past it drops it rather than landing it at a time Tracy is not showing.
	#[test]
	fn a_skip_past_a_message_drops_it() {
		let capture = capture(FIXTURE, "rtracy_v3_message_skip.utracy");
		let mut replay = capture.replay(4, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		let left = messages(&replay, &out);
		assert_eq!(left.len(), 1, "{left:?}");
		assert_eq!(left[0].0, WORKER);
	}

	#[test]
	fn a_skip_before_a_gap_still_shows_it() {
		let capture = capture(FIXTURE, "rtracy_v3_skip_before.utracy");
		// skipping tick 1 leaves tick 2 - the one open when the ring filled -
		// on the wire, so the gap has a zone to close and one to show
		let mut replay = capture.replay(1, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_eq!(marks(&out), 3);
		assert_balanced(&out);
		let gap_at = out
			.iter()
			.position(|item| {
				*item
					== Out::Begin {
						ts: 4_000,
						location: super::stand_in(super::TAG_GAP_ZONE),
						alloc: false,
					}
			})
			.expect("no gap zone");
		assert_eq!(out[gap_at - 1], Out::End { ts: 4_000 });
	}

	#[test]
	fn skipping_past_a_gap_still_counts_ticks() {
		let capture = capture(FIXTURE, "rtracy_v3_skip.utracy");
		// ticks 1 and 2 are written, the gap stands for ticks 3, 4 and 5, so
		// skipping 4 has to land on the written tick 6
		let mut replay = capture.replay(4, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_eq!(marks(&out), 2);
		// a plot config and a section setup carry no time, so they go out
		// whatever the skip window; the first thing that does is tick 6
		assert_eq!(
			out.iter()
				.find(|item| !matches!(item, Out::PlotConfig { .. } | Out::SectionSetup { .. })),
			Some(&Out::FrameMark { ts: 8_000 })
		);
		assert_balanced(&out);
		// the gap itself is behind the skip point, so it emits nothing
		assert!(replay.gap_location(4).is_none());
	}

	/// The function and library of the fixture's one `call_ext` zone, as Tracy
	/// would read them back from the replay.
	fn external_zone_names(replay: &super::Replay<'_>, out: &[Out]) -> (String, String) {
		let location = super::location_id(1, super::KIND_EXTERNAL);
		assert!(
			out.iter()
				.any(|item| matches!(item, Out::Begin { location: at, .. } if *at == location)),
			"no call_ext zone was sent"
		);
		let at = replay.source_location(location).expect("no location");
		(
			replay.string(at.function).unwrap_or_default(),
			replay.string(at.file).unwrap_or_default(),
		)
	}

	#[test]
	fn a_call_ext_zone_is_named_after_its_function() {
		let capture = capture(FIXTURE, "rtracy_v3_call_ext.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_eq!(
			external_zone_names(&replay, &out),
			("file_write".to_owned(), "librust_g".to_owned())
		);
		assert_balanced(&out);
	}

	/// The name record carries no time, so it sits ahead of the first tick and
	/// a replay that starts later has walked past it by the time the zone
	/// shows up.
	#[test]
	fn a_call_ext_name_written_before_the_skip_point_still_names_the_zone() {
		let capture = capture(FIXTURE, "rtracy_v3_call_ext_skip.utracy");
		let mut replay = capture.replay(4, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_eq!(
			external_zone_names(&replay, &out),
			("file_write".to_owned(), "librust_g".to_owned())
		);
	}

	#[test]
	fn a_limit_stops_the_replay_with_no_zone_left_open() {
		let capture = capture(FIXTURE, "rtracy_v3_limit.utracy");
		let mut replay = capture.replay(0, 1).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_eq!(marks(&out), 1);
		assert!(!replay.clean_end);
		assert_balanced(&out);
	}

	/// Every band boundary, as the label Tracy would show for it.
	fn sections(replay: &super::Replay<'_>, out: &[Out]) -> Vec<(u64, u32, String)> {
		out.iter()
			.filter_map(|item| match *item {
				Out::SectionEnter { ts, id, text, .. } => {
					Some((ts, id, replay.string(text).unwrap_or_default()))
				}
				Out::SectionLeave { ts, id } => Some((ts, id, "leave".to_owned())),
				_ => None,
			})
			.collect()
	}

	/// Tracy appends plot samples without sorting, so one that arrives out of
	/// order draws a line back through the graph. The config also has to reach
	/// Tracy before the first sample, or the sample names a plot Tracy has not
	/// heard of.
	#[test]
	fn a_plots_samples_arrive_named_and_in_time_order() {
		let capture = capture(FIXTURE, "rtracy_v3_plots.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		let config_at = out
			.iter()
			.position(|item| matches!(item, Out::PlotConfig { .. }))
			.expect("no plot config");
		let Out::PlotConfig {
			name, format, fill, ..
		} = out[config_at]
		else {
			unreachable!()
		};
		assert_eq!(replay.string(name).as_deref(), Some("tick_usage"));
		// percentage, filled, as the fixture asks for
		assert_eq!((format, fill), (2, 1));

		let samples: Vec<(usize, u64, f64)> = out
			.iter()
			.enumerate()
			.filter_map(|(at, item)| match *item {
				Out::PlotSample {
					ts,
					name: sample,
					value,
				} => {
					assert_eq!(sample, name, "a sample under an unannounced plot");
					Some((at, ts, value))
				}
				_ => None,
			})
			.collect();
		assert_eq!(
			samples.iter().map(|(_, ts, _)| *ts).collect::<Vec<u64>>(),
			[2_060, 9_070]
		);
		assert!(samples[0].0 > config_at, "a sample ahead of its config");
	}

	#[test]
	fn a_section_open_at_the_end_of_the_capture_is_closed() {
		let capture = capture(FIXTURE, "rtracy_v3_sections.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		let setups: Vec<Out> = out
			.iter()
			.filter(|item| matches!(item, Out::SectionSetup { .. }))
			.copied()
			.collect();
		assert_eq!(setups.len(), 1);
		let Out::SectionSetup { category, text } = setups[0] else {
			unreachable!()
		};
		assert_eq!(
			(category, replay.string(text).as_deref()),
			(0, Some("dmeow window"))
		);

		assert_eq!(sections(&replay, &out), [
			(2_050, 0, "warmup".to_owned()),
			(9_050, 0, "leave".to_owned()),
			(9_060, 1, "measure".to_owned()),
			// nothing in the file leaves this one; the end of the capture does
			(10_000, 1, "leave".to_owned()),
		]);
	}

	/// A leave whose enter never went out must be dropped. Tracy files an
	/// unmatched one as pending and silently hands it the next band that reuses
	/// the id, so the band lands on the wrong label rather than failing loudly.
	#[test]
	fn a_skip_past_a_sections_enter_drops_its_leave() {
		let capture = capture(FIXTURE, "rtracy_v3_section_skip.utracy");
		let mut replay = capture.replay(4, u64::MAX).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_eq!(sections(&replay, &out), [
			(9_060, 1, "measure".to_owned()),
			(10_000, 1, "leave".to_owned()),
		]);
	}

	#[test]
	fn a_limit_closes_the_section_it_stops_inside() {
		let capture = capture(FIXTURE, "rtracy_v3_section_limit.utracy");
		let mut replay = capture.replay(0, 1).unwrap();
		let out: Vec<Out> = replay.by_ref().collect();
		assert_eq!(sections(&replay, &out), [
			(2_050, 0, "warmup".to_owned()),
			// the limit stops the replay at tick 2, so the band ends there
			(3_000, 0, "leave".to_owned()),
		]);
	}

	#[test]
	fn a_file_cut_mid_chunk_keeps_every_whole_chunk_before_it() {
		let whole: Vec<Out> = capture(FIXTURE, "rtracy_v3_whole.utracy")
			.replay(0, u64::MAX)
			.unwrap()
			.collect();

		let cut = capture(&FIXTURE[..FIXTURE.len() - 4], "rtracy_v3_cut.utracy");
		let mut replay = cut.replay(0, u64::MAX).unwrap();
		let truncated: Vec<Out> = replay.by_ref().collect();
		assert!(!replay.clean_end, "a cut file has no EndOfCapture");
		assert_eq!(replay.problem(), None, "a short tail is not a bad chunk");
		assert!(
			whole.starts_with(&truncated),
			"not a prefix of the whole run"
		);
		// the last chunk held the cut end, with the recolor and the rename in
		// front of it, plus the four the end of the capture spends closing the
		// worker's build - a switch to its thread, a recolor, a rename and the
		// end itself - plus the leave for the section still open at the stop
		assert_eq!(whole.len() - truncated.len(), 8);
	}

	/// The writer drains sorted by thread, so a run of a compile worker's
	/// records can step backwards in time against the game thread's last one.
	/// The fixture does exactly that - the tick before this run ends at 8_900 -
	/// so a delta read as unsigned, or with the zigzag sign dropped, lands
	/// these in the future instead.
	#[test]
	fn a_backwards_step_between_threads_round_trips() {
		let capture = capture(FIXTURE, "rtracy_v3_backwards.utracy");
		let out: Vec<Out> = capture.replay(0, u64::MAX).unwrap().collect();
		let mut thread = GAME_THREAD;
		let mut worker = Vec::new();
		for item in &out {
			match *item {
				Out::Thread { id } => thread = id,
				Out::Begin { ts, .. } | Out::End { ts } if thread == WORKER => worker.push(ts),
				_ => {}
			}
		}
		assert_eq!(worker, [
			8_300, 8_310, 8_400, 8_400, 8_500, 8_500, 8_550, 8_600, 8_700,
			// the end of the capture closes the build it was still inside
			10_000
		]);
	}

	/// A server's parts end wherever the size limit lands, mid-chunk and even
	/// mid-length-field, so a replay has to read straight across them, from the
	/// start and from a resume offset.
	#[test]
	fn a_split_capture_replays_like_the_whole_one() {
		let whole = capture(FIXTURE, "rtracy_v3_unsplit.utracy");
		let dir = std::env::temp_dir().join("rtracy_v3_split");
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();
		for (number, part) in FIXTURE.chunks(97).enumerate() {
			fs::write(dir.join(format!("a.utracy.{:03}", number + 1)), part).unwrap();
		}
		for opened in ["a.utracy", "a.utracy.001"] {
			let (split, problem) = Capture::open(dir.join(opened)).unwrap();
			assert_eq!(problem, None);
			let replay =
				|capture: &Capture| -> Vec<Out> { capture.replay(0, u64::MAX).unwrap().collect() };
			assert_eq!(replay(&split), replay(&whole));
			for offset in chunk_starts(FIXTURE) {
				let from = |capture: &Capture| -> Vec<u64> {
					super::ChunkStream::open(&capture.path, &capture.header, offset as u64)
						.unwrap()
						.filter_map(|record| record.ts())
						.collect()
				};
				assert_eq!(from(&split), from(&whole));
			}
		}
		let _ = fs::remove_dir_all(dir);
	}

	/// Every delta is measured within its own chunk, so a client resuming at a
	/// chunk boundary rebuilds the same timestamps as one that walked the file
	/// from the start. Get the reset wrong and the resumed run is offset by
	/// whatever the earlier chunks added up to.
	#[test]
	fn resuming_at_a_chunk_boundary_gives_the_same_timestamps() {
		let capture = capture(FIXTURE, "rtracy_v3_resume.utracy");
		let stamps = |offset: u64| -> Vec<u64> {
			super::ChunkStream::open(&capture.path, &capture.header, offset)
				.unwrap()
				.filter_map(|record| record.ts())
				.collect()
		};
		let whole = stamps(capture.header.header_len);
		assert!(!whole.is_empty());

		// every chunk in the file, not just the one a client resumes on: the
		// catalog chunk carries no timestamp, so starting there would agree
		// whether or not the running value is reset
		let starts = chunk_starts(FIXTURE);
		assert_eq!(starts.len(), 3);
		for offset in starts {
			let tail = stamps(offset as u64);
			assert_eq!(
				whole[whole.len() - tail.len()..],
				tail,
				"from chunk at {offset}"
			);
		}
	}

	/// A varint the crate rejects - here a zero written in the 9-byte form it
	/// only uses for huge values - has to take the same path as any other
	/// record this reader cannot read: stop, say so, do not panic.
	#[test]
	fn a_malformed_timestamp_stops_the_replay_without_panicking() {
		let mut raw = vec![super::TAG_ZONE_END];
		raw.extend_from_slice(&[0u8; 9]);
		raw.push(0);
		let compressed = zstd::bulk::compress(&raw, 1).unwrap();

		// in place of the fixture's last chunk, since the EndOfCapture in it
		// would stop the replay before this one is ever read
		let last = *chunk_starts(FIXTURE).last().unwrap();
		let mut bytes = FIXTURE[..last].to_vec();
		// no table: both of its lengths are zero
		for len in [compressed.len(), raw.len(), 0, 0] {
			bytes.extend_from_slice(&(len as u32).to_le_bytes());
		}
		bytes.extend_from_slice(&compressed);

		let capture = capture(&bytes, "rtracy_v3_bad_varint.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		replay.by_ref().for_each(drop);
		assert_eq!(
			replay.problem(),
			Some("a chunk holds a record this reader cannot read")
		);
	}

	#[test]
	fn a_corrupt_chunk_stops_the_replay_and_says_so() {
		let mut bytes = FIXTURE.to_vec();
		// near the end of the last chunk's records, not in its table, which the
		// replay reads past without decompressing
		let last = *chunk_starts(FIXTURE).last().unwrap();
		let records_len = u32::from_le_bytes(FIXTURE[last..last + 4].try_into().unwrap());
		let at = last + 16 + records_len as usize - 4;
		bytes[at] ^= 0xFF;
		let capture = capture(&bytes, "rtracy_v3_corrupt.utracy");
		let mut replay = capture.replay(0, u64::MAX).unwrap();
		replay.by_ref().for_each(drop);
		assert!(!replay.clean_end);
		assert!(
			replay
				.problem()
				.is_some_and(|problem| problem.contains("decompress")),
			"{:?}",
			replay.problem()
		);
	}
}
