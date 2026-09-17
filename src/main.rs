mod reader;
mod server;
mod structs;
mod v3;

use std::{
	collections::HashMap,
	io::{SeekFrom, prelude::*},
	net::{SocketAddr, TcpListener},
	path::PathBuf,
	str, thread,
};

use clap::Parser;

use crate::{
	server::{handle_client, handle_client_v3},
	structs::{
		BINCODE_CONFIG, SourceLocation, UTracyHeader, UTracyMagic, UTracySourceLocation,
		UtracyFormat,
	},
};

const FILE_SIGNATURE: u64 = 0x6D64796361727475;

#[derive(Parser)]
struct CliArgs {
	/// Utracy snapshot file
	file: String,

	/// Port on which server will be run
	#[arg(short, long, default_value_t = 8086)]
	port: u16,

	/// Amount of frames to skip from snapshot begin
	#[arg(short, long, default_value_t = 0)]
	skip: u32,

	/// Limit amount of frames to be streamed
	#[arg(short, long, default_value_t = u32::MAX)]
	limit: u32,

	/// Utracy file format. Ignored for version 3, which compresses itself
	#[arg(short, long, value_enum, default_value_t = UtracyFormat::Auto)]
	format: UtracyFormat,
}

fn main() {
	let args = CliArgs::parse();

	let mut file_reader = reader::ReadWrapper::open(&args.file, args.format);
	let magic: UTracyMagic = bincode::decode_from_reader(&mut file_reader, BINCODE_CONFIG).unwrap();
	if magic.signature != FILE_SIGNATURE {
		println!(
			"Wrong utracy file signature, expected \"{FILE_SIGNATURE}\" got \"{}\"",
			magic.signature
		);
		return;
	}

	match magic.version {
		2 => {
			file_reader.rewind().unwrap();
			serve_v2(&args, file_reader);
		}
		v3::VERSION => {
			drop(file_reader);
			serve_v3(&args);
		}
		other => println!("Wrong utracy file version, expected 2 or 3, got {other}"),
	}
}

fn listen(port: u16, mut connected: impl FnMut(std::net::TcpStream)) {
	let listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).unwrap();
	println!("Server listening on port {port}");
	for stream in listener.incoming() {
		match stream {
			Ok(stream) => {
				println!("New connection: {}", stream.peer_addr().unwrap());
				connected(stream);
			}
			Err(e) => println!("Network error: {e}"),
		}
	}
}

/// Version 3 is `crates/byond_tracy`'s format: chunked, with the proc table in
/// the body rather than a fixed block after the header.
fn serve_v3(args: &CliArgs) {
	let (capture, problem) = match v3::Capture::open(PathBuf::from(&args.file)) {
		Ok(opened) => opened,
		Err(msg) => {
			println!("{msg}");
			return;
		}
	};
	let header = &capture.header;
	println!(
		"Captured process: DreamDaemon {}.{} on {}, by byond_tracy {}{}",
		header.byond_version,
		header.byond_build,
		if header.platform == 0 {
			"Windows"
		} else {
			"Linux"
		},
		header.profiler_version,
		if header.dmeow_linked {
			" linked into dmeow"
		} else {
			""
		}
	);
	println!("Found {} procs", capture.catalog.procs());
	if let Some(problem) = problem {
		println!("Capture is damaged before the first zone: {problem}");
	}

	let capture = &*Box::leak(Box::new(capture));
	let (skip, limit) = (u64::from(args.skip), u64::from(args.limit));
	listen(args.port, |stream| {
		let replay = match capture.replay(skip, limit) {
			Ok(replay) => replay,
			Err(err) => {
				println!("Could not reopen the capture: {err}");
				return;
			}
		};
		thread::spawn(move || {
			if let Err(msg) = handle_client_v3(stream, &capture.header, replay) {
				println!("Client disconnected with error: {msg}");
			}
		});
	});
}

fn serve_v2(args: &CliArgs, mut file_reader: reader::ReadWrapper<'static>) {
	let header: UTracyHeader =
		bincode::decode_from_reader(&mut file_reader, BINCODE_CONFIG).unwrap();

	let location_count: u32 =
		bincode::decode_from_reader(&mut file_reader, BINCODE_CONFIG).unwrap();
	println!(
		"Captured process: {}",
		str::from_utf8(&header.program_name).unwrap()
	);

	println!("Found {location_count} source locations");
	let mut locations = Vec::<SourceLocation>::with_capacity(location_count as usize);
	let mut strings = HashMap::<u64, String>::new();
	strings.insert(0, "".into());

	for i in 0..location_count {
		let location: UTracySourceLocation =
			bincode::decode_from_reader(&mut file_reader, BINCODE_CONFIG).unwrap();

		let mut name_string = location.name.get_hash();
		while strings
			.get(&name_string)
			.is_some_and(|t| t != &location.name.0)
		{
			name_string += 1;
		}
		strings.insert(name_string, location.name.0);

		let mut function_string = location.function.get_hash();
		while strings
			.get(&function_string)
			.is_some_and(|t| t != &location.function.0)
		{
			function_string += 1;
		}
		strings.insert(function_string, location.function.0);

		let mut file_string = location.file.get_hash();
		while strings
			.get(&file_string)
			.is_some_and(|t| t != &location.file.0)
		{
			file_string += 1;
		}
		strings.insert(file_string, location.file.0);

		locations.insert(i as usize, SourceLocation {
			name: name_string,
			function: function_string,
			file: file_string,
			line: location.line,
			color_r: location.color[0],
			color_g: location.color[1],
			color_b: location.color[2],
		});
	}

	let events_position = file_reader.stream_position().unwrap();

	// shared, not `&mut`: every connection reads the same tables, and an `&mut`
	// cannot be handed to more than one thread
	let header_ref = &*Box::leak(Box::new(header));
	let locations_ref = &*Box::leak(Box::new(locations));
	let strings_ref = &*Box::leak(Box::new(strings));
	let file_name_ref: &'static str = args.file.clone().leak();
	let (skip_frames, limit_frames) = (args.skip, args.limit);
	let format = args.format;

	listen(args.port, |stream| {
		let mut file_reader = reader::ReadWrapper::open(file_name_ref, format);
		file_reader.seek(SeekFrom::Start(events_position)).unwrap();
		thread::spawn(move || {
			if let Err(msg) = handle_client(
				stream,
				header_ref,
				locations_ref,
				strings_ref,
				file_reader,
				skip_frames,
				limit_frames,
			) {
				println!("Client disconnected with error: {msg}");
			}
		});
	});
}
