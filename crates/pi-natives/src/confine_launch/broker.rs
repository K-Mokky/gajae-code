//! The broker: opens files and changes names for a confined program.
//!
//! The kernel stops a confined thread at each call the filter hands over and
//! wakes a broker process, which carries the call out and returns the result.
//! The broker shares the program's mount and user namespaces, so a path leads
//! it nowhere the program could not go, but it lives outside the program's PID
//! namespace, where the program can neither see nor signal it.
//!
//! The path is read from the program once and resolved here one component at a
//! time into descriptors. The rules are checked against those descriptors and
//! the operation uses them, so neither a rewritten argument nor a directory
//! swapped for a link in between leads anywhere that was not checked. A
//! component the rules protect cannot itself be renamed by the program.
//!
//! This code runs in a forked copy of a multi-threaded process: it keeps its
//! buffers on the stack and neither allocates nor panics.

use std::{
	ffi::CStr,
	mem, ptr,
	sync::atomic::{AtomicBool, Ordering},
};

use libc::{c_char, c_int, c_long};

use super::{
	filter::{FCHMODAT2, Network},
	names::{self, Protection},
	sys::{self, Errno, Fd, SysResult, check},
};

const PATH_BUFFER: usize = libc::PATH_MAX as usize;
/// Holds a link target joined with the rest of the path that led to it.
const PENDING_BUFFER: usize = 2 * PATH_BUFFER;
const MAX_LINKS: usize = 40;
/// How often a creation that another process keeps racing is tried again.
const MAX_CREATE_ATTEMPTS: usize = 16;
/// Inode of the root directory of every procfs.
const PROC_ROOT_INODE: libc::ino_t = 1;

/// What the broker enforces, fixed before the program starts.
pub struct Policy<'a> {
	/// The shared directories, by path.
	pub shared:      &'a [std::ffi::CString],
	pub network:     Network,
	/// IPv4 name servers, in network byte order, reachable on port 53 even when
	/// they are on this host.
	pub nameservers: &'a [u32],
	/// The host's `/proc`, through which the broker reaches the calling thread.
	pub host_proc:   c_int,
	/// The root directory of the sandbox.
	pub root:        c_int,
	/// The ids of the sandbox's own mounts.
	pub mounts:      &'a [u64],
	/// Whether the program runs as the host's root user, whose private files
	/// beneath [`SYSTEM_DIRECTORIES`] it must not read.
	pub as_root:     bool,
	/// Paths that stay readable once `started` is set, besides the shared ones.
	pub readable:    &'a [std::ffi::CString],
	/// Set, in memory all brokers share, when the program opens
	/// [`STARTED_PATH`]. `None` when nothing is readable only to start.
	pub started:     Option<&'a AtomicBool>,
	/// An open file on which every broker of the session's sandboxes takes a
	/// lock before it changes where a path can lead, and before a path must not
	/// change.
	pub lock:        Option<Fd>,
}

/// Opening this path tells the broker that the program has loaded its code.
pub const STARTED_PATH: &CStr = c"/.gjc-confine-started";
/// What that open returns: an error no other open gives.
pub const STARTED_ERRNO: c_int = libc::ECANCELED;

const SYSTEM_DIRECTORIES: [&[u8]; 11] = [
	b"/bin", b"/etc", b"/lib", b"/lib32", b"/lib64", b"/libx32", b"/opt", b"/proc", b"/sbin",
	b"/usr", b"/var",
];
/// The sandbox's own writable memory filesystem.
const OWN_MEMORY: &[u8] = b"/dev/shm";

/// One system call the filter handed over.
struct Call {
	id:   u64,
	/// The calling thread, as numbered outside the PID namespace.
	tid:  libc::pid_t,
	nr:   c_long,
	args: [u64; 6],
}

enum Reply {
	Value(i64),
	/// A descriptor to install in the program, close-on-exec or not.
	Descriptor(Fd, bool),
	/// A helper process answers, once this end of its pipe is closed.
	Deferred(Fd),
}

const NOTIF_RECV: u64 = 0xc050_2100;
const NOTIF_SEND: u64 = 0xc018_2101;
const NOTIF_ID_VALID: u64 = 0x4008_2102;
const NOTIF_ADDFD: u64 = 0x4018_2103;
/// The kernel's own error for a call that a signal interrupted. The program
/// never sees it: the call starts over or returns `EINTR`, as the signal's
/// action says.
const ERESTARTSYS: c_int = 512;

/// Linux 6.6 and later: run the broker on the CPU of the thread that waits for
/// it. Without it every call wakes an idle CPU twice.
const NOTIF_SET_FLAGS: u64 = 0x4008_2104;
const SYNC_WAKE_UP: u64 = 1;

/// Room for the kernel's `struct seccomp_notif`, which may grow.
const NOTIFICATION_WORDS: usize = 64;

/// Whether this kernel's notification fits the broker's buffer.
pub fn notification_fits() -> bool {
	let mut sizes = [0u16; 3];
	// SAFETY: sizes is a writable struct seccomp_notif_sizes.
	let result = unsafe {
		libc::syscall(libc::SYS_seccomp, libc::SECCOMP_GET_NOTIF_SIZES, 0, sizes.as_mut_ptr())
	};
	result == 0
		&& usize::from(sizes[0]) <= NOTIFICATION_WORDS * 8
		&& usize::from(sizes[1]) == mem::size_of::<libc::seccomp_notif_resp>()
}

/// Answer calls from `listener` until no confined process is left.
pub fn serve(listener: c_int, policy: &Policy) -> ! {
	// SAFETY: plain integer arguments. An older kernel refuses, which only costs
	// time.
	unsafe { libc::ioctl(listener, NOTIF_SET_FLAGS as _, SYNC_WAKE_UP) };
	loop {
		let mut notification = [0u64; NOTIFICATION_WORDS];
		// SAFETY: the buffer is zeroed, aligned, and at least as large as the kernel's
		// structure (checked by notification_fits).
		let received = unsafe { libc::ioctl(listener, NOTIF_RECV as _, notification.as_mut_ptr()) };
		if received != 0 {
			match sys::errno() {
				// The calling thread died, or a signal arrived here.
				Errno(libc::ENOENT | libc::EINTR) => {
					if hung_up(listener) {
						sys::exit(0);
					}
					continue;
				},
				_ => sys::exit(1),
			}
		}
		// SAFETY: the kernel filled the buffer with a seccomp_notif, whose alignment
		// is that of u64.
		let notification = unsafe { &*notification.as_ptr().cast::<libc::seccomp_notif>() };
		let call = Call {
			id:   notification.id,
			tid:  notification.pid as libc::pid_t,
			nr:   c_long::from(notification.data.nr),
			args: notification.data.args,
		};
		let broker = Broker { listener, policy };
		let reply = broker.handle(&call);
		broker.answer(&call, reply);
	}
}

fn hung_up(listener: c_int) -> bool {
	let mut poll = libc::pollfd { fd: listener, events: 0, revents: 0 };
	// SAFETY: poll is one live pollfd.
	unsafe { libc::poll(&raw mut poll, 1, 0) > 0 && poll.revents & libc::POLLHUP != 0 }
}

struct Broker<'a> {
	listener: c_int,
	policy:   &'a Policy<'a>,
}

/// Where a path leads: the directory its last component is looked up in, that
/// component, and what it names now.
struct Resolved {
	parent:     Fd,
	/// NUL-terminated, with any trailing slash. `.` when the path has no last
	/// component of its own.
	name:       [u8; NAME_BUFFER],
	/// `O_PATH` descriptor of the file, when it exists.
	target:     Option<Fd>,
	/// Whether the path leads through a link of `/proc`, which only the calling
	/// program can follow.
	by_process: bool,
}

/// `NAME_MAX`, a trailing slash, and a NUL.
const NAME_BUFFER: usize = 257;

impl Resolved {
	fn name(&self) -> &CStr {
		sys::c_path(&self.name)
	}

	fn trailing_slash(&self) -> bool {
		self.name().to_bytes().last() == Some(&b'/')
	}

	fn bare_name(&self) -> &[u8] {
		let name = self.name().to_bytes();
		name.strip_suffix(b"/").unwrap_or(name)
	}
}

/// Numbers from `/proc/<tid>/status`.
#[derive(Default)]
struct ThreadStatus {
	umask:      libc::mode_t,
	/// Process and thread id as numbered inside the PID namespace.
	inner_tgid: i64,
	inner_tid:  i64,
	/// Process id outside the PID namespace.
	tgid:       libc::pid_t,
	/// Signals waiting for the thread and for its process, and those it blocks.
	pending:    [u64; 2],
	blocked:    u64,
}

/// [`libc::AT_FDCWD`] as a system-call argument.
const CWD: u64 = libc::AT_FDCWD as u32 as u64;
const NOFOLLOW: c_int = libc::AT_SYMLINK_NOFOLLOW;

/// The descriptor argument of a system call; the kernel reads its low 32 bits.
const fn descriptor(argument: u64) -> c_int {
	argument as u32 as c_int
}

impl Broker<'_> {
	fn answer(&self, call: &Call, reply: SysResult<Reply>) {
		if let Ok(outcome) = self.outcome(call, reply) {
			self.send(call, outcome);
		}
	}

	/// The value and the error a reply returns, or `Err` when a helper answers.
	/// Installs its descriptor in the program and closes it here first: a file
	/// the program closes must not stay open, and locked, in this process.
	fn outcome(&self, call: &Call, reply: SysResult<Reply>) -> Result<(i64, i32), ()> {
		let (fd, close_on_exec) = match reply {
			Ok(Reply::Deferred(held)) => {
				drop(held);
				return Err(());
			},
			Ok(Reply::Value(value)) => return Ok((value, 0)),
			Err(Errno(errno)) => return Ok((0, -errno)),
			Ok(Reply::Descriptor(fd, close_on_exec)) => (fd, close_on_exec),
		};
		let addfd = libc::seccomp_notif_addfd {
			id:          call.id,
			flags:       0,
			srcfd:       fd.0 as u32,
			newfd:       0,
			newfd_flags: if close_on_exec {
				libc::O_CLOEXEC as u32
			} else {
				0
			},
		};
		// SAFETY: addfd is a live seccomp_notif_addfd.
		let installed = unsafe { libc::ioctl(self.listener, NOTIF_ADDFD as _, &raw const addfd) };
		if installed >= 0 {
			Ok((i64::from(installed), 0))
		} else {
			// The program's descriptor table is full, or the call is gone.
			Ok((0, -sys::errno().0))
		}
	}

	fn send(&self, call: &Call, (value, error): (i64, i32)) {
		let response = libc::seccomp_notif_resp { id: call.id, val: value, error, flags: 0 };
		// SAFETY: response is a live seccomp_notif_resp. A failure means the call is
		// gone.
		unsafe { libc::ioctl(self.listener, NOTIF_SEND as _, &raw const response) };
	}

	fn handle(&self, call: &Call) -> SysResult<Reply> {
		let a = &call.args;
		#[cfg(target_arch = "x86_64")]
		let cwd = libc::AT_FDCWD;
		match call.nr {
			libc::SYS_openat => {
				self.open(call, descriptor(a[0]), a[1], a[2] as c_int, a[3] as libc::mode_t)
			},
			libc::SYS_mkdirat => self.mkdir(call, descriptor(a[0]), a[1], a[2] as libc::mode_t),
			libc::SYS_mknodat => self.mknod(call, descriptor(a[0]), a[1], a[2] as libc::mode_t, a[3]),
			libc::SYS_symlinkat => self.symlink(call, a[0], descriptor(a[1]), a[2]),
			libc::SYS_linkat => {
				self.link(call, descriptor(a[0]), a[1], descriptor(a[2]), a[3], a[4] as c_int)
			},
			libc::SYS_unlinkat => self.unlink(call, descriptor(a[0]), a[1], a[2] as c_int),
			RENAMEAT => self.rename(call, descriptor(a[0]), a[1], descriptor(a[2]), a[3], 0),
			libc::SYS_renameat2 => {
				self.rename(call, descriptor(a[0]), a[1], descriptor(a[2]), a[3], a[4] as u32)
			},
			libc::SYS_truncate => self.truncate(call, a[0], a[1] as i64),
			libc::SYS_bind | libc::SYS_connect => self.address_call(call),
			libc::SYS_listen => self.listen(call),
			libc::SYS_fchmod => self.chmod(&self.metadata_descriptor(call, a[0])?, a[1]),
			libc::SYS_fchmodat => self.chmod(&self.metadata_path(call, a[0], a[1], 0)?, a[2]),
			FCHMODAT2 => self.chmod(&self.metadata_path(call, a[0], a[1], a[3] as c_int)?, a[2]),
			libc::SYS_fchown => change_owner(&self.metadata_descriptor(call, a[0])?, a[1], a[2]),
			libc::SYS_fchownat => {
				change_owner(&self.metadata_path(call, a[0], a[1], a[4] as c_int)?, a[2], a[3])
			},
			libc::SYS_utimensat if a[1] == 0 => {
				let times = read_times(call, a[2], TimeFormat::Nanoseconds)?;
				set_times(&self.metadata_descriptor(call, a[0])?, times.as_ref())
			},
			libc::SYS_utimensat => {
				let times = read_times(call, a[2], TimeFormat::Nanoseconds)?;
				set_times(&self.metadata_path(call, a[0], a[1], a[3] as c_int)?, times.as_ref())
			},
			libc::SYS_setxattr => self.set_attribute(call, &self.metadata_path(call, CWD, a[0], 0)?),
			libc::SYS_lsetxattr => {
				self.set_attribute(call, &self.metadata_path(call, CWD, a[0], NOFOLLOW)?)
			},
			libc::SYS_fsetxattr => self.set_attribute(call, &self.metadata_descriptor(call, a[0])?),
			libc::SYS_removexattr => {
				self.remove_attribute(call, &self.metadata_path(call, CWD, a[0], 0)?)
			},
			libc::SYS_lremovexattr => {
				self.remove_attribute(call, &self.metadata_path(call, CWD, a[0], NOFOLLOW)?)
			},
			libc::SYS_fremovexattr => {
				self.remove_attribute(call, &self.metadata_descriptor(call, a[0])?)
			},
			libc::SYS_inotify_add_watch => self.watch(call, descriptor(a[0]), a[1], a[2] as u32),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_open => self.open(call, cwd, a[0], a[1] as c_int, a[2] as libc::mode_t),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_creat => {
				let flags = libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC;
				self.open(call, cwd, a[0], flags, a[1] as libc::mode_t)
			},
			#[cfg(target_arch = "x86_64")]
			libc::SYS_mkdir => self.mkdir(call, cwd, a[0], a[1] as libc::mode_t),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_mknod => self.mknod(call, cwd, a[0], a[1] as libc::mode_t, a[2]),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_symlink => self.symlink(call, a[0], cwd, a[1]),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_link => self.link(call, cwd, a[0], cwd, a[1], 0),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_unlink => self.unlink(call, cwd, a[0], 0),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_rmdir => self.unlink(call, cwd, a[0], libc::AT_REMOVEDIR),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_rename => self.rename(call, cwd, a[0], cwd, a[1], 0),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_chmod => self.chmod(&self.metadata_path(call, CWD, a[0], 0)?, a[1]),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_chown => change_owner(&self.metadata_path(call, CWD, a[0], 0)?, a[1], a[2]),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_lchown => change_owner(&self.metadata_path(call, CWD, a[0], NOFOLLOW)?, a[1], a[2]),
			#[cfg(target_arch = "x86_64")]
			libc::SYS_utime => {
				let times = read_times(call, a[1], TimeFormat::Seconds)?;
				set_times(&self.metadata_path(call, CWD, a[0], 0)?, times.as_ref())
			},
			#[cfg(target_arch = "x86_64")]
			libc::SYS_utimes => {
				let times = read_times(call, a[1], TimeFormat::Microseconds)?;
				set_times(&self.metadata_path(call, CWD, a[0], 0)?, times.as_ref())
			},
			#[cfg(target_arch = "x86_64")]
			libc::SYS_futimesat if a[1] == 0 => {
				let times = read_times(call, a[2], TimeFormat::Microseconds)?;
				set_times(&self.metadata_descriptor(call, a[0])?, times.as_ref())
			},
			#[cfg(target_arch = "x86_64")]
			libc::SYS_futimesat => {
				let times = read_times(call, a[2], TimeFormat::Microseconds)?;
				set_times(&self.metadata_path(call, a[0], a[1], 0)?, times.as_ref())
			},
			_ => Err(Errno(libc::ENOSYS)),
		}
	}

	/// Fail when the calling thread is gone, whose id another may have by now.
	/// Checked after reading anything through that id.
	fn still_waiting(&self, call: &Call) -> SysResult<()> {
		let id = call.id;
		// SAFETY: id is a live u64.
		check(c_long::from(unsafe { libc::ioctl(self.listener, NOTIF_ID_VALID as _, &raw const id) }))
			.map(drop)
	}

	/// Copy the path at `address`, and its length without the NUL.
	fn read_path(&self, call: &Call, address: u64, buffer: &mut [u8]) -> SysResult<usize> {
		let mut length = 0;
		while length < buffer.len() {
			// Within one page a read is all or nothing.
			let from = address.wrapping_add(length as u64);
			let page_rest = 4096 - (from as usize & 4095);
			let end = (length + page_rest).min(buffer.len());
			let read = read_memory(call, from, &mut buffer[length..end])?;
			if read == 0 {
				return Err(Errno(libc::EFAULT));
			}
			if let Some(nul) = buffer[length..length + read]
				.iter()
				.position(|byte| *byte == 0)
			{
				self.still_waiting(call)?;
				return Ok(length + nul);
			}
			length += read;
		}
		Err(Errno(libc::ENAMETOOLONG))
	}

	fn status(&self, call: &Call) -> SysResult<ThreadStatus> {
		let path = sys::number_path::<32>(b"", i64::from(call.tid), b"/status");
		let file = sys::openat(self.policy.host_proc, sys::c_path(&path), libc::O_RDONLY, 0)?;
		let mut text = [0u8; 4096];
		let length = sys::read(file.0, &mut text)?;
		let mut status = ThreadStatus::default();
		for line in text[..length].split(|byte| *byte == b'\n') {
			let last = line
				.rsplit(|byte| *byte == b'\t')
				.next()
				.unwrap_or_default();
			let decimal = || parse_number(last, 10);
			if line.starts_with(b"Umask:") {
				status.umask = parse_number(last, 8) as libc::mode_t;
			} else if line.starts_with(b"Tgid:") {
				status.tgid = decimal() as libc::pid_t;
			} else if line.starts_with(b"NStgid:") {
				status.inner_tgid = decimal();
			} else if line.starts_with(b"NSpid:") {
				status.inner_tid = decimal();
			} else if line.starts_with(b"SigPnd:") {
				status.pending[0] = parse_signals(last);
			} else if line.starts_with(b"ShdPnd:") {
				status.pending[1] = parse_signals(last);
			} else if line.starts_with(b"SigBlk:") {
				status.blocked = parse_signals(last);
			}
		}
		self.still_waiting(call)?;
		Ok(status)
	}

	/// The directory (or file) a relative path of the calling program starts at.
	fn base(&self, call: &Call, dirfd: c_int) -> SysResult<Fd> {
		let tid = i64::from(call.tid);
		let path = if dirfd == libc::AT_FDCWD {
			sys::number_path::<48>(b"", tid, b"/cwd")
		} else if dirfd < 0 {
			return Err(Errno(libc::EBADF));
		} else {
			let suffix = sys::number_path::<24>(b"/fd/", i64::from(dirfd), b"");
			sys::number_path::<48>(b"", tid, sys::c_path(&suffix).to_bytes())
		};
		let base = sys::openat(self.policy.host_proc, sys::c_path(&path), libc::O_PATH, 0).map_err(
			|error| {
				if error == Errno(libc::ENOENT) && dirfd >= 0 {
					Errno(libc::EBADF)
				} else {
					error
				}
			},
		)?;
		self.still_waiting(call)?;
		self.require_own(&base)?;
		Ok(base)
	}

	/// Refuse a file that is on none of the sandbox's own mounts. A program can
	/// be handed such a descriptor by another sandbox, or inherit one, and the
	/// path the kernel reports for it is not one the rules can be checked
	/// against. What has no name anywhere is exempt.
	fn require_own(&self, file: &Fd) -> SysResult<()> {
		if self.policy.mounts.contains(&sys::mount_id(file.0)?) || is_nameless(file)? {
			Ok(())
		} else {
			Err(Errno(libc::EACCES))
		}
	}

	/// Resolve `path`, following a link in its last component only with
	/// `follow`.
	fn resolve(&self, call: &Call, dirfd: c_int, path: &[u8], follow: bool) -> SysResult<Resolved> {
		if path.is_empty() {
			return Err(Errno(libc::ENOENT));
		}
		let start = if path[0] == b'/' {
			self.root()?
		} else {
			self.base(call, dirfd)?
		};
		self.resolve_from(call, start, path, follow)
	}

	/// The same, for a path that is not empty and starts at `start`.
	fn resolve_from(
		&self,
		call: &Call,
		start_directory: Fd,
		path: &[u8],
		follow: bool,
	) -> SysResult<Resolved> {
		let mut pending = [0u8; PENDING_BUFFER];
		pending[..path.len()].copy_from_slice(path);
		let (mut start, mut end) = (0usize, path.len());
		let (mut links, mut by_process) = (0, false);
		let mut current = start_directory;
		loop {
			while start < end && pending[start] == b'/' {
				start += 1;
			}
			let rest = &pending[start..end];
			let length = rest
				.iter()
				.position(|byte| *byte == b'/')
				.unwrap_or(rest.len());
			let last = rest[length..].iter().all(|byte| *byte == b'/');
			let trailing_slash = last && length < rest.len();
			let name = &rest[..length];
			if length > libc::NAME_MAX as usize {
				return Err(Errno(libc::ENAMETOOLONG));
			}
			let mut component = [0u8; NAME_BUFFER];
			component[..length].copy_from_slice(name);
			if name.is_empty() || name == b"." || name == b".." {
				if name == b".." {
					current = sys::openat(
						current.0,
						c"..",
						libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
						0,
					)?;
				} else if !name.is_empty() {
					// `file/.` is an error, as is anything else beneath a file.
					sys::openat(current.0, c".", libc::O_PATH | libc::O_DIRECTORY, 0)?;
				}
				start += length;
				if last {
					// The path ends at a directory reached without naming it here.
					let parent = sys::openat(current.0, c".", libc::O_PATH | libc::O_DIRECTORY, 0)?;
					let mut dot = [0u8; NAME_BUFFER];
					dot[0] = b'.';
					return Ok(Resolved { parent, name: dot, target: Some(current), by_process });
				}
				continue;
			}
			let next = match sys::openat(
				current.0,
				sys::c_path(&component),
				libc::O_PATH | libc::O_NOFOLLOW,
				0,
			) {
				Ok(next) => next,
				Err(Errno(libc::ENOENT)) if last => {
					if trailing_slash {
						component[length] = b'/';
					}
					return Ok(Resolved { parent: current, name: component, target: None, by_process });
				},
				Err(error) => return Err(error),
			};
			let is_link = sys::fstat(next.0)?.st_mode & libc::S_IFMT == libc::S_IFLNK;
			// A trailing slash follows the link too, as the kernel does for opens; the
			// name operations never look at the target.
			if is_link && (!last || follow || trailing_slash) {
				links += 1;
				if links > MAX_LINKS {
					return Err(Errno(libc::ELOOP));
				}
				by_process |= sys::is_procfs(current.0);
				let mut text = [0u8; PATH_BUFFER];
				match self.follow_link(call, &current, sys::c_path(&component), &mut text)? {
					Link::Jump(target) => {
						if last {
							if trailing_slash {
								component[length] = b'/';
							}
							return Ok(Resolved {
								parent: current,
								name: component,
								target: Some(target),
								by_process,
							});
						}
						current = target;
						start += length;
					},
					Link::Text(target_length) => {
						// The target, then what followed the link.
						let tail = start + length..end;
						let tail_length = tail.len();
						if target_length == 0 {
							return Err(Errno(libc::ENOENT));
						}
						if target_length + tail_length > PENDING_BUFFER {
							return Err(Errno(libc::ENAMETOOLONG));
						}
						pending.copy_within(tail, target_length);
						pending[..target_length].copy_from_slice(&text[..target_length]);
						start = 0;
						end = target_length + tail_length;
						if pending[0] == b'/' {
							current = self.root()?;
						}
					},
				}
				continue;
			}
			if last {
				if trailing_slash {
					component[length] = b'/';
				}
				return Ok(Resolved {
					parent: current,
					name: component,
					target: Some(next),
					by_process,
				});
			}
			current = next;
			start += length;
		}
	}

	fn root(&self) -> SysResult<Fd> {
		sys::openat(self.policy.root, c".", libc::O_PATH | libc::O_DIRECTORY, 0)
	}

	/// Follow the link `name` in `directory`. The links of a process in `/proc`
	/// lead to an object rather than a path. `/proc/self` names whichever
	/// process asks, which here must be the calling one.
	fn follow_link(
		&self,
		call: &Call,
		directory: &Fd,
		name: &CStr,
		text: &mut [u8; PATH_BUFFER],
	) -> SysResult<Link> {
		if sys::is_procfs(directory.0) {
			if sys::fstat(directory.0)?.st_ino != PROC_ROOT_INODE {
				let target = sys::openat(directory.0, name, libc::O_PATH, 0)?;
				self.require_own(&target)?;
				return Ok(Link::Jump(target));
			}
			if name == c"self" || name == c"thread-self" {
				let status = self.status(call)?;
				let own = if name == c"self" {
					sys::number_path::<64>(b"", status.inner_tgid, b"")
				} else {
					let task = sys::number_path::<32>(b"/task/", status.inner_tid, b"");
					sys::number_path::<64>(b"", status.inner_tgid, sys::c_path(&task).to_bytes())
				};
				let own = sys::c_path(&own).to_bytes();
				text[..own.len()].copy_from_slice(own);
				return Ok(Link::Text(own.len()));
			}
		}
		let length = sys::readlinkat(directory.0, name, text)?;
		if length == text.len() {
			Err(Errno(libc::ENAMETOOLONG))
		} else {
			Ok(Link::Text(length))
		}
	}

	/// Write the path the kernel reports for the file open as `fd` to `path`.
	fn path_of(&self, fd: &Fd, path: &mut [u8]) -> SysResult<usize> {
		let link = sys::number_path::<32>(b"self/fd/", i64::from(fd.0), b"");
		let length = sys::readlinkat(self.policy.host_proc, sys::c_path(&link), path)?;
		if length == path.len() {
			Err(Errno(libc::ENAMETOOLONG))
		} else {
			Ok(length)
		}
	}

	/// The protection of the file open as `fd`, and of `name` in it when given.
	fn protection(&self, fd: &Fd, name: Option<&[u8]>) -> SysResult<Protection> {
		let mut path = [0u8; PATH_BUFFER + NAME_BUFFER];
		let mut length = self.path_of(fd, &mut path[..PATH_BUFFER])?;
		if let Some(name) = name {
			path[length] = b'/';
			path[length + 1..length + 1 + name.len()].copy_from_slice(name);
			length += 1 + name.len();
		}
		Ok(names::path(bytes(self.policy.shared), &path[..length]))
	}

	/// Refuse to read a file that this sandbox shows only by name: one that the
	/// program could read only to start, or one of the system's that the host
	/// shows only its root user.
	fn require_readable(&self, file: &Fd) -> SysResult<()> {
		let started = self
			.policy
			.started
			.is_some_and(|started| started.load(Ordering::Acquire));
		if !started && !self.policy.as_root {
			return Ok(());
		}
		let mut path = [0u8; PATH_BUFFER];
		let length = self.path_of(file, &mut path)?;
		let within = |directory: &[u8]| names::beneath(directory, &path[..length]).is_some();
		if bytes(self.policy.shared).any(within) {
			return Ok(());
		}
		if started && !bytes(self.policy.readable).any(within) {
			return Err(Errno(libc::EACCES));
		}
		if !self.policy.as_root || !SYSTEM_DIRECTORIES.into_iter().any(within) {
			return Ok(());
		}
		// The files of a process have rules of their own.
		if path[..length].starts_with(b"/proc/") && path[6].is_ascii_digit() {
			return Ok(());
		}
		for end in 2..=length {
			if end < length && path[end] != b'/' {
				continue;
			}
			let mut prefix = [0u8; PATH_BUFFER];
			prefix[..end - 1].copy_from_slice(&path[1..end]);
			let mode = sys::lstatat(self.policy.root, sys::c_path(&prefix))?.st_mode;
			// To pass through a directory, or to read what the path leads to.
			let needed = if end < length { 0o001 } else { 0o004 };
			if mode & needed == 0 {
				return Err(Errno(libc::EACCES));
			}
		}
		Ok(())
	}

	/// Refuse a named pipe or socket in the system's directories. Another
	/// program of the host's may serve it, and a read-only mount does not stop
	/// writing to it.
	fn require_own_channel(&self, file: &Fd) -> SysResult<()> {
		if is_nameless(file)? {
			return Ok(());
		}
		let mut path = [0u8; PATH_BUFFER];
		let length = self.path_of(file, &mut path)?;
		let mut own = bytes(self.policy.shared).chain([OWN_MEMORY]);
		if own.any(|directory| names::beneath(directory, &path[..length]).is_some()) {
			Ok(())
		} else {
			Err(Errno(libc::EACCES))
		}
	}

	/// Refuse to change a protected name.
	fn require_changeable(&self, resolved: &Resolved) -> SysResult<()> {
		match self.protection(&resolved.parent, Some(resolved.bare_name()))? {
			Protection::None => Ok(()),
			Protection::BunConfig | Protection::Control => Err(Errno(libc::EPERM)),
		}
	}

	/// Run a creation under the calling program's umask. The kernel applies it
	/// only where the directory has no default ACL, so it is not applied here.
	fn with_umask<T>(&self, call: &Call, create: impl FnOnce() -> SysResult<T>) -> SysResult<T> {
		let umask = self.status(call)?.umask;
		// SAFETY: this process has one thread.
		unsafe { libc::umask(umask) };
		create()
	}

	fn open(
		&self,
		call: &Call,
		dirfd: c_int,
		path: u64,
		flags: c_int,
		mode: libc::mode_t,
	) -> SysResult<Reply> {
		let mut buffer = [0u8; PATH_BUFFER];
		let length = self.read_path(call, path, &mut buffer)?;
		let path = &buffer[..length];
		if let Some(started) = self.policy.started
			&& path == STARTED_PATH.to_bytes()
		{
			started.store(true, Ordering::Release);
			return Err(Errno(STARTED_ERRNO));
		}
		let creates = flags & libc::O_CREAT != 0;
		let exclusive = creates && flags & libc::O_EXCL != 0;
		let unnamed = flags & libc::O_TMPFILE == libc::O_TMPFILE;
		let writes =
			flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0 || unnamed;
		let close_on_exec = flags & libc::O_CLOEXEC != 0;
		let follow = flags & libc::O_NOFOLLOW == 0 && !exclusive;
		for _ in 0..MAX_CREATE_ATTEMPTS {
			let resolved = self.resolve(call, dirfd, path, follow)?;
			let Some(target) = &resolved.target else {
				if !creates {
					return Err(Errno(libc::ENOENT));
				}
				if resolved.trailing_slash() {
					return Err(Errno(libc::EISDIR));
				}
				self.require_changeable(&resolved)?;
				let create = flags | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_NOCTTY;
				let created = self
					.with_umask(call, || sys::openat(resolved.parent.0, resolved.name(), create, mode));
				match created {
					Ok(fd) => return Ok(Reply::Descriptor(fd, close_on_exec)),
					// Another process created it since; open that one unless told not to.
					Err(Errno(libc::EEXIST)) if !exclusive => continue,
					Err(error) => return Err(error),
				}
			};
			if exclusive {
				return Err(Errno(libc::EEXIST));
			}
			let kind = sys::fstat(target.0)?.st_mode & libc::S_IFMT;
			match self.protection(target, None)? {
				Protection::Control => return Err(Errno(libc::EACCES)),
				Protection::BunConfig if writes => return Err(Errno(libc::EPERM)),
				Protection::BunConfig | Protection::None => {},
			}
			self.require_readable(target)?;
			if kind != libc::S_IFDIR
				&& (resolved.trailing_slash() || flags & libc::O_DIRECTORY != 0 && !unnamed)
			{
				return Err(Errno(libc::ENOTDIR));
			}
			if kind == libc::S_IFDIR && creates {
				return Err(Errno(libc::EISDIR));
			}
			if kind == libc::S_IFLNK {
				return Err(Errno(libc::ELOOP));
			}
			let reopen = flags & !(libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW) | libc::O_NOCTTY;
			let open = || self.reopen(call, target, reopen, mode, unnamed);
			if kind == libc::S_IFIFO {
				self.require_own_channel(target)?;
				// Opening a pipe waits for its other end.
				if flags & libc::O_NONBLOCK == 0 {
					let open = || open().map(|fd| Reply::Descriptor(fd, close_on_exec));
					return self.in_helper(call, None, open);
				}
			}
			return open().map(|fd| Reply::Descriptor(fd, close_on_exec));
		}
		Err(Errno(libc::EAGAIN))
	}

	/// Open the file `target` refers to with `flags`.
	fn reopen(
		&self,
		call: &Call,
		target: &Fd,
		flags: c_int,
		mode: libc::mode_t,
		unnamed: bool,
	) -> SysResult<Fd> {
		let link = sys::number_path::<32>(b"self/fd/", i64::from(target.0), b"");
		let open = || sys::openat(self.policy.host_proc, sys::c_path(&link), flags, mode);
		if unnamed {
			return self.with_umask(call, open);
		}
		if !sys::is_procfs(target.0) {
			return open();
		}
		// A process file checks the opener's right to inspect that process, which the
		// program must have itself.
		sys::set_capabilities(0, BROKER_CAPABILITIES)?;
		let file = open();
		sys::set_capabilities(BROKER_CAPABILITIES, BROKER_CAPABILITIES)?;
		file
	}

	/// Carry out `operation`, which may block, in a process of its own. That
	/// process gives up when the calling thread is gone or has a signal to
	/// handle, and after `patience`.
	fn in_helper(
		&self,
		call: &Call,
		patience: Option<Patience>,
		operation: impl Fn() -> SysResult<Reply>,
	) -> SysResult<Reply> {
		let (released, held) = sys::pipe()?;
		// SAFETY: this process has one thread.
		match check(c_long::from(unsafe { libc::fork() }))? {
			0 => {
				let _guard = sys::ExitOnUnwind;
				end_with_parent();
				drop(held);
				let started = sys::monotonic_milliseconds();
				interrupt_every(HELPER_CHECK_MICROSECONDS);
				let reply = loop {
					match operation() {
						Err(Errno(libc::EINTR)) if self.still_waiting(call).is_ok() => {},
						reply => break reply,
					}
					if self.has_signal(call) {
						break Err(Errno(ERESTARTSYS));
					}
					if let Some(patience) = &patience
						&& sys::monotonic_milliseconds() - started >= patience.milliseconds
					{
						break Err(patience.error);
					}
				};
				interrupt_every(0);
				if let Ok(outcome) = self.outcome(call, reply) {
					// As in `outcome`: neither process may still hold the program's files.
					sys::close_others(&mut [self.listener, released.0]);
					let _ = sys::read(released.0, &mut [0]);
					self.send(call, outcome);
				}
				sys::exit(0)
			},
			_ => Ok(Reply::Deferred(held)),
		}
	}

	/// Whether the calling thread would leave a system call to handle a signal.
	/// One sent to the process is counted only for its first thread, which the
	/// kernel prefers; for another thread it may be on its way elsewhere.
	fn has_signal(&self, call: &Call) -> bool {
		self.status(call).is_ok_and(|status| {
			let [own, shared] = status.pending;
			let pending = if status.tgid == call.tid {
				own | shared
			} else {
				own
			};
			pending & !status.blocked != 0
		})
	}

	/// Resolve the path at `address` for an operation on the name itself.
	fn resolve_name(&self, call: &Call, dirfd: c_int, address: u64) -> SysResult<Resolved> {
		let mut buffer = [0u8; PATH_BUFFER];
		let length = self.read_path(call, address, &mut buffer)?;
		// The kernel ignores trailing slashes when it looks for a name to change, and
		// then requires a directory; keep one for it to see but do not follow a link.
		let path = &buffer[..length];
		let bare = path
			.iter()
			.rposition(|byte| *byte != b'/')
			.map_or(0, |at| at + 1);
		let mut resolved = if bare == 0 {
			self.resolve(call, dirfd, path, false)?
		} else {
			self.resolve(call, dirfd, &path[..bare], false)?
		};
		if bare > 0 && bare < length {
			let end = resolved.name().to_bytes().len();
			resolved.name[end] = b'/';
		}
		self.require_changeable(&resolved)?;
		Ok(resolved)
	}

	fn mkdir(&self, call: &Call, dirfd: c_int, path: u64, mode: libc::mode_t) -> SysResult<Reply> {
		let resolved = self.resolve_name(call, dirfd, path)?;
		self
			.with_umask(call, || sys::mkdirat(resolved.parent.0, resolved.name(), mode))
			.map(|()| Reply::Value(0))
	}

	fn mknod(
		&self,
		call: &Call,
		dirfd: c_int,
		path: u64,
		mode: libc::mode_t,
		device: u64,
	) -> SysResult<Reply> {
		let resolved = self.resolve_name(call, dirfd, path)?;
		self
			.with_umask(call, || {
				// SAFETY: the name is NUL-terminated.
				check(c_long::from(unsafe {
					libc::mknodat(
						resolved.parent.0,
						resolved.name().as_ptr(),
						mode,
						device as libc::dev_t,
					)
				}))
			})
			.map(Reply::Value)
	}

	/// Lock where paths can lead: shared to add a link or move a name,
	/// exclusive while a path must lead where it was checked to.
	fn lock_names(&self, operation: c_int) -> SysResult<Option<NameLock<'_>>> {
		let Some(file) = &self.policy.lock else {
			return Ok(None);
		};
		// SAFETY: plain integer arguments.
		check(c_long::from(unsafe { libc::flock(file.0, operation) }))?;
		Ok(Some(NameLock(file)))
	}

	fn symlink(&self, call: &Call, target: u64, dirfd: c_int, path: u64) -> SysResult<Reply> {
		let _lock = self.lock_names(libc::LOCK_SH)?;
		let mut text = [0u8; PATH_BUFFER];
		self.read_path(call, target, &mut text)?;
		let resolved = self.resolve_name(call, dirfd, path)?;
		// SAFETY: both strings are NUL-terminated.
		check(c_long::from(unsafe {
			libc::symlinkat(sys::c_path(&text).as_ptr(), resolved.parent.0, resolved.name().as_ptr())
		}))
		.map(Reply::Value)
	}

	fn link(
		&self,
		call: &Call,
		old_dirfd: c_int,
		old_path: u64,
		new_dirfd: c_int,
		new_path: u64,
		flags: c_int,
	) -> SysResult<Reply> {
		if flags & !(libc::AT_SYMLINK_FOLLOW | libc::AT_EMPTY_PATH) != 0 {
			return Err(Errno(libc::EINVAL));
		}
		let _lock = self.lock_names(libc::LOCK_SH)?;
		let mut buffer = [0u8; PATH_BUFFER];
		let length = self.read_path(call, old_path, &mut buffer)?;
		let source = if length == 0 && flags & libc::AT_EMPTY_PATH != 0 {
			self.base(call, old_dirfd)?
		} else {
			let follow = flags & libc::AT_SYMLINK_FOLLOW != 0;
			self
				.resolve(call, old_dirfd, &buffer[..length], follow)?
				.target
				.ok_or(Errno(libc::ENOENT))?
		};
		// A second name would open a protected file to writing.
		if self.protection(&source, None)? != Protection::None {
			return Err(Errno(libc::EPERM));
		}
		let resolved = self.resolve_name(call, new_dirfd, new_path)?;
		let link = sys::number_path::<32>(b"self/fd/", i64::from(source.0), b"");
		// SAFETY: both paths are NUL-terminated.
		check(c_long::from(unsafe {
			libc::linkat(
				self.policy.host_proc,
				sys::c_path(&link).as_ptr(),
				resolved.parent.0,
				resolved.name().as_ptr(),
				libc::AT_SYMLINK_FOLLOW,
			)
		}))
		.map(Reply::Value)
	}

	fn unlink(&self, call: &Call, dirfd: c_int, path: u64, flags: c_int) -> SysResult<Reply> {
		let resolved = self.resolve_name(call, dirfd, path)?;
		// SAFETY: the name is NUL-terminated.
		check(c_long::from(unsafe {
			libc::unlinkat(resolved.parent.0, resolved.name().as_ptr(), flags)
		}))
		.map(Reply::Value)
	}

	fn rename(
		&self,
		call: &Call,
		old_dirfd: c_int,
		old_path: u64,
		new_dirfd: c_int,
		new_path: u64,
		flags: u32,
	) -> SysResult<Reply> {
		let _lock = self.lock_names(libc::LOCK_SH)?;
		let old = self.resolve_name(call, old_dirfd, old_path)?;
		let new = self.resolve_name(call, new_dirfd, new_path)?;
		// SAFETY: both names are NUL-terminated.
		check(unsafe {
			libc::syscall(
				libc::SYS_renameat2,
				old.parent.0,
				old.name().as_ptr(),
				new.parent.0,
				new.name().as_ptr(),
				flags,
			)
		})
		.map(Reply::Value)
	}

	fn truncate(&self, call: &Call, path: u64, length: i64) -> SysResult<Reply> {
		let mut buffer = [0u8; PATH_BUFFER];
		let path_length = self.read_path(call, path, &mut buffer)?;
		let target = self
			.resolve(call, libc::AT_FDCWD, &buffer[..path_length], true)?
			.target
			.ok_or(Errno(libc::ENOENT))?;
		if self.protection(&target, None)? != Protection::None {
			return Err(Errno(libc::EPERM));
		}
		match sys::fstat(target.0)?.st_mode & libc::S_IFMT {
			libc::S_IFREG => {},
			libc::S_IFDIR => return Err(Errno(libc::EISDIR)),
			_ => return Err(Errno(libc::EINVAL)),
		}
		let file = self.reopen(call, &target, libc::O_WRONLY, 0, false)?;
		// SAFETY: plain integer arguments.
		check(c_long::from(unsafe { libc::ftruncate(file.0, length) })).map(Reply::Value)
	}

	/// The file at a path whose mode, owner, times, or attributes the program
	/// wants to change.
	fn metadata_path(&self, call: &Call, dirfd: u64, path: u64, flags: c_int) -> SysResult<Fd> {
		if flags & !(NOFOLLOW | libc::AT_EMPTY_PATH) != 0 {
			return Err(Errno(libc::EINVAL));
		}
		let mut buffer = [0u8; PATH_BUFFER];
		let length = self.read_path(call, path, &mut buffer)?;
		let target = if length == 0 && flags & libc::AT_EMPTY_PATH != 0 {
			self.base(call, descriptor(dirfd))?
		} else {
			self
				.resolve(call, descriptor(dirfd), &buffer[..length], flags & NOFOLLOW == 0)?
				.target
				.ok_or(Errno(libc::ENOENT))?
		};
		self.require_unprotected(target)
	}

	/// The same for an open file.
	fn metadata_descriptor(&self, call: &Call, fd: u64) -> SysResult<Fd> {
		let file = self.borrow_descriptor(call, descriptor(fd))?;
		self.require_own(&file)?;
		self.require_unprotected(file)
	}

	fn require_unprotected(&self, file: Fd) -> SysResult<Fd> {
		match self.protection(&file, None)? {
			Protection::None => Ok(file),
			Protection::BunConfig | Protection::Control => Err(Errno(libc::EPERM)),
		}
	}

	fn chmod(&self, file: &Fd, mode: u64) -> SysResult<Reply> {
		if sys::fstat(file.0)?.st_mode & libc::S_IFMT == libc::S_IFLNK {
			return Err(Errno(libc::EOPNOTSUPP));
		}
		let link = sys::number_path::<32>(b"self/fd/", i64::from(file.0), b"");
		// SAFETY: the path is NUL-terminated.
		check(unsafe {
			libc::syscall(
				libc::SYS_fchmodat,
				self.policy.host_proc,
				link.as_ptr(),
				mode as libc::mode_t,
			)
		})
		.map(Reply::Value)
	}

	/// `setxattr(file, name, value, size, flags)`.
	#[inline(never)]
	#[allow(clippy::large_stack_arrays, reason = "a broker may not allocate")]
	fn set_attribute(&self, call: &Call, file: &Fd) -> SysResult<Reply> {
		let name = read_attribute_name(call)?;
		let mut value = [0u8; ATTRIBUTE_SIZE_MAX];
		let size = call.args[3] as usize;
		if size > value.len() {
			return Err(Errno(libc::E2BIG));
		}
		if size > 0 && read_memory(call, call.args[2], &mut value[..size])? != size {
			return Err(Errno(libc::EFAULT));
		}
		self.still_waiting(call)?;
		let path = self.enter_descriptors(file)?;
		// SAFETY: both strings are NUL-terminated and value holds size bytes.
		check(c_long::from(unsafe {
			libc::setxattr(
				path.as_ptr().cast(),
				name.as_ptr().cast(),
				value.as_ptr().cast(),
				size,
				call.args[4] as c_int,
			)
		}))
		.map(Reply::Value)
	}

	/// `removexattr(file, name)`.
	fn remove_attribute(&self, call: &Call, file: &Fd) -> SysResult<Reply> {
		let name = read_attribute_name(call)?;
		self.still_waiting(call)?;
		let path = self.enter_descriptors(file)?;
		// SAFETY: both strings are NUL-terminated.
		check(c_long::from(unsafe { libc::removexattr(path.as_ptr().cast(), name.as_ptr().cast()) }))
			.map(Reply::Value)
	}

	/// Watching a directory reveals the names in it.
	fn watch(&self, call: &Call, inotify: c_int, path: u64, mask: u32) -> SysResult<Reply> {
		let mut buffer = [0u8; PATH_BUFFER];
		let length = self.read_path(call, path, &mut buffer)?;
		let follow = mask & libc::IN_DONT_FOLLOW == 0;
		let target = self
			.resolve(call, libc::AT_FDCWD, &buffer[..length], follow)?
			.target
			.ok_or(Errno(libc::ENOENT))?;
		if self.protection(&target, None)? == Protection::Control {
			return Err(Errno(libc::EACCES));
		}
		self.require_readable(&target)?;
		let inotify = self.borrow_descriptor(call, inotify)?;
		let path = self.enter_descriptors(&target)?;
		// SAFETY: the path is NUL-terminated.
		check(c_long::from(unsafe {
			libc::inotify_add_watch(inotify.0, path.as_ptr().cast(), mask & !libc::IN_DONT_FOLLOW)
		}))
		.map(Reply::Value)
	}

	/// Enter the host's `/proc` and return the relative path that leads to
	/// `file` from there, for calls that take no descriptor.
	fn enter_descriptors(&self, file: &Fd) -> SysResult<[u8; 32]> {
		// SAFETY: plain integer argument; this process has one thread.
		check(c_long::from(unsafe { libc::fchdir(self.policy.host_proc) }))?;
		Ok(sys::number_path::<32>(b"self/fd/", i64::from(file.0), b""))
	}

	/// The calling program's descriptor `fd`, duplicated here.
	fn borrow_descriptor(&self, call: &Call, fd: c_int) -> SysResult<Fd> {
		// A thread can have descriptors of its own. Before Linux 6.9 only those of the
		// process can be reached.
		let process = match sys::pidfd_open(call.tid, sys::PIDFD_THREAD) {
			Err(Errno(libc::EINVAL)) => sys::pidfd_open(self.status(call)?.tgid, 0)?,
			thread => thread?,
		};
		// SAFETY: plain integer arguments.
		let borrowed = check(unsafe { libc::syscall(libc::SYS_pidfd_getfd, process.0, fd, 0) })?;
		let borrowed = Fd(borrowed as c_int);
		self.still_waiting(call)?;
		Ok(borrowed)
	}

	fn listen(&self, call: &Call) -> SysResult<Reply> {
		let socket = self.borrow_descriptor(call, descriptor(call.args[0]))?;
		// Nothing listens in internet mode, except on a path in a shared directory.
		if socket_domain(&socket)? != libc::AF_UNIX {
			return Err(Errno(libc::EACCES));
		}
		// SAFETY: plain integer arguments.
		check(c_long::from(unsafe { libc::listen(socket.0, call.args[1] as c_int) }))
			.map(Reply::Value)
	}

	/// `bind` and `connect`: the address is copied once, checked, and used from
	/// the copy.
	fn address_call(&self, call: &Call) -> SysResult<Reply> {
		// SAFETY: zero is a valid sockaddr_storage.
		let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
		let length = call.args[2] as u32 as usize;
		if length < mem::size_of::<libc::sa_family_t>() || length > mem::size_of_val(&storage) {
			return Err(Errno(libc::EINVAL));
		}
		// SAFETY: storage is writable for its size, which bounds length.
		let bytes =
			unsafe { std::slice::from_raw_parts_mut((&raw mut storage).cast::<u8>(), length) };
		if read_memory(call, call.args[1], bytes)? != length {
			return Err(Errno(libc::EFAULT));
		}
		let socket = self.borrow_descriptor(call, descriptor(call.args[0]))?;
		let binds = call.nr == libc::SYS_bind;
		let domain = socket_domain(&socket)?;
		if domain == libc::AF_UNIX
			&& let Some(path) = self.unix_path(&storage, length)?
		{
			let path = sys::c_path(&path);
			return if binds {
				self.bind_path(call, &socket, &mut storage, length, path)
			} else {
				self.connect_path(call, socket, storage, path)
			};
		}
		if self.policy.network == Network::Internet
			&& (domain == libc::AF_INET || domain == libc::AF_INET6)
		{
			if binds {
				return Err(Errno(libc::EACCES));
			}
			self.require_other_host(&storage, length)?;
		}
		if binds {
			bind(&socket, &storage, length)
		} else {
			self.connect(call, &socket, domain, &storage, length)
		}
	}

	fn connect(
		&self,
		call: &Call,
		socket: &Fd,
		domain: c_int,
		storage: &libc::sockaddr_storage,
		length: usize,
	) -> SysResult<Reply> {
		let connect = || {
			// SAFETY: storage is readable for length bytes.
			check(c_long::from(unsafe {
				libc::connect(socket.0, (&raw const *storage).cast(), length as libc::socklen_t)
			}))
			.map(Reply::Value)
		};
		// SAFETY: plain integer arguments.
		let flags = check(c_long::from(unsafe { libc::fcntl(socket.0, libc::F_GETFL) }))?;
		if flags as c_int & libc::O_NONBLOCK != 0 {
			return connect();
		}
		self.in_helper(call, Patience::of_socket(socket, domain)?, connect)
	}

	/// The path in a Unix address. `None` for one without, which the kernel
	/// judges by itself, such as `AF_UNSPEC`, which disconnects.
	fn unix_path(
		&self,
		storage: &libc::sockaddr_storage,
		length: usize,
	) -> SysResult<Option<[u8; UNIX_PATH_BUFFER]>> {
		if c_int::from(storage.ss_family) != libc::AF_UNIX {
			return Ok(None);
		}
		// SAFETY: a sockaddr_un is smaller than the storage and has no invalid values.
		let address = unsafe { &*(&raw const *storage).cast::<libc::sockaddr_un>() };
		let length = length
			.saturating_sub(mem::offset_of!(libc::sockaddr_un, sun_path))
			.min(address.sun_path.len());
		let mut path = [0u8; UNIX_PATH_BUFFER];
		for (slot, byte) in path.iter_mut().zip(&address.sun_path[..length]) {
			*slot = *byte as u8;
		}
		if length > 0 && path[0] != 0 {
			return Ok(Some(path));
		}
		// An abstract name belongs to the network namespace, which is the host's in the
		// modes that share it.
		if self.policy.network == Network::None {
			Ok(None)
		} else {
			Err(Errno(libc::EACCES))
		}
	}

	/// Bind to `path`, which `storage` holds. The socket keeps the address it is
	/// given for others to read, so it must get the program's own, and the
	/// kernel looks that up again: nothing may change where it leads meanwhile.
	fn bind_path(
		&self,
		call: &Call,
		socket: &Fd,
		storage: &mut libc::sockaddr_storage,
		mut length: usize,
		path: &CStr,
	) -> SysResult<Reply> {
		let lock = self.lock_names(libc::LOCK_EX)?;
		let start = if path.to_bytes()[0] == b'/' {
			self.root()?
		} else {
			self.base(call, libc::AT_FDCWD)?
		};
		enter(&start)?;
		let resolved = self.resolve_from(call, start, path.to_bytes(), false)?;
		self.require_changeable(&resolved)?;
		if lock.is_none() || resolved.by_process {
			// Use the directory that was checked, at the cost of a shortened address.
			enter(&resolved.parent)?;
			length = write_unix_path(storage, resolved.name());
		}
		self.with_umask(call, || bind(socket, storage, length))
	}

	/// Connect to the socket file at `path`, through the descriptor that was
	/// checked.
	fn connect_path(
		&self,
		call: &Call,
		socket: Fd,
		mut storage: libc::sockaddr_storage,
		path: &CStr,
	) -> SysResult<Reply> {
		let target = self
			.resolve(call, libc::AT_FDCWD, path.to_bytes(), true)?
			.target
			.ok_or(Errno(libc::ENOENT))?;
		if self.protection(&target, None)? != Protection::None {
			return Err(Errno(libc::EACCES));
		}
		self.require_own_channel(&target)?;
		let link = self.enter_descriptors(&target)?;
		let length = write_unix_path(&mut storage, sys::c_path(&link));
		self.connect(call, &socket, libc::AF_UNIX, &storage, length)
	}

	/// Refuse an address that is this host, or not IPv4.
	fn require_other_host(&self, storage: &libc::sockaddr_storage, length: usize) -> SysResult<()> {
		let Some((address, port)) = ipv4_destination(storage, length)? else {
			return Ok(());
		};
		if port == 53 && self.policy.nameservers.contains(&address) {
			return Ok(());
		}
		// 0.0.0.0/8 and 127.0.0.0/8, then every address the host routes to itself.
		let first = address.to_ne_bytes()[0];
		if first == 0 || first == 127 || is_local_address(address)? {
			Err(Errno(libc::EACCES))
		} else {
			Ok(())
		}
	}
}

/// The longest path of a Unix address, which may lack a NUL, and a NUL.
const UNIX_PATH_BUFFER: usize = 109;

/// Replace the path in a Unix address; returns the address's new length.
fn write_unix_path(storage: &mut libc::sockaddr_storage, path: &CStr) -> usize {
	// SAFETY: a sockaddr_un is smaller than the storage and has no invalid values.
	let address = unsafe { &mut *(&raw mut *storage).cast::<libc::sockaddr_un>() };
	address.sun_path.fill(0);
	for (slot, byte) in address.sun_path.iter_mut().zip(path.to_bytes()) {
		*slot = *byte as c_char;
	}
	let offset = mem::offset_of!(libc::sockaddr_un, sun_path);
	(offset + path.to_bytes().len() + 1).min(mem::size_of::<libc::sockaddr_un>())
}

fn bind(socket: &Fd, storage: &libc::sockaddr_storage, length: usize) -> SysResult<Reply> {
	// SAFETY: storage is readable for length bytes.
	check(c_long::from(unsafe {
		libc::bind(socket.0, (&raw const *storage).cast(), length as libc::socklen_t)
	}))
	.map(Reply::Value)
}

/// Make `directory` this process's working directory, which every call that
/// needs one sets first.
fn enter(directory: &Fd) -> SysResult<()> {
	// SAFETY: plain integer argument; this process has one thread.
	check(c_long::from(unsafe { libc::fchdir(directory.0) })).map(drop)
}

/// The IPv4 address, in network byte order, and the port that a TCP `connect`
/// to `storage` reaches, whether written as IPv4 or in its IPv6 form. `None`
/// when it only disconnects; an error for every other address.
fn ipv4_destination(
	storage: &libc::sockaddr_storage,
	length: usize,
) -> SysResult<Option<(u32, u16)>> {
	match c_int::from(storage.ss_family) {
		libc::AF_UNSPEC => Ok(None),
		libc::AF_INET if length >= mem::size_of::<libc::sockaddr_in>() => {
			// SAFETY: the storage holds a whole sockaddr_in.
			let address = unsafe { &*(&raw const *storage).cast::<libc::sockaddr_in>() };
			Ok(Some((address.sin_addr.s_addr, u16::from_be(address.sin_port))))
		},
		libc::AF_INET6 if length >= mem::size_of::<libc::sockaddr_in6>() => {
			// SAFETY: the storage holds a whole sockaddr_in6.
			let address = unsafe { &*(&raw const *storage).cast::<libc::sockaddr_in6>() };
			let bytes = address.sin6_addr.s6_addr;
			if bytes[..10] != [0; 10] || bytes[10..12] != [0xff; 2] {
				return Err(Errno(libc::ENETUNREACH));
			}
			let mapped = u32::from_ne_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
			Ok(Some((mapped, u16::from_be(address.sin6_port))))
		},
		_ => Err(Errno(libc::EACCES)),
	}
}

fn bytes(paths: &[std::ffi::CString]) -> impl Iterator<Item = &[u8]> {
	paths.iter().map(|path| path.to_bytes())
}

/// Whether `file` is a pipe, a socket, one of the devices every sandbox holds,
/// or a deleted file in memory: data that a program shares by its descriptor
/// alone.
fn is_nameless(file: &Fd) -> SysResult<bool> {
	const PIPEFS_MAGIC: libc::c_long = 0x5049_5045;
	const SOCKFS_MAGIC: libc::c_long = 0x534f_434b;
	const MEMORY_DEVICE: u32 = 1;
	/// `null`, `zero`, `full`, `random`, and `urandom`.
	const HARMLESS_MINORS: [u32; 5] = [3, 5, 7, 8, 9];
	let stat = sys::fstat(file.0)?;
	let filesystem = sys::filesystem_type(file.0)?;
	Ok(match stat.st_mode & libc::S_IFMT {
		libc::S_IFCHR => {
			libc::major(stat.st_rdev) == MEMORY_DEVICE
				&& HARMLESS_MINORS.contains(&libc::minor(stat.st_rdev))
		},
		libc::S_IFREG => {
			stat.st_nlink == 0
				&& (filesystem == libc::TMPFS_MAGIC || filesystem == libc::HUGETLBFS_MAGIC)
		},
		_ => filesystem == PIPEFS_MAGIC || filesystem == SOCKFS_MAGIC,
	})
}

fn change_owner(file: &Fd, uid: u64, gid: u64) -> SysResult<Reply> {
	let (uid, gid) = (uid as libc::uid_t, gid as libc::gid_t);
	// SAFETY: the path is empty and NUL-terminated.
	check(c_long::from(unsafe {
		libc::fchownat(file.0, c"".as_ptr(), uid, gid, libc::AT_EMPTY_PATH)
	}))
	.map(Reply::Value)
}

/// How a call gives the two times of a file.
#[derive(Clone, Copy)]
enum TimeFormat {
	#[cfg(target_arch = "x86_64")]
	Seconds,
	#[cfg(target_arch = "x86_64")]
	Microseconds,
	Nanoseconds,
}

/// The access and modification time at `address`; `None` for a null pointer,
/// which means now.
fn read_times(
	call: &Call,
	address: u64,
	format: TimeFormat,
) -> SysResult<Option<[libc::timespec; 2]>> {
	if address == 0 {
		return Ok(None);
	}
	let mut raw = [0u8; 32];
	let size = match format {
		#[cfg(target_arch = "x86_64")]
		TimeFormat::Seconds => 16,
		_ => raw.len(),
	};
	if read_memory(call, address, &mut raw[..size])? != size {
		return Err(Errno(libc::EFAULT));
	}
	let word = |index: usize| {
		let mut word = [0u8; 8];
		word.copy_from_slice(&raw[8 * index..8 * index + 8]);
		i64::from_ne_bytes(word)
	};
	let time = |index: usize| {
		Ok(match format {
			#[cfg(target_arch = "x86_64")]
			TimeFormat::Seconds => libc::timespec { tv_sec: word(index), tv_nsec: 0 },
			#[cfg(target_arch = "x86_64")]
			TimeFormat::Microseconds => match word(2 * index + 1) {
				micros @ 0..1_000_000 => {
					libc::timespec { tv_sec: word(2 * index), tv_nsec: micros * 1000 }
				},
				_ => return Err(Errno(libc::EINVAL)),
			},
			TimeFormat::Nanoseconds => {
				libc::timespec { tv_sec: word(2 * index), tv_nsec: word(2 * index + 1) }
			},
		})
	};
	Ok(Some([time(0)?, time(1)?]))
}

fn set_times(file: &Fd, times: Option<&[libc::timespec; 2]>) -> SysResult<Reply> {
	let times = times.map_or(ptr::null(), |times| times.as_ptr());
	// SAFETY: the path is empty and NUL-terminated; times is null or two live
	// values.
	check(c_long::from(unsafe { libc::utimensat(file.0, c"".as_ptr(), times, libc::AT_EMPTY_PATH) }))
		.map(Reply::Value)
}

/// `XATTR_NAME_MAX` and a NUL, and `XATTR_SIZE_MAX`.
const ATTRIBUTE_NAME_BUFFER: usize = 256;
const ATTRIBUTE_SIZE_MAX: usize = 65536;

/// The attribute name, the second argument of the calls that change one.
fn read_attribute_name(call: &Call) -> SysResult<[u8; ATTRIBUTE_NAME_BUFFER]> {
	let mut name = [0u8; ATTRIBUTE_NAME_BUFFER];
	let address = call.args[1];
	// The name may end just before memory that cannot be read.
	let first = (4096 - (address as usize & 4095)).min(name.len());
	let mut length = read_memory(call, address, &mut name[..first])?;
	if length == first && first < name.len() && !name[..first].contains(&0) {
		length += read_memory(call, address + first as u64, &mut name[first..])?;
	}
	if name[..length].contains(&0) {
		Ok(name)
	} else {
		Err(Errno(libc::ERANGE))
	}
}

/// How long a blocking call may take, and the error it then returns.
struct Patience {
	milliseconds: i64,
	error:        Errno,
}

impl Patience {
	/// `SO_SNDTIMEO`, which also limits `connect`. The kernel starts it anew
	/// whenever the helper repeats the call.
	fn of_socket(socket: &Fd, domain: c_int) -> SysResult<Option<Self>> {
		let mut timeout = libc::timeval { tv_sec: 0, tv_usec: 0 };
		let mut length = mem::size_of::<libc::timeval>() as libc::socklen_t;
		// SAFETY: timeout and length are live and describe one timeval.
		check(c_long::from(unsafe {
			libc::getsockopt(
				socket.0,
				libc::SOL_SOCKET,
				libc::SO_SNDTIMEO,
				(&raw mut timeout).cast(),
				&raw mut length,
			)
		}))?;
		let milliseconds = timeout.tv_sec.saturating_mul(1000) + timeout.tv_usec / 1000;
		let error = if domain == libc::AF_UNIX {
			libc::EAGAIN
		} else {
			libc::EINPROGRESS
		};
		let limited = timeout.tv_sec != 0 || timeout.tv_usec != 0;
		Ok(limited.then_some(Self { milliseconds, error: Errno(error) }))
	}
}

/// How often a process that waits for the program looks whether it is still
/// there.
const HELPER_CHECK_MICROSECONDS: libc::suseconds_t = 100_000;

/// Interrupt whatever call this process blocks in at this interval; 0 stops it.
fn interrupt_every(microseconds: libc::suseconds_t) {
	const extern "C" fn nothing(_signal: c_int) {}
	let interval = libc::timeval { tv_sec: 0, tv_usec: microseconds };
	let timer = libc::itimerval { it_interval: interval, it_value: interval };
	// SAFETY: zero is a valid sigaction, whose missing SA_RESTART makes the
	// interrupted call return; every pointer is null or live.
	unsafe {
		let mut action: libc::sigaction = mem::zeroed();
		action.sa_sigaction = nothing as *const () as libc::sighandler_t;
		libc::sigaction(libc::SIGALRM, &raw const action, ptr::null_mut());
		libc::setitimer(libc::ITIMER_REAL, &raw const timer, ptr::null_mut());
	}
}

/// Held until dropped; see `Broker::lock_names`.
struct NameLock<'a>(&'a Fd);

impl Drop for NameLock<'_> {
	fn drop(&mut self) {
		// SAFETY: plain integer arguments.
		unsafe { libc::flock(self.0.0, libc::LOCK_UN) };
	}
}

enum Link {
	/// The object itself.
	Jump(Fd),
	/// The length of the target path written to the buffer.
	Text(usize),
}

/// Copy `buffer.len()` bytes at `address` in the calling program.
fn read_memory(call: &Call, address: u64, buffer: &mut [u8]) -> SysResult<usize> {
	let local = libc::iovec { iov_base: buffer.as_mut_ptr().cast(), iov_len: buffer.len() };
	let remote = libc::iovec { iov_base: address as *mut _, iov_len: buffer.len() };
	// SAFETY: local describes a writable buffer; the kernel checks remote.
	check(unsafe { libc::process_vm_readv(call.tid, &raw const local, 1, &raw const remote, 1, 0) }
		as c_long)
	.map(|length| length as usize)
}

fn parse_number(text: &[u8], radix: i64) -> i64 {
	text
		.iter()
		.take_while(|byte| byte.is_ascii_digit())
		.fold(0i64, |value, byte| {
			value
				.wrapping_mul(radix)
				.wrapping_add(i64::from(byte - b'0'))
		})
}

/// A set of signals as `/proc` writes it: 16 hexadecimal digits.
fn parse_signals(text: &[u8]) -> u64 {
	text
		.iter()
		.filter_map(|byte| char::from(*byte).to_digit(16))
		.fold(0, |value, digit| value << 4 | u64::from(digit))
}

fn socket_domain(socket: &Fd) -> SysResult<c_int> {
	let mut domain: c_int = 0;
	let mut length = mem::size_of::<c_int>() as libc::socklen_t;
	// SAFETY: domain and length are live and describe one c_int.
	check(c_long::from(unsafe {
		libc::getsockopt(
			socket.0,
			libc::SOL_SOCKET,
			libc::SO_DOMAIN,
			(&raw mut domain).cast(),
			&raw mut length,
		)
	}))?;
	Ok(domain)
}

/// Whether the host's routing table delivers the IPv4 `address`, in network
/// byte order, to the host itself.
fn is_local_address(address: u32) -> SysResult<bool> {
	/// `nlmsghdr`, `rtmsg`, and one 4-byte `RTA_DST` attribute.
	const REQUEST_LENGTH: usize = 16 + 12 + 8;
	const RTM_GETROUTE: u16 = 26;
	const RTM_NEWROUTE: u16 = 24;
	const RTN_LOCAL: u8 = 2;
	const RTN_BROADCAST: u8 = 3;
	/// Offset of `rtm_type` in a reply.
	const TYPE_OFFSET: usize = 16 + 7;
	let mut request = [0u8; REQUEST_LENGTH];
	request[0..4].copy_from_slice(&(REQUEST_LENGTH as u32).to_ne_bytes());
	request[4..6].copy_from_slice(&RTM_GETROUTE.to_ne_bytes());
	request[6..8].copy_from_slice(&(libc::NLM_F_REQUEST as u16).to_ne_bytes());
	request[16] = libc::AF_INET as u8;
	request[17] = 32;
	request[28..30].copy_from_slice(&8u16.to_ne_bytes());
	request[30..32].copy_from_slice(&libc::RTA_DST.to_ne_bytes());
	request[32..36].copy_from_slice(&address.to_ne_bytes());
	// SAFETY: plain integer arguments.
	let socket = Fd(check(c_long::from(unsafe {
		libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE)
	}))? as c_int);
	// SAFETY: request is readable for its length.
	check(unsafe { libc::send(socket.0, request.as_ptr().cast(), request.len(), 0) } as c_long)?;
	let mut reply = [0u8; 4096];
	// SAFETY: reply is writable for its length.
	let length =
		check(unsafe { libc::recv(socket.0, reply.as_mut_ptr().cast(), reply.len(), 0) } as c_long)?;
	if (length as usize) <= TYPE_OFFSET {
		return Err(Errno(libc::EACCES));
	}
	if u16::from_ne_bytes([reply[4], reply[5]]) != RTM_NEWROUTE {
		// The host has no route there, so the connection fails by itself.
		return Err(Errno(libc::ENETUNREACH));
	}
	Ok(matches!(reply[TYPE_OFFSET], RTN_LOCAL | RTN_BROADCAST))
}

/// `CAP_SYS_PTRACE`: the broker reads the paths and descriptors of the programs
/// it serves, some of which mark themselves unreadable. It holds only in the
/// sandbox's user namespace.
pub const BROKER_CAPABILITIES: u64 = 1 << 19;

/// Kill this process when its parent dies.
pub fn end_with_parent() {
	// SAFETY: plain integer arguments.
	unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
}

#[cfg(target_arch = "x86_64")]
const RENAMEAT: c_long = libc::SYS_renameat;
#[cfg(target_arch = "aarch64")]
const RENAMEAT: c_long = 38;

#[cfg(test)]
mod tests {
	use std::net::{Ipv4Addr, Ipv6Addr};

	use super::*;

	fn ipv6(address: Ipv6Addr, port: u16) -> libc::sockaddr_storage {
		// SAFETY: zero is a valid sockaddr_storage.
		let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
		// SAFETY: the storage is larger than a sockaddr_in6 and aligned for it.
		let target = unsafe { &mut *(&raw mut storage).cast::<libc::sockaddr_in6>() };
		target.sin6_family = libc::AF_INET6 as libc::sa_family_t;
		target.sin6_port = port.to_be();
		target.sin6_addr.s6_addr = address.octets();
		storage
	}

	#[test]
	fn an_ipv6_address_counts_as_the_ipv4_address_it_reaches() {
		let length = mem::size_of::<libc::sockaddr_in6>();
		for address in [Ipv4Addr::LOCALHOST, Ipv4Addr::new(192, 0, 2, 7)] {
			let storage = ipv6(address.to_ipv6_mapped(), 80);
			let expected = (u32::from_ne_bytes(address.octets()), 80);
			assert_eq!(ipv4_destination(&storage, length).ok(), Some(Some(expected)));
			assert!(ipv4_destination(&storage, length - 1).is_err());
		}
		let compatible = Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0x7f00, 1);
		for address in [Ipv6Addr::LOCALHOST, Ipv6Addr::UNSPECIFIED, compatible] {
			assert!(ipv4_destination(&ipv6(address, 80), length).is_err());
		}
	}
}
