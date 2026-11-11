use bincode::{
	Decode, Encode,
	config::{Configuration, Fixint, LittleEndian},
	de::Decoder,
	enc::{Encoder, write::Writer},
	error::{AllowedEnumVariants::Range, DecodeError, EncodeError},
};
use num_derive::{FromPrimitive, ToPrimitive};
use num_traits::{FromPrimitive, ToPrimitive};
use std::io::Write;

pub const BINCODE_CONFIG: Configuration<LittleEndian, Fixint> = bincode::config::standard()
	.with_little_endian()
	.with_fixed_int_encoding();

// 83 only changed the order a client sends lock events in, and we send none.
pub const PROTOCOL_VERSIONS: std::ops::RangeInclusive<u32> = 82..=83;
pub const PROTOCOL_OFFSET_16BIT: i64 = 1 << 16;
pub const PROTOCOL_OFFSET_32BIT: i64 = (1 << 16) + (1 << 32);
/// What Tracy adds back to the 16-bit length form, so that form starts where
/// the 8-bit one runs out (`ProtocolOffset8Bit`, `TracyProtocol.hpp:158`).
const PROTOCOL_OFFSET_8BIT: usize = 1 << 8;
/// Tracy adds the offset back into a `uint16_t`, so anything longer wraps and
/// is read as a short string instead.
const MAX_SINGLE_STRING: usize = u16::MAX as usize;

#[derive(Debug)]
pub struct U16SizeString<'l>(pub &'l String);

impl Encode for U16SizeString<'_> {
	fn encode<E: Encoder>(&self, encoder: &mut E) -> Result<(), EncodeError> {
		(self.0.len() as u16).encode(encoder)?;
		encoder.writer().write(self.0.as_bytes())?;
		Ok(())
	}
}

/// A string sent inline, which the next message picks up: a zone rename takes
/// it, and so does a message's text. Two forms, because Tracy reads the length
/// as one byte or as two depending on the message type.
#[derive(Debug)]
pub struct SingleString<'l>(pub &'l str);

impl Encode for SingleString<'_> {
	fn encode<E: Encoder>(&self, encoder: &mut E) -> Result<(), EncodeError> {
		let text = cut_to_boundary(self.0, MAX_SINGLE_STRING);
		match u8::try_from(text.len()) {
			Ok(len) => {
				QueryResponseType::SingleStringData8.encode(encoder)?;
				len.encode(encoder)?;
			}
			Err(_) => {
				QueryResponseType::SingleStringData.encode(encoder)?;
				((text.len() - PROTOCOL_OFFSET_8BIT) as u16).encode(encoder)?;
			}
		}
		encoder.writer().write(text.as_bytes())
	}
}

/// Cutting mid-character would hand Tracy bytes that are not UTF-8, so back up
/// to where one starts.
fn cut_to_boundary(text: &str, max: usize) -> &str {
	if text.len() <= max {
		return text;
	}
	let mut at = max;
	while !text.is_char_boundary(at) {
		at -= 1;
	}
	&text[..at]
}

#[derive(Encode, Copy, Clone, Debug)]
pub struct SourceLocation {
	pub name: u64,
	pub function: u64,
	pub file: u64,
	pub line: u32,
	pub color_r: u8,
	pub color_g: u8,
	pub color_b: u8,
}

#[derive(FromPrimitive, ToPrimitive, Copy, Clone, Debug)]
#[repr(u8)]
#[expect(
	clippy::enum_variant_names,
	reason = "Tracy's own names from TracyProtocol.hpp, kept so they grep against upstream"
)]
pub enum HandshakeStatus {
	HandshakePending,
	HandshakeWelcome,
	HandshakeProtocolMismatch,
	HandshakeNotAvailable,
	HandshakeDropped,
}

impl Encode for HandshakeStatus {
	fn encode<E: Encoder>(&self, encoder: &mut E) -> Result<(), EncodeError> {
		self.to_u8().unwrap().encode(encoder)
	}
}

pub struct WriterBox<'l, W: Write>(pub &'l mut W);

impl<W: Write> Writer for WriterBox<'_, W> {
	fn write(&mut self, bytes: &[u8]) -> Result<(), EncodeError> {
		self.0
			.write(bytes)
			.map_err(|e| EncodeError::Io { inner: e, index: 0 })
			.map(|_| ())
	}
}

#[derive(Encode, Debug)]
pub struct NetworkHeader {
	pub multiplier: f64,
	pub init_begin: u64,
	pub init_end: u64,
	pub resolution: u64,
	pub epoch: u64,
	pub exec_time: u64,
	pub process_id: u64,
	pub sampling_period: u64,
	pub flags: u8,
	pub cpu_arch: u8,
	pub cpu_manufacturer: [u8; 12],
	pub cpu_id: u32,
	pub program_name: [u8; 64],
	pub host_info: [u8; 1024],
}

#[derive(Decode, Debug)]
#[allow(dead_code)]
pub struct NetworkQuery {
	pub query_type: ServerQueryType,
	pub pointer: u64,
	pub extra: u32,
}

#[derive(Encode, Debug)]
pub struct NetworkZoneBegin {
	pub query_type: QueryResponseType,
	pub timestamp: i64,
	pub source_location: u64,
}

/// `QueueZoneBeginLean` behind a `ZoneBeginAllocSrcLoc`. Its location is the
/// [`NetworkSourceLocationPayload`] sent just before it, and its time is the
/// plain delta, with none of the offsets the three full forms add back.
#[derive(Encode, Debug)]
pub struct NetworkZoneBeginAlloc {
	pub query_type: QueryResponseType,
	pub timestamp: i64,
}

/// What `Worker::AddSourceLocationPayload` reads: a color as `0xRRGGBB`, a
/// line, then the function and file names, each ended by a zero byte. Tracy
/// matches payloads by content, so the pointer it carries goes unused.
#[derive(Debug)]
pub struct NetworkSourceLocationPayload<'l> {
	pub color: [u8; 3],
	pub line: u32,
	pub function: &'l str,
	pub file: &'l str,
}

/// Far longer than a proc path or a file name, and short enough that the
/// payload's 16-bit length cannot overflow.
const MAX_PAYLOAD_NAME: usize = 8 * 1024;

impl Encode for NetworkSourceLocationPayload<'_> {
	fn encode<E: Encoder>(&self, encoder: &mut E) -> Result<(), EncodeError> {
		let function = cut_to_boundary(self.function, MAX_PAYLOAD_NAME);
		let file = cut_to_boundary(self.file, MAX_PAYLOAD_NAME);
		let [r, g, b] = self.color.map(u32::from);
		let length = 8 + function.len() + 1 + file.len() + 1;
		QueryResponseType::SourceLocationPayload.encode(encoder)?;
		0u64.encode(encoder)?;
		(length as u16).encode(encoder)?;
		((r << 16) | (g << 8) | b).encode(encoder)?;
		self.line.encode(encoder)?;
		encoder.writer().write(function.as_bytes())?;
		0u8.encode(encoder)?;
		encoder.writer().write(file.as_bytes())?;
		0u8.encode(encoder)
	}
}

#[derive(Encode, Debug)]
pub struct NetworkZoneBegin32 {
	pub query_type: QueryResponseType,
	pub timestamp: u32,
	pub source_location: u64,
}

#[derive(Encode, Debug)]
pub struct NetworkZoneBegin16 {
	pub query_type: QueryResponseType,
	pub timestamp: u16,
	pub source_location: u64,
}

#[derive(Encode, Debug)]
pub struct NetworkZoneEnd {
	pub query_type: QueryResponseType,
	pub timestamp: i64,
}

#[derive(Encode, Debug)]
pub struct NetworkZoneEnd32 {
	pub query_type: QueryResponseType,
	pub timestamp: u32,
}

#[derive(Encode, Debug)]
pub struct NetworkZoneEnd16 {
	pub query_type: QueryResponseType,
	pub timestamp: u16,
}

#[derive(Encode, Debug)]
pub struct NetworkZoneColor {
	pub query_type: QueryResponseType,
	pub color_r: u8,
	pub color_g: u8,
	pub color_b: u8,
}

#[derive(Encode, Debug)]
pub struct NetworkFrameMark {
	pub query_type: QueryResponseType,
	pub timestamp: u64,
	pub name: u64,
}

/// A message log line. The color fields really are in this order, and
/// `metadata` packs the severity into its high nibble beside a source of 0,
/// meaning it came from the user rather than from Tracy itself.
#[derive(Encode, Debug)]
pub struct NetworkMessageColor {
	pub query_type: QueryResponseType,
	pub timestamp: i64,
	pub color_b: u8,
	pub color_g: u8,
	pub color_r: u8,
	pub metadata: u8,
}

/// `QueuePlotConfig`, `TracyQueue.hpp:798`. `name` is a pointer Tracy asks
/// about with `ServerQueryPlotName`.
#[derive(Encode, Debug)]
pub struct NetworkPlotConfig {
	pub query_type: QueryResponseType,
	pub name: u64,
	pub plot_type: u8,
	pub step: u8,
	pub fill: u8,
	pub color: u32,
}

/// `QueuePlotDataBase` plus a double, `TracyQueue.hpp:394`. The timestamp is a
/// delta, the same running value zone begins and ends use.
#[derive(Encode, Debug)]
pub struct NetworkPlotData {
	pub query_type: QueryResponseType,
	pub name: u64,
	pub timestamp: i64,
	pub value: f64,
}

/// `QueueSectionSetup`, `TracyQueue.hpp:334`. Its name rides in a
/// [`SingleString`] sent just before it.
#[derive(Encode, Debug)]
pub struct NetworkSectionSetup {
	pub query_type: QueryResponseType,
	pub category: u16,
}

/// `QueueSectionEnter`, `TracyQueue.hpp:315`. Its label rides in a
/// [`SingleString`] sent just before it.
#[derive(Encode, Debug)]
pub struct NetworkSectionEnter {
	pub query_type: QueryResponseType,
	pub timestamp: i64,
	pub id: u32,
	pub category: u16,
}

#[derive(Encode, Debug)]
pub struct NetworkSectionLeave {
	pub query_type: QueryResponseType,
	pub timestamp: i64,
	pub id: u32,
}

#[derive(Encode, Debug)]
pub struct NetworkThreadContext {
	pub query_type: QueryResponseType,
	pub thread_id: u32,
}

#[derive(Encode, Debug)]
pub struct NetworkSourceCode {
	pub query_type: QueryResponseType,
	pub id: u32,
}

/// A source file on its way back to Tracy: the id of the query it answers,
/// then the bytes behind a 32-bit length, which is how `QueueType::SourceCode`
/// is read.
#[derive(Debug)]
pub struct NetworkSourceCodeData<'l> {
	pub id: u64,
	pub source: &'l [u8],
}

impl Encode for NetworkSourceCodeData<'_> {
	fn encode<E: Encoder>(&self, encoder: &mut E) -> Result<(), EncodeError> {
		QueryResponseType::SourceCode.encode(encoder)?;
		self.id.encode(encoder)?;
		(self.source.len() as u32).encode(encoder)?;
		encoder.writer().write(self.source)
	}
}

#[derive(Encode, Debug)]
pub struct NetworkMessageSourceLocation {
	pub query_type: QueryResponseType,
	pub location: SourceLocation,
}

#[derive(Encode, Debug)]
pub struct NetworkMessageString<'l> {
	pub query_type: QueryResponseType,
	pub pointer: u64,
	pub string: U16SizeString<'l>,
}

#[derive(FromPrimitive, ToPrimitive, Debug)]
#[expect(
	clippy::enum_variant_names,
	reason = "Tracy's own names from TracyProtocol.hpp, kept so they grep against upstream"
)]
pub enum ServerQueryType {
	ServerQueryTerminate = 0,
	ServerQueryString,
	ServerQueryThreadString,
	ServerQuerySourceLocation,
	ServerQueryPlotName,
	ServerQueryFrameName,
	ServerQueryParameter,
	ServerQueryFiberName,
	ServerQueryExternalName,
	// Items above are high priority. Split order must be preserved. See
	// IsQueryPrio().
	ServerQueryDisconnect,
	ServerQueryCallstackFrame,
	ServerQuerySymbol,
	ServerQuerySymbolCode,
	ServerQuerySourceCode,
	ServerQueryDataTransfer,
	ServerQueryDataTransferPart,
}

bincode::impl_borrow_decode!(ServerQueryType);
impl<Context> Decode<Context> for ServerQueryType {
	fn decode<D: Decoder<Context = Context>>(decoder: &mut D) -> Result<Self, DecodeError> {
		let byte = u8::decode(decoder)?;
		match ServerQueryType::from_u8(byte) {
			None => {
				const MAX_VALUE: u32 = ServerQueryType::ServerQueryDataTransferPart as u32;
				Err(DecodeError::UnexpectedVariant {
					type_name: "ServerQueryType",
					allowed: &Range {
						min: 0,
						max: MAX_VALUE,
					},
					found: byte.into(),
				})
			}
			Some(val) => Ok(val),
		}
	}
}

#[derive(FromPrimitive, ToPrimitive, Debug)]
pub enum QueryResponseType {
	ZoneText = 0,
	ZoneName,
	Message,
	MessageColor,
	MessageCallstack,
	MessageColorCallstack,
	MessageAppInfo,
	ZoneBeginAllocSrcLoc,
	ZoneBeginAllocSrcLocCallstack,
	CallstackSerial,
	Callstack,
	CallstackAlloc,
	CallstackSample,
	CallstackSample32,
	CallstackSample16,
	CallstackSampleContextSwitch,
	CallstackSampleContextSwitch32,
	CallstackSampleContextSwitch16,
	FrameImage,
	ZoneBegin,
	ZoneBegin32,
	ZoneBegin16,
	ZoneBeginCallstack,
	ZoneBeginCallstack32,
	ZoneBeginCallstack16,
	ZoneEnd,
	ZoneEnd32,
	ZoneEnd16,
	LockWait,
	LockObtain,
	LockRelease,
	LockSharedWait,
	LockSharedObtain,
	LockSharedRelease,
	LockName,
	MemAlloc,
	MemAllocNamed,
	MemFree,
	MemFreeNamed,
	MemAllocCallstack,
	MemAllocCallstackNamed,
	MemFreeCallstack,
	MemFreeCallstackNamed,
	MemDiscard,
	MemDiscardCallstack,
	GpuZoneBegin,
	GpuZoneBeginCallstack,
	GpuZoneBeginAllocSrcLoc,
	GpuZoneBeginAllocSrcLocCallstack,
	GpuZoneEnd,
	GpuZoneBeginSerial,
	GpuZoneBeginCallstackSerial,
	GpuZoneBeginAllocSrcLocSerial,
	GpuZoneBeginAllocSrcLocCallstackSerial,
	GpuZoneEndSerial,
	PlotDataInt,
	PlotDataFloat,
	PlotDataDouble,
	ContextSwitch,
	ThreadWakeup,
	GpuTime,
	GpuContextName,
	GpuAnnotationName,
	CallstackFrameSize,
	SymbolInformation,
	ExternalNameMetadata,
	SymbolCodeMetadata,
	SourceCodeMetadata,
	FiberEnter,
	FiberLeave,
	SectionEnter,
	SectionLeave,
	SectionSetup,
	Terminate,
	KeepAlive,
	ThreadContext,
	GpuCalibration,
	GpuTimeSync,
	Crash,
	CrashReport,
	ZoneValidation,
	ZoneColor,
	ZoneValue,
	FrameMarkMsg,
	FrameMarkMsgStart,
	FrameMarkMsgEnd,
	FrameVsync,
	SourceLocation,
	LockAnnounce,
	LockTerminate,
	LockMark,
	MessageLiteral,
	MessageLiteralColor,
	MessageLiteralCallstack,
	MessageLiteralColorCallstack,
	GpuNewContext,
	CallstackFrame,
	SysTimeReport,
	SysPowerReport,
	TidToPid,
	HwSampleCpuCycle,
	HwSampleInstructionRetired,
	HwSampleCacheReference,
	HwSampleCacheMiss,
	HwSampleBranchRetired,
	HwSampleBranchMiss,
	PlotConfig,
	ParamSetup,
	AckServerQueryNoop,
	AckSourceCodeNotAvailable,
	AckSymbolCodeNotAvailable,
	CpuTopology,
	SingleStringData,
	SecondStringData,
	SingleStringData8,
	SecondStringData8,
	MemNamePayload,
	ThreadGroupHint,
	GpuZoneAnnotation,
	StringData,
	ThreadName,
	PlotName,
	SourceLocationPayload,
	CallstackPayload,
	CallstackAllocPayload,
	FrameName,
	FrameImageData,
	ExternalName,
	ExternalThreadName,
	SymbolCode,
	SourceCode,
	FiberName,
	NumTypes,
}

impl Encode for QueryResponseType {
	fn encode<E: Encoder>(&self, encoder: &mut E) -> Result<(), EncodeError> {
		self.to_u8().unwrap().encode(encoder)
	}
}
