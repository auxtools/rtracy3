use std::{
	fs,
	io::{BufReader, BufWriter, ErrorKind, Write},
	net::{Shutdown, TcpStream},
	path::{Component, Path, PathBuf},
	thread::sleep,
	time::Duration,
};

use bincode::{Encode, de::read::Reader, error::DecodeError::Io};
use lz4::block::compress;

use crate::{
	structs::{
		BINCODE_CONFIG, HandshakeStatus, NetworkFrameMark, NetworkHeader, NetworkMessageColor,
		NetworkMessageSourceLocation, NetworkMessageString, NetworkPlotConfig, NetworkPlotData,
		NetworkQuery, NetworkSectionEnter, NetworkSectionLeave, NetworkSectionSetup,
		NetworkSourceCode, NetworkSourceCodeData, NetworkSourceLocationPayload,
		NetworkThreadContext, NetworkZoneBegin, NetworkZoneBegin16, NetworkZoneBegin32,
		NetworkZoneBeginAlloc, NetworkZoneColor, NetworkZoneEnd, NetworkZoneEnd16,
		NetworkZoneEnd32, PROTOCOL_OFFSET_16BIT, PROTOCOL_OFFSET_32BIT, PROTOCOL_VERSIONS,
		QueryResponseType, ServerQueryType, SingleString, U16SizeString, WriterBox,
	},
	v3,
};

/// Tracy decompresses each frame it receives into a buffer this big, so a
/// message that pushes one past it is dropped along with everything sharing
/// the frame. Its own client refuses a source file at `TargetFrameSize - 16`.
const MAX_SOURCE_BYTES: u64 = 262_144 - 16;
/// A file name, in pieces of 12 bytes. Real ones are well under this; the cap
/// only stops a nonsense length from making rtracy reserve a lot of memory.
const MAX_TRANSFER: usize = 4 * 1024;

/// The socket half of a client: buffering, compression, Tracy's delta
/// timestamps, and the query loop.
struct Wire<'l> {
	socket: &'l TcpStream,
	reader: BufReader<&'l TcpStream>,
	writer: BufWriter<&'l TcpStream>,
	encoder: WriterBox<'l, Vec<u8>>,
	timestamp: i64,
	/// Where the `.dm` files live, when the capture is being replayed against
	/// a checkout. Without it every source query is answered "not available".
	source_root: Option<&'l Path>,
	/// Tracy sends the file name it wants a few bytes at a time, ahead of the
	/// query that asks for the file.
	transfer: Vec<u8>,
	transfer_wanted: usize,
}

/// Where a file name from Tracy lands under the source root, or `None` when it
/// would reach outside it. The names come from the capture, so nothing here
/// gets to decide they are trustworthy.
fn under_root(root: &Path, name: &str) -> Option<PathBuf> {
	let relative = Path::new(name);
	// `Path::join` throws the root away when the right-hand side is absolute,
	// so this has to refuse before joining rather than check the result
	if relative.is_absolute() || relative.has_root() {
		return None;
	}
	if relative
		.components()
		.any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
	{
		return None;
	}
	Some(root.join(relative))
}

/// `None` when the file is missing, unreadable, outside the root, or too big
/// to survive the trip.
fn source_file(root: &Path, name: &str) -> Option<Vec<u8>> {
	let path = under_root(root, name)?;
	if fs::metadata(&path).ok()?.len() >= MAX_SOURCE_BYTES {
		println!("{} is too big to send to Tracy", path.display());
		return None;
	}
	fs::read(&path).ok()
}

impl Wire<'_> {
	// funky varint timestamp shit. don't think about it too hard.
	fn send_zone_begin(&mut self, timestamp: i64, source_location: u64) -> Result<(), String> {
		let dt = timestamp - self.timestamp;
		self.timestamp = timestamp;
		match dt {
			..0 => self.send_message(NetworkZoneBegin {
				query_type: QueryResponseType::ZoneBegin,
				timestamp: dt,
				source_location,
			}),
			0..PROTOCOL_OFFSET_16BIT => self.send_message(NetworkZoneBegin16 {
				query_type: QueryResponseType::ZoneBegin16,
				timestamp: dt as u16,
				source_location,
			}),
			PROTOCOL_OFFSET_16BIT..PROTOCOL_OFFSET_32BIT => self.send_message(NetworkZoneBegin32 {
				query_type: QueryResponseType::ZoneBegin32,
				timestamp: (dt - PROTOCOL_OFFSET_16BIT) as u32,
				source_location,
			}),
			_ => self.send_message(NetworkZoneBegin {
				query_type: QueryResponseType::ZoneBegin,
				timestamp: dt - PROTOCOL_OFFSET_32BIT,
				source_location,
			}),
		}
	}

	/// A zone whose location Tracy gets by value, in a payload sent ahead of
	/// the begin, instead of asking for it. Tracy files these in a list
	/// apart from the static source locations, so they do not count against
	/// that limit.
	fn send_alloc_zone_begin(
		&mut self,
		replay: &v3::Replay<'_>,
		timestamp: i64,
		location: u64,
	) -> Result<(), String> {
		let at = replay.source_location(location).ok_or_else(|| {
			format!("zone location {location} has no source location to send as a payload")
		})?;
		let function = replay.string(at.function).unwrap_or_default();
		let file = replay.string(at.file).unwrap_or_default();
		self.send_message(NetworkSourceLocationPayload {
			color: [at.color_r, at.color_g, at.color_b],
			line: at.line,
			function: &function,
			file: &file,
		})?;
		let timestamp = self.delta(timestamp);
		self.send_message(NetworkZoneBeginAlloc {
			query_type: QueryResponseType::ZoneBeginAllocSrcLoc,
			timestamp,
		})
	}

	/// Plot samples and sections both take their time as a delta against
	/// the same running value zones use (`RefTime( m_refTimeThread, ... )` in
	/// tracy 0.14), and none of them has a 16- or 32-bit compact form, so the
	/// delta goes out whole with no protocol offset added back.
	fn delta(&mut self, timestamp: i64) -> i64 {
		let dt = timestamp - self.timestamp;
		self.timestamp = timestamp;
		dt
	}

	fn send_zone_end(&mut self, timestamp: i64) -> Result<(), String> {
		let dt = timestamp - self.timestamp;
		self.timestamp = timestamp;
		match dt {
			..0 => self.send_message(NetworkZoneEnd {
				query_type: QueryResponseType::ZoneEnd,
				timestamp: dt,
			}),
			0..PROTOCOL_OFFSET_16BIT => self.send_message(NetworkZoneEnd16 {
				query_type: QueryResponseType::ZoneEnd16,
				timestamp: dt as u16,
			}),
			PROTOCOL_OFFSET_16BIT..PROTOCOL_OFFSET_32BIT => self.send_message(NetworkZoneEnd32 {
				query_type: QueryResponseType::ZoneEnd32,
				timestamp: (dt - PROTOCOL_OFFSET_16BIT) as u32,
			}),
			_ => self.send_message(NetworkZoneEnd {
				query_type: QueryResponseType::ZoneEnd,
				timestamp: dt - PROTOCOL_OFFSET_32BIT,
			}),
		}
	}

	/// Tracy resets its running timestamp when it switches threads
	/// (`Worker::ProcessThreadContext` in tracy 0.14), so the next zone's delta
	/// has to be against zero rather than against the last thread's event.
	fn send_thread(&mut self, thread_id: u32) -> Result<(), String> {
		self.timestamp = 0;
		self.send_message(NetworkThreadContext {
			query_type: QueryResponseType::ThreadContext,
			thread_id,
		})
	}

	fn send_message<W: Encode>(&mut self, message: W) -> Result<(), String> {
		if self.encoder.0.len() > 250 * 1024 {
			self.flush_buffer()?
		}
		bincode::encode_into_writer(message, &mut self.encoder, BINCODE_CONFIG).unwrap();
		Ok(())
	}

	fn flush_buffer(&mut self) -> Result<(), String> {
		if self.encoder.0.is_empty() {
			return Ok(());
		}
		self.socket
			.set_nonblocking(false)
			.map_err(|e| format!("{e}"))?;
		let result =
			compress(self.encoder.0.as_slice(), None, false).map_err(|e| format!("{e}"))?;
		self.writer
			.write(&u32::to_le_bytes(result.len() as u32))
			.map_err(|e| format!("{e}"))?;
		self.writer
			.write(result.as_slice())
			.map_err(|e| format!("{e}"))?;
		self.writer.flush().map_err(|e| format!("{e}"))?;
		self.encoder.0.clear();
		self.socket
			.set_nonblocking(true)
			.map_err(|e| format!("{e}"))?;
		Ok(())
	}

	/// Answers everything the client is currently asking for. `false` once it
	/// has hung up or asked to terminate.
	fn drain_queries(&mut self, replay: &v3::Replay<'_>) -> Result<bool, String> {
		loop {
			let mut buffer = [0u8; 13];
			let result = self.reader.read(&mut buffer);
			if let Err(Io { inner, additional }) = &result {
				if inner.kind() == ErrorKind::WouldBlock && *additional == 13 {
					break;
				}
				if inner.kind() == ErrorKind::UnexpectedEof {
					return Ok(false);
				}
			}
			result.map_err(|e| format!("{e}"))?;
			let request: NetworkQuery = bincode::decode_from_slice(&buffer, BINCODE_CONFIG)
				.unwrap()
				.0;
			match request.query_type {
				ServerQueryType::ServerQueryTerminate => {
					return Ok(false);
				}
				ServerQueryType::ServerQueryString => {
					let string = replay
						.string(request.pointer)
						.unwrap_or_else(|| "Unkn".into());

					self.send_message(NetworkMessageString {
						query_type: QueryResponseType::StringData,
						pointer: request.pointer,
						string: U16SizeString(&string),
					})?;
				}
				ServerQueryType::ServerQueryThreadString => {
					let name = replay.thread_name(request.pointer as u32).to_owned();
					self.send_message(NetworkMessageString {
						query_type: QueryResponseType::ThreadName,
						pointer: request.pointer,
						string: U16SizeString(&name),
					})?;
				}
				// A plot is named by the pointer it was announced under, so
				// this answers out of the same string table a zone name does.
				ServerQueryType::ServerQueryPlotName => {
					let name = replay
						.string(request.pointer)
						.unwrap_or_else(|| "Unkn".into());
					self.send_message(NetworkMessageString {
						query_type: QueryResponseType::PlotName,
						pointer: request.pointer,
						string: U16SizeString(&name),
					})?;
				}
				ServerQueryType::ServerQuerySourceLocation => {
					let Some(location) = replay.source_location(request.pointer) else {
						println!("Unknown source location {}", request.pointer);
						continue;
					};

					self.send_message(NetworkMessageSourceLocation {
						query_type: QueryResponseType::SourceLocation,
						location,
					})?;
				}
				ServerQueryType::ServerQuerySymbolCode => {
					self.send_message(QueryResponseType::AckSymbolCodeNotAvailable)?;
				}
				ServerQueryType::ServerQuerySourceCode => {
					let name = String::from_utf8_lossy(
						self.transfer.split(|byte| *byte == 0).next().unwrap_or(&[]),
					)
					.into_owned();
					match self.source_root.and_then(|root| source_file(root, &name)) {
						Some(source) => {
							// `send_message` only flushes a buffer that is
							// already big, and then appends however much it
							// was handed, so a file on top of a nearly full
							// one would push the frame past what Tracy
							// decompresses it into
							self.flush_buffer()?;
							self.send_message(NetworkSourceCodeData {
								id: request.pointer,
								source: &source,
							})?;
						}
						None => self.send_message(NetworkSourceCode {
							query_type: QueryResponseType::AckSourceCodeNotAvailable,
							id: request.pointer as u32,
						})?,
					}
				}
				ServerQueryType::ServerQueryDataTransfer => {
					self.transfer.clear();
					self.transfer_wanted = (request.pointer as usize).min(MAX_TRANSFER);
					self.send_message(QueryResponseType::AckServerQueryNoop)?;
				}
				ServerQueryType::ServerQueryDataTransferPart => {
					self.transfer
						.extend_from_slice(&request.pointer.to_le_bytes());
					self.transfer
						.extend_from_slice(&request.extra.to_le_bytes());
					self.transfer.truncate(self.transfer_wanted);
					self.send_message(QueryResponseType::AckServerQueryNoop)?;
				}
				_ => {
					println!("Unknown request {:?}", request.query_type)
				}
			};
		}
		self.flush_buffer()?;
		Ok(true)
	}

	/// Everything is sent, so hang around while Tracy resolves the names it has
	/// not asked about yet. It only asks once it has parsed the zones, so
	/// cutting this short leaves every name in the trace reading `???`.
	fn wait_out_queries(&mut self, replay: &v3::Replay<'_>) -> Result<(), String> {
		self.flush_buffer()?;
		const PATIENCE: Duration = Duration::from_secs(20);
		let step = Duration::from_millis(10);
		println!(
			"Sending done, wait {} seconds to handle queries",
			PATIENCE.as_secs()
		);
		for _ in 0..PATIENCE.div_duration_f64(step) as u32 {
			if !self.drain_queries(replay)? {
				return Ok(());
			}
			sleep(step);
		}
		Ok(())
	}
}

fn handshake(
	stream: &TcpStream,
	header: NetworkHeader,
) -> Result<(BufReader<&TcpStream>, BufWriter<&TcpStream>), String> {
	let mut reader = BufReader::new(stream);
	let mut writer = BufWriter::new(stream);

	let mut client_name = [0u8; 8];
	reader.read(&mut client_name).map_err(|e| format!("{e}"))?;
	if std::str::from_utf8(&client_name).unwrap() != "TracyPrf" {
		return Err(format!(
			"Invalid client, expected \"TracyPrf\", got {}",
			std::str::from_utf8(&client_name).unwrap()
		));
	}
	let version: u32 =
		bincode::decode_from_reader(&mut reader, BINCODE_CONFIG).map_err(|e| format!("{e}"))?;
	if !PROTOCOL_VERSIONS.contains(&version) {
		writer
			.write(&[HandshakeStatus::HandshakeProtocolMismatch as u8])
			.map_err(|e| format!("{e}"))?;
		return Err(format!(
			"Invalid client version, expected {}..={}, got {version}",
			PROTOCOL_VERSIONS.start(),
			PROTOCOL_VERSIONS.end()
		));
	}

	writer
		.write(&[HandshakeStatus::HandshakeWelcome as u8])
		.map_err(|e| format!("{e}"))?;
	writer.flush().map_err(|e| format!("{e}"))?;
	bincode::encode_into_writer(header, WriterBox(&mut writer), BINCODE_CONFIG)
		.map_err(|e| format!("{e}"))?;
	writer.flush().map_err(|e| format!("{e}"))?;
	Ok((reader, writer))
}

pub fn handle_client(
	stream: TcpStream,
	header: &v3::Header,
	mut replay: v3::Replay<'_>,
	source_root: Option<&Path>,
) -> Result<(), String> {
	let (reader, writer) = handshake(
		&stream,
		v3::network_header(header, replay.catalog().first_ts),
	)?;

	let mut buffer = Vec::new();
	let mut wire = Wire {
		socket: &stream,
		reader,
		writer,
		encoder: WriterBox(&mut buffer),
		timestamp: 0,
		source_root,
		transfer: Vec::new(),
		transfer_wanted: 0,
	};
	wire.socket
		.set_nonblocking(true)
		.map_err(|e| format!("{e}"))?;
	// Tracy has to be told whose zones it is looking at before the first one.
	// The replay only sends a switch when the thread changes, so it counts on
	// starting here, on BYOND's own thread.
	wire.send_thread(v3::GAME_THREAD)?;

	let mut sent: u64 = 0;
	while let Some(out) = replay.next() {
		match out {
			v3::Out::Begin {
				ts,
				location,
				alloc: false,
			} => wire.send_zone_begin(ts as i64, location)?,
			v3::Out::Begin {
				ts,
				location,
				alloc: true,
			} => wire.send_alloc_zone_begin(&replay, ts as i64, location)?,
			v3::Out::End { ts } => wire.send_zone_end(ts as i64)?,
			v3::Out::Color { rgb } => wire.send_message(NetworkZoneColor {
				query_type: QueryResponseType::ZoneColor,
				color_r: rgb[0],
				color_g: rgb[1],
				color_b: rgb[2],
			})?,
			v3::Out::Name { location, reason } => {
				// nothing to rename it to, so leave it under its own name
				if let Some(label) = replay.zone_label(location, reason) {
					wire.send_message(SingleString(&label))?;
					wire.send_message(QueryResponseType::ZoneName)?;
				}
			}
			v3::Out::Message {
				ts,
				pointer,
				rgb,
				severity,
			} => {
				let text = replay.string(pointer).unwrap_or_default();
				wire.send_message(SingleString(&text))?;
				// absolute, unlike a zone: Tracy reads a message's timestamp
				// whole, so routing this through the delta bookkeeping would
				// move every zone after it
				wire.send_message(NetworkMessageColor {
					query_type: QueryResponseType::MessageColor,
					timestamp: ts as i64,
					color_b: rgb[2],
					color_g: rgb[1],
					color_r: rgb[0],
					metadata: severity << 4,
				})?;
			}
			v3::Out::FrameMark { ts } => wire.send_message(NetworkFrameMark {
				query_type: QueryResponseType::FrameMarkMsg,
				timestamp: ts,
				name: 0,
			})?,
			v3::Out::Thread { id } => wire.send_thread(id)?,
			v3::Out::PlotConfig {
				name,
				format,
				steps,
				fill,
				color,
			} => wire.send_message(NetworkPlotConfig {
				query_type: QueryResponseType::PlotConfig,
				name,
				plot_type: format,
				step: steps,
				fill,
				color,
			})?,
			v3::Out::PlotSample { ts, name, value } => {
				let timestamp = wire.delta(ts as i64);
				wire.send_message(NetworkPlotData {
					query_type: QueryResponseType::PlotDataDouble,
					name,
					timestamp,
					value,
				})?;
			}
			v3::Out::SectionSetup { category, text } => {
				let name = replay.string(text).unwrap_or_default();
				wire.send_message(SingleString(&name))?;
				wire.send_message(NetworkSectionSetup {
					query_type: QueryResponseType::SectionSetup,
					category,
				})?;
			}
			v3::Out::SectionEnter {
				ts,
				id,
				category,
				text,
			} => {
				let label = replay.string(text).unwrap_or_default();
				wire.send_message(SingleString(&label))?;
				let timestamp = wire.delta(ts as i64);
				wire.send_message(NetworkSectionEnter {
					query_type: QueryResponseType::SectionEnter,
					timestamp,
					id,
					category,
				})?;
			}
			v3::Out::SectionLeave { ts, id } => {
				let timestamp = wire.delta(ts as i64);
				wire.send_message(NetworkSectionLeave {
					query_type: QueryResponseType::SectionLeave,
					timestamp,
					id,
				})?;
			}
		}
		sent += 1;
		if sent.is_multiple_of(10000) {
			wire.flush_buffer()?;
			wire.drain_queries(&replay)?;
		}
	}
	if let Some(problem) = replay.problem() {
		println!("Capture is damaged: {problem}");
	}
	if replay.clean_end {
		println!(
			"Reached end of capture: {sent} events over {} ticks",
			replay.frame
		);
	} else {
		println!(
			"Capture has no end-of-capture record, so it was cut short. Recovered {sent} events \
			 over {} ticks",
			replay.frame
		);
	}

	wire.wait_out_queries(&replay)?;
	stream
		.shutdown(Shutdown::Both)
		.map_err(|e| format!("{e}"))?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::{fs, path::Path};

	use super::{MAX_SOURCE_BYTES, source_file, under_root};

	/// The file names come out of the capture, and a capture is a file someone
	/// hands you. None of these may resolve to something outside the root.
	#[test]
	fn a_name_that_reaches_outside_the_root_is_refused() {
		let root = Path::new("C:/checkout");
		assert_eq!(
			under_root(root, "code/gas.dm"),
			Some(root.join("code/gas.dm"))
		);
		for name in ["../../secrets.txt", "code/../../secrets.txt", "/etc/passwd"] {
			assert_eq!(under_root(root, name), None, "{name} resolved");
		}
		// a drive letter is only a drive on windows. anywhere else it's one odd
		// file name, which is fine as long as it stays under the root
		let drive = under_root(root, "C:\\Windows\\win.ini");
		if cfg!(windows) {
			assert_eq!(drive, None);
		} else {
			assert!(drive.unwrap().starts_with(root));
		}
	}

	/// A file over the limit poisons the whole compressed frame it rides in,
	/// taking unrelated messages with it, so it has to be refused rather than
	/// sent and hoped for.
	#[test]
	fn a_file_at_the_size_limit_is_refused() {
		let root = std::env::temp_dir().join("rtracy_source_limit");
		fs::create_dir_all(&root).unwrap();
		let big = vec![b'x'; MAX_SOURCE_BYTES as usize];
		fs::write(root.join("big.dm"), &big).unwrap();
		fs::write(root.join("ok.dm"), &big[..big.len() - 1]).unwrap();
		assert_eq!(source_file(&root, "big.dm"), None);
		assert_eq!(
			source_file(&root, "ok.dm").map(|it| it.len()),
			Some(big.len() - 1)
		);
		assert_eq!(source_file(&root, "missing.dm"), None);
	}
}
