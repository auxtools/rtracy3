mod parts;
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
	/// Utracy snapshot file. For a capture split into `.001`, `.002`, ...
	/// parts, give the name without the number or any one part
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

	/// Send every zone of a proc under its bare name, without ` [resumed]`,
	/// ` [jit]`, ` [error]` and the like, so the proc has one row in Tracy's
	/// statistics. Zone colors still tell them apart, except ` [restart]`,
	/// which has none
	#[arg(long)]
	plain_names: bool,
}

fn main() {
	let args = CliArgs::parse();

	let (mut capture, problem) = match v3::Capture::open(PathBuf::from(&args.file)) {
		Ok(opened) => opened,
		Err(msg) => {
			println!("{msg}");
			return;
		}
	};
	capture.plain_names = args.plain_names;
	let parts = parts::part_paths(&capture.path).len();
	if parts > 1 {
		println!("Reading {parts} parts as one capture");
	}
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
		match (header.dmeow_linked, header.dmeow_build()) {
			(true, Some(build)) => format!(" linked into {build}"),
			(true, None) => " linked into dmeow".to_owned(),
			(false, _) => String::new(),
		}
	);
	println!("Found {} procs", capture.catalog.procs());
	if let Some(problem) = problem {
		println!("Capture is damaged before the first zone: {problem}");
	}

	let (skip, limit) = (u64::from(args.skip), u64::from(args.limit));
	println!("Adding up each proc's time...");
	match capture.share_cheapest_locations(skip, limit, v3::LOCATION_BUDGET, v3::PAYLOAD_BUDGET) {
		Ok(v3::Shared {
			allocated: 0,
			locations: 0,
			..
		}) => {}
		Ok(shared) => {
			if shared.allocated > 0 {
				println!(
					"Tracy holds about 32,000 zone names in one list and 32,000 in another, so \
					 the {} that took the least time past the first list go in the second. Each \
					 costs extra data per zone.",
					shared.allocated
				);
			}
			if shared.locations > 0 {
				println!(
					"That is not enough: the {} that took the least time here share an \"other \
					 procs\" row in its Statistics window. That is {} zones and {:.3} seconds, \
					 and each zone still shows its own name on the timeline.",
					shared.locations,
					shared.zones,
					shared.ticks as f64 * capture.header.ns_per_tsc / 1e9
				);
			}
		}
		Err(err) => {
			println!("Could not add up the capture's zones: {err}");
			return;
		}
	}

	let capture = &*Box::leak(Box::new(capture));
	// leaked alongside the capture, since each client gets its own thread
	let source_root = args
		.source_root
		.map(|root| &*Box::leak(root.into_boxed_path()));
	listen(args.port, |stream| {
		let replay = match capture.replay(skip, limit) {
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
