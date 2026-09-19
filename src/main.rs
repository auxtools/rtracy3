mod server;
mod structs;
mod v3;

use std::{
	net::{SocketAddr, TcpListener},
	path::PathBuf,
	thread,
};

use clap::Parser;

use crate::server::handle_client;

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

	/// Checkout the capture's `.dm` paths are relative to, so clicking a zone
	/// in Tracy opens its source
	#[arg(short = 'r', long)]
	source_root: Option<PathBuf>,

	/// Put each sleeping proc's wake-ups on a Tracy row of its own, named after
	/// the proc, instead of leaving them among everything else that ran between
	/// naps
	#[arg(long)]
	fibers: bool,
}

fn main() {
	let args = CliArgs::parse();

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
	// leaked alongside the capture, since each client gets its own thread
	let source_root = args
		.source_root
		.map(|root| &*Box::leak(root.into_boxed_path()));
	let (skip, limit) = (u64::from(args.skip), u64::from(args.limit));
	let fibers = args.fibers;
	listen(args.port, |stream| {
		let replay = match capture.replay(skip, limit, fibers) {
			Ok(replay) => replay,
			Err(err) => {
				println!("Could not reopen the capture: {err}");
				return;
			}
		};
		thread::spawn(move || {
			if let Err(msg) = handle_client(stream, &capture.header, replay, source_root) {
				println!("Client disconnected with error: {msg}");
			}
		});
	});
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
