//! Ending the processes of a session's Linux sandboxes.
//!
//! A command's processes are the members of its PID namespace, which end with
//! the namespace's first process, so it is enough to end the supervisor that
//! holds the namespace. The supervisor is found by what it can reach, not by
//! its name or parentage: it entered a filesystem that shows the session's
//! private home directory but not the directory that holds it.

use std::{collections::HashSet, fs, io, os::unix::fs::MetadataExt, path::Path, time::Duration};

use libc::pid_t;

use super::sys::{self, Errno, Fd};

/// A process tree growing faster than it is ended is given this many passes.
const MAX_PASSES: usize = 64;
/// How long the kernel may take to end one pass's processes.
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);

type FileId = (u64, u64);

fn file_id(path: &Path) -> io::Result<FileId> {
	fs::metadata(path).map(|metadata| (metadata.dev(), metadata.ino()))
}

/// `directory` as the process `pid` sees it.
fn seen_by(pid: pid_t, directory: &str) -> Option<FileId> {
	file_id(Path::new(&format!("/proc/{pid}/root{directory}"))).ok()
}

fn parent_of(pid: pid_t) -> Option<pid_t> {
	let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
	// The command name before it may contain spaces and parentheses.
	stat.rsplit_once(") ")?.1.split(' ').nth(1)?.parse().ok()
}

fn process_ids() -> io::Result<Vec<pid_t>> {
	let names = fs::read_dir("/proc")?
		.flatten()
		.map(|entry| entry.file_name());
	Ok(names
		.filter_map(|name| name.to_str()?.parse().ok())
		.collect())
}

/// End every process that sees the directory `inside` but not `outside`, and
/// their children; returns how many were signalled. Each is signalled through a
/// descriptor opened before it was examined, so a reused process id is never
/// hit.
pub fn end_confined(inside: &str, outside: &str) -> io::Result<u32> {
	let inside_id = file_id(Path::new(inside))?;
	let outside_id = file_id(Path::new(outside))?;
	let mut signalled = 0;
	for _ in 0..MAX_PASSES {
		let mut confined: HashSet<pid_t> = HashSet::new();
		let mut targets: Vec<Fd> = Vec::new();
		let processes = process_ids()?;
		for pid in &processes {
			let Ok(process) = sys::pidfd_open(*pid, 0) else {
				continue;
			};
			if seen_by(*pid, inside) == Some(inside_id) && seen_by(*pid, outside) != Some(outside_id) {
				confined.insert(*pid);
				targets.push(process);
			}
		}
		if targets.is_empty() {
			return Ok(signalled);
		}
		// The first process of each namespace hides what it sees from everyone.
		for pid in processes.iter().filter(|pid| !confined.contains(pid)) {
			if let Ok(process) = sys::pidfd_open(*pid, 0)
				&& parent_of(*pid).is_some_and(|parent| confined.contains(&parent))
			{
				targets.push(process);
			}
		}
		for target in &targets {
			match sys::pidfd_kill(target.0, libc::SIGKILL) {
				Ok(()) => signalled += 1,
				Err(Errno(libc::ESRCH)) => {},
				Err(Errno(errno)) => return Err(io::Error::from_raw_os_error(errno)),
			}
		}
		for target in &targets {
			let mut poll = libc::pollfd { fd: target.0, events: libc::POLLIN, revents: 0 };
			// SAFETY: poll is one live pollfd.
			unsafe { libc::poll(&raw mut poll, 1, EXIT_TIMEOUT.as_millis() as libc::c_int) };
		}
	}
	Err(io::Error::other("confined processes kept appearing after repeated kills"))
}
