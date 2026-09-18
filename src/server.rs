use std::{
	io::{BufReader, BufWriter, ErrorKind, Write},
	net::{Shutdown, TcpStream},
	thread::sleep,
	time::Duration,
};

use bincode::{Encode, de::read::Reader, error::DecodeError::Io};
use lz4::block::compress;

use crate::{
	structs::{
		BINCODE_CONFIG, HandshakeStatus, NetworkFrameMark, NetworkHeader,
		NetworkMessageSourceLocation, NetworkMessageString, NetworkQuery, NetworkSourceCode,
		NetworkThreadContext, NetworkZoneBegin, NetworkZoneBegin16, NetworkZoneBegin32,
		NetworkZoneColor, NetworkZoneEnd, NetworkZoneEnd16, NetworkZoneEnd32,
		PROTOCOL_OFFSET_16BIT, PROTOCOL_OFFSET_32BIT, PROTOCOL_VERSION, QueryResponseType,
		ServerQueryType, U16SizeString, WriterBox,
	},
	v3,
};

/// The socket half of a client: buffering, compression, Tracy's delta
/// timestamps, and the query loop.
struct Wire<'l> {
	socket: &'l TcpStream,
	reader: BufReader<&'l TcpStream>,
	writer: BufWriter<&'l TcpStream>,
	encoder: WriterBox<'l, Vec<u8>>,
	timestamp: i64,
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
					self.send_message(NetworkSourceCode {
						query_type: QueryResponseType::AckSourceCodeNotAvailable,
						id: request.pointer as u32,
					})?;
				}
				ServerQueryType::ServerQueryDataTransfer
				| ServerQueryType::ServerQueryDataTransferPart => {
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
	if version != PROTOCOL_VERSION {
		writer
			.write(&[HandshakeStatus::HandshakeProtocolMismatch as u8])
			.map_err(|e| format!("{e}"))?;
		return Err(format!(
			"Invalid client version, expected {PROTOCOL_VERSION}, got {version}"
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
			v3::Out::Begin { ts, location } => wire.send_zone_begin(ts as i64, location)?,
			v3::Out::End { ts } => wire.send_zone_end(ts as i64)?,
			v3::Out::Color { rgb } => wire.send_message(NetworkZoneColor {
				query_type: QueryResponseType::ZoneColor,
				color_r: rgb[0],
				color_g: rgb[1],
				color_b: rgb[2],
			})?,
			v3::Out::FrameMark { ts } => wire.send_message(NetworkFrameMark {
				query_type: QueryResponseType::FrameMarkMsg,
				timestamp: ts,
				name: 0,
			})?,
			v3::Out::Thread { id } => wire.send_thread(id)?,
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
