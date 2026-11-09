//! Reads a capture that byond-tracy split into `x.utracy.001`, `.002`, ... as
//! if it were the one file those parts were cut from.
//!
//! Hand-written because the job is a few dozen lines and the crates for it
//! (`multi-readers`, `split-file-reader`) have almost no users.

use std::{
	ffi::OsString,
	fs::File,
	io::{self, Read, Seek, SeekFrom},
	path::{Path, PathBuf},
};

/// Where the parts of `path` are. `path` can name the capture without its
/// number, or any one part. A file with no parts beside it is its own only
/// part.
pub fn part_paths(path: &Path) -> Vec<PathBuf> {
	let numbered = path
		.extension()
		.is_some_and(|ext| ext.len() == 3 && ext.as_encoded_bytes().iter().all(u8::is_ascii_digit));
	let base = if numbered {
		path.with_extension("")
	} else {
		path.to_owned()
	};
	if !numbered && path.exists() {
		return vec![path.to_owned()];
	}
	let parts: Vec<PathBuf> = (1..)
		.map(|part| {
			let mut name = OsString::from(&base);
			name.push(format!(".{part:03}"));
			PathBuf::from(name)
		})
		.take_while(|part| part.exists())
		.collect();
	if parts.is_empty() {
		vec![path.to_owned()]
	} else {
		parts
	}
}

pub struct Parts {
	files: Vec<File>,
	/// Where each part ends in the joined stream.
	ends: Vec<u64>,
	at: u64,
	/// The part whose own cursor is already at `at`, so a read inside it needs
	/// no seek.
	positioned: Option<usize>,
}

impl Parts {
	pub fn open(path: &Path) -> io::Result<Self> {
		let mut files = Vec::new();
		let mut ends = Vec::new();
		let mut total = 0;
		for part in part_paths(path) {
			let file = File::open(part)?;
			total += file.metadata()?.len();
			files.push(file);
			ends.push(total);
		}
		Ok(Self {
			files,
			ends,
			at: 0,
			positioned: None,
		})
	}
}

impl Read for Parts {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		let part = self.ends.partition_point(|&end| end <= self.at);
		let Some(&end) = self.ends.get(part) else {
			return Ok(0);
		};
		let file = &mut self.files[part];
		if self.positioned != Some(part) {
			let start = if part == 0 { 0 } else { self.ends[part - 1] };
			file.seek(SeekFrom::Start(self.at - start))?;
			self.positioned = Some(part);
		}
		let room = usize::try_from(end - self.at).unwrap_or(usize::MAX);
		let take = buf.len().min(room);
		let read = file.read(&mut buf[..take])?;
		self.at += read as u64;
		Ok(read)
	}
}

impl Seek for Parts {
	fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
		let (from, delta) = match to {
			SeekFrom::Start(at) => (at, 0),
			SeekFrom::Current(delta) => (self.at, delta),
			SeekFrom::End(delta) => (self.ends.last().copied().unwrap_or(0), delta),
		};
		self.at = from.checked_add_signed(delta).ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::InvalidInput,
				"seek to before the start of the capture",
			)
		})?;
		self.positioned = None;
		Ok(self.at)
	}
}

#[cfg(test)]
mod tests {
	use std::{env, fs, process};

	use super::*;

	fn scratch(name: &str) -> PathBuf {
		let dir = env::temp_dir().join(format!("rtracy_parts_{}_{name}", process::id()));
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();
		dir
	}

	/// Parts of 7, 7 and 3 bytes, read through every way a chunk reader moves.
	#[test]
	fn parts_read_and_seek_like_the_joined_file() {
		let dir = scratch("joined");
		let whole: Vec<u8> = (0..17).collect();
		let base = dir.join("a.utracy");
		for (number, bytes) in [(1, &whole[..7]), (2, &whole[7..14]), (3, &whole[14..])] {
			fs::write(dir.join(format!("a.utracy.{number:03}")), bytes).unwrap();
		}

		for opened in [base.clone(), dir.join("a.utracy.002")] {
			let mut parts = Parts::open(&opened).unwrap();
			let mut all = Vec::new();
			parts.read_to_end(&mut all).unwrap();
			assert_eq!(all, whole);

			let mut buf = [0u8; 6];
			parts.seek(SeekFrom::Start(5)).unwrap();
			parts.read_exact(&mut buf).unwrap();
			assert_eq!(buf, whole[5..11]);
			parts.seek(SeekFrom::Current(2)).unwrap();
			parts.read_exact(&mut buf[..3]).unwrap();
			assert_eq!(buf[..3], whole[13..16]);
			parts.seek(SeekFrom::End(-2)).unwrap();
			let mut tail = Vec::new();
			parts.read_to_end(&mut tail).unwrap();
			assert_eq!(tail, whole[15..]);
		}
		let _ = fs::remove_dir_all(dir);
	}

	#[test]
	fn a_plain_file_is_its_own_only_part() {
		let dir = scratch("plain");
		let path = dir.join("a.utracy");
		fs::write(&path, b"whole").unwrap();
		assert_eq!(part_paths(&path), vec![path.clone()]);
		let _ = fs::remove_dir_all(dir);
	}
}
