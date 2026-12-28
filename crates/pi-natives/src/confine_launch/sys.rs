//! Thin system-call wrappers that neither allocate nor panic.
//!
//! Everything after the launcher's first `fork` runs in a copy of a
//! multi-threaded process in which only the forking thread exists, so a lock
//! another thread held stays locked for good. These wrappers call the kernel
//! directly and keep their buffers on the stack.

use std::{ffi::CStr, mem};

use libc::{c_int, c_long, c_void, pid_t};

/// An `errno` value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Errno(pub i32);

pub type SysResult<T> = Result<T, Errno>;

pub fn errno() -> Errno {
	// SAFETY: errno is thread-local and always readable.
	Errno(unsafe { *libc::__errno_location() })
}

/// Turn a `-1` return into the current `errno`.
pub fn check(value: c_long) -> SysResult<c_long> {
	if value == -1 { Err(errno()) } else { Ok(value) }
}

/// An owned descriptor, closed on drop.
#[derive(Debug)]
pub struct Fd(pub c_int);

impl Drop for Fd {
	fn drop(&mut self) {
		// SAFETY: this value owns the descriptor.
		unsafe { libc::close(self.0) };
	}
}

fn owned(value: c_long) -> SysResult<Fd> {
	check(value).map(|fd| Fd(fd as c_int))
}

/// `struct mount_attr`.
#[repr(C)]
#[derive(Default)]
pub struct MountAttr {
	pub attr_set:    u64,
	pub attr_clr:    u64,
	pub propagation: u64,
	pub userns_fd:   u64,
}

pub const MOUNT_ATTR_RDONLY: u64 = 0x1;
pub const MOUNT_ATTR_NOSUID: u64 = 0x2;
pub const MOUNT_ATTR_NODEV: u64 = 0x4;
const OPEN_TREE_CLONE: u32 = 1;
const AT_RECURSIVE: u32 = 0x8000;
const MOVE_MOUNT_F_EMPTY_PATH: u32 = 0x4;
const MOVE_MOUNT_T_EMPTY_PATH: u32 = 0x40;
const RESOLVE_IN_ROOT: u64 = 0x10;

pub fn openat(dir: c_int, path: &CStr, flags: c_int, mode: libc::mode_t) -> SysResult<Fd> {
	// SAFETY: path is NUL-terminated and outlives the call.
	owned(unsafe {
		libc::syscall(libc::SYS_openat, dir, path.as_ptr(), flags | libc::O_CLOEXEC, mode as c_int)
	})
}

/// Open `path` as a program whose root directory is `root` would see it.
pub fn open_in_root(root: c_int, path: &CStr, flags: c_int) -> SysResult<Fd> {
	let how: [u64; 3] = [(flags | libc::O_CLOEXEC) as u64, 0, RESOLVE_IN_ROOT];
	// SAFETY: path is NUL-terminated; how is a live open_how of the size passed.
	owned(unsafe {
		libc::syscall(libc::SYS_openat2, root, path.as_ptr(), how.as_ptr(), mem::size_of_val(&how))
	})
}

/// A detached recursive copy of the mount tree at `path`.
pub fn clone_tree(dir: c_int, path: &CStr) -> SysResult<Fd> {
	let flags = OPEN_TREE_CLONE | libc::O_CLOEXEC as u32 | AT_RECURSIVE | libc::AT_EMPTY_PATH as u32;
	// SAFETY: path is NUL-terminated and outlives the call.
	owned(unsafe { libc::syscall(libc::SYS_open_tree, dir, path.as_ptr(), flags) })
}

/// Add `attributes` to the mount tree `tree`, submounts included.
pub fn restrict_tree(tree: c_int, attributes: u64) -> SysResult<()> {
	let attr = MountAttr { attr_set: attributes, ..MountAttr::default() };
	let flags = libc::AT_EMPTY_PATH as u32 | AT_RECURSIVE;
	// SAFETY: attr is a live mount_attr of the size passed.
	check(unsafe {
		libc::syscall(
			libc::SYS_mount_setattr,
			tree,
			c"".as_ptr(),
			flags,
			&raw const attr,
			mem::size_of::<MountAttr>(),
		)
	})
	.map(drop)
}

/// Add `attributes` to the mount at `path` alone.
pub fn restrict_mount(path: &CStr, attributes: u64) -> SysResult<()> {
	let attr = MountAttr { attr_set: attributes, ..MountAttr::default() };
	// SAFETY: path is NUL-terminated; attr is a live mount_attr of the size passed.
	check(unsafe {
		libc::syscall(
			libc::SYS_mount_setattr,
			libc::AT_FDCWD,
			path.as_ptr(),
			0,
			&raw const attr,
			mem::size_of::<MountAttr>(),
		)
	})
	.map(drop)
}

/// Attach the detached tree `tree` on the open mount point `target`.
pub fn attach_tree(tree: c_int, target: c_int) -> SysResult<()> {
	// SAFETY: both paths are empty and both descriptors are open.
	check(unsafe {
		libc::syscall(
			libc::SYS_move_mount,
			tree,
			c"".as_ptr(),
			target,
			c"".as_ptr(),
			MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
		)
	})
	.map(drop)
}

pub fn fstat(fd: c_int) -> SysResult<libc::stat> {
	// SAFETY: zero is a valid stat value.
	let mut stat: libc::stat = unsafe { mem::zeroed() };
	// SAFETY: stat is writable for its full size.
	check(c_long::from(unsafe { libc::fstat(fd, &raw mut stat) }))?;
	Ok(stat)
}

/// The file `path` itself, not what a link there leads to.
pub fn lstatat(dir: c_int, path: &CStr) -> SysResult<libc::stat> {
	// SAFETY: zero is a valid stat value.
	let mut stat: libc::stat = unsafe { mem::zeroed() };
	// SAFETY: path is NUL-terminated and stat is writable for its full size.
	check(c_long::from(unsafe {
		libc::fstatat(dir, path.as_ptr(), &raw mut stat, libc::AT_SYMLINK_NOFOLLOW)
	}))?;
	Ok(stat)
}

/// The `statfs` magic number of the filesystem that holds `fd`.
pub fn filesystem_type(fd: c_int) -> SysResult<libc::c_long> {
	// SAFETY: zero is a valid statfs value.
	let mut stat: libc::statfs = unsafe { mem::zeroed() };
	// SAFETY: stat is writable for its full size.
	check(c_long::from(unsafe { libc::fstatfs(fd, &raw mut stat) }))?;
	Ok(stat.f_type)
}

pub fn is_procfs(fd: c_int) -> bool {
	filesystem_type(fd) == Ok(libc::PROC_SUPER_MAGIC)
}

/// The id of the mount `fd` was opened through, as `/proc/self/mountinfo` lists
/// it. No two mounts that exist at the same time share one.
pub fn mount_id(fd: c_int) -> SysResult<u64> {
	const STATX_MNT_ID: u32 = 0x1000;
	/// Offsets of `stx_mask` and `stx_mnt_id`, and the size of `struct statx`.
	const MASK: usize = 0;
	const MOUNT_ID: usize = 144 / 8;
	const WORDS: usize = 256 / 8;
	let mut stat = [0u64; WORDS];
	let flags = libc::AT_EMPTY_PATH | libc::AT_STATX_DONT_SYNC;
	// SAFETY: the path is empty and NUL-terminated; stat has the size and alignment
	// of a struct statx.
	check(unsafe {
		libc::syscall(libc::SYS_statx, fd, c"".as_ptr(), flags, STATX_MNT_ID, stat.as_mut_ptr())
	})?;
	if stat[MASK] as u32 & STATX_MNT_ID == 0 {
		return Err(Errno(libc::ENOSYS));
	}
	Ok(stat[MOUNT_ID])
}

/// Add the id of every mount this process can see to `mounts`, without growing
/// it. `proc` is a `/proc` that shows this process.
pub fn list_mounts(proc: c_int, mounts: &mut Vec<u64>) -> SysResult<()> {
	let file = openat(proc, c"self/mountinfo", libc::O_RDONLY, 0)?;
	let mut buffer = [0u8; 4096];
	// Each line starts with the mount's id.
	let mut id = Some(0u64);
	loop {
		let length = read(file.0, &mut buffer)?;
		if length == 0 {
			return Ok(());
		}
		for byte in &buffer[..length] {
			match (byte, id) {
				(b'\n', _) => id = Some(0),
				(b'0'..=b'9', Some(value)) => id = Some(10 * value + u64::from(byte - b'0')),
				(_, Some(value)) => {
					if mounts.len() == mounts.capacity() {
						return Err(Errno(libc::E2BIG));
					}
					mounts.push(value);
					id = None;
				},
				(_, None) => {},
			}
		}
	}
}

pub fn mkdirat(dir: c_int, path: &CStr, mode: libc::mode_t) -> SysResult<()> {
	// SAFETY: path is NUL-terminated.
	check(c_long::from(unsafe { libc::mkdirat(dir, path.as_ptr(), mode) })).map(drop)
}

pub fn readlinkat(dir: c_int, path: &CStr, buffer: &mut [u8]) -> SysResult<usize> {
	// SAFETY: buffer is writable for its length.
	check(unsafe { libc::readlinkat(dir, path.as_ptr(), buffer.as_mut_ptr().cast(), buffer.len()) }
		as c_long)
	.map(|length| length as usize)
}

pub fn read(fd: c_int, buffer: &mut [u8]) -> SysResult<usize> {
	loop {
		// SAFETY: buffer is writable for its length.
		match check(unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) } as c_long) {
			Err(Errno(libc::EINTR)) => {},
			result => return result.map(|length| length as usize),
		}
	}
}

pub fn write_all(fd: c_int, mut data: &[u8]) -> SysResult<()> {
	while !data.is_empty() {
		// SAFETY: data is readable for its length.
		match check(unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) } as c_long) {
			Err(Errno(libc::EINTR)) => {},
			Err(error) => return Err(error),
			Ok(written) => data = &data[(written as usize).min(data.len())..],
		}
	}
	Ok(())
}

/// Write `data` to an existing file.
pub fn write_file(dir: c_int, path: &CStr, data: &[u8]) -> SysResult<()> {
	let file = openat(dir, path, libc::O_WRONLY, 0)?;
	write_all(file.0, data)
}

/// The read end and the write end of a pipe.
pub fn pipe() -> SysResult<(Fd, Fd)> {
	let mut fds = [-1; 2];
	// SAFETY: fds holds two descriptors.
	check(c_long::from(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }))?;
	Ok((Fd(fds[0]), Fd(fds[1])))
}

pub fn monotonic_milliseconds() -> i64 {
	let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
	// SAFETY: now is live. This clock always exists.
	unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
	now.tv_sec * 1000 + now.tv_nsec / 1_000_000
}

/// A connected pair of `SOCK_SEQPACKET` sockets.
pub fn socket_pair() -> SysResult<(Fd, Fd)> {
	let mut fds = [-1; 2];
	// SAFETY: fds holds two descriptors.
	check(c_long::from(unsafe {
		libc::socketpair(
			libc::AF_UNIX,
			libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
			0,
			fds.as_mut_ptr(),
		)
	}))?;
	Ok((Fd(fds[0]), Fd(fds[1])))
}

/// One launcher message: a kind and up to three numbers.
pub type Message = [i32; 4];

/// A message and what the kernel attached to it.
pub struct Received {
	pub message:    Message,
	pub descriptor: Option<Fd>,
	/// The sender's process id in the receiver's numbering, or 0 on a socket
	/// that does not name senders.
	pub sender:     pid_t,
}

/// Room for one descriptor and one `ucred`.
const CONTROL_LENGTH: usize = 64;

#[repr(C, align(8))]
struct Control([u8; CONTROL_LENGTH]);

/// Have the kernel name the sender of every message `socket` receives.
pub fn name_senders(socket: c_int) -> SysResult<()> {
	let on: c_int = 1;
	// SAFETY: on is live for the size passed.
	check(c_long::from(unsafe {
		libc::setsockopt(
			socket,
			libc::SOL_SOCKET,
			libc::SO_PASSCRED,
			(&raw const on).cast(),
			mem::size_of::<c_int>() as libc::socklen_t,
		)
	}))
	.map(drop)
}

/// Send `message`, passing `descriptor` along when given.
pub fn send_message(socket: c_int, message: &Message, descriptor: Option<c_int>) -> SysResult<()> {
	let mut iov = libc::iovec {
		iov_base: message.as_ptr().cast_mut().cast::<c_void>(),
		iov_len:  mem::size_of_val(message),
	};
	let mut control = Control([0; CONTROL_LENGTH]);
	// SAFETY: zero is a valid msghdr value.
	let mut header: libc::msghdr = unsafe { mem::zeroed() };
	header.msg_iov = &raw mut iov;
	header.msg_iovlen = 1;
	if let Some(descriptor) = descriptor {
		header.msg_control = control.0.as_mut_ptr().cast();
		// SAFETY: CMSG_SPACE only computes a size.
		header.msg_controllen = unsafe { libc::CMSG_SPACE(4) } as _;
		// SAFETY: the control buffer is large enough for one descriptor and aligned for
		// cmsghdr.
		unsafe {
			let cmsg = libc::CMSG_FIRSTHDR(&raw const header);
			(*cmsg).cmsg_level = libc::SOL_SOCKET;
			(*cmsg).cmsg_type = libc::SCM_RIGHTS;
			(*cmsg).cmsg_len = libc::CMSG_LEN(4) as _;
			libc::CMSG_DATA(cmsg)
				.cast::<c_int>()
				.write_unaligned(descriptor);
		}
	}
	// SAFETY: header points at live buffers.
	check(unsafe { libc::sendmsg(socket, &raw const header, libc::MSG_NOSIGNAL) } as c_long)
		.map(drop)
}

/// Receive a message; `None` at end of file.
pub fn receive_message(socket: c_int) -> SysResult<Option<Received>> {
	let mut message: Message = [0; 4];
	let mut iov =
		libc::iovec { iov_base: message.as_mut_ptr().cast(), iov_len: mem::size_of_val(&message) };
	let mut control = Control([0; CONTROL_LENGTH]);
	// SAFETY: zero is a valid msghdr value.
	let mut header: libc::msghdr = unsafe { mem::zeroed() };
	header.msg_iov = &raw mut iov;
	header.msg_iovlen = 1;
	header.msg_control = control.0.as_mut_ptr().cast();
	header.msg_controllen = CONTROL_LENGTH as _;
	let length = loop {
		// SAFETY: header points at live, writable buffers.
		let result = unsafe { libc::recvmsg(socket, &raw mut header, libc::MSG_CMSG_CLOEXEC) };
		match check(result as c_long) {
			Err(Errno(libc::EINTR)) => {},
			result => break result?,
		}
	};
	let mut received = (length as usize == mem::size_of::<Message>()).then_some(Received {
		message,
		descriptor: None,
		sender: 0,
	});
	// SAFETY: the kernel filled the control buffer up to msg_controllen, and each
	// payload is read as the type its header states.
	unsafe {
		let mut cmsg = libc::CMSG_FIRSTHDR(&raw const header);
		while !cmsg.is_null() {
			let data = libc::CMSG_DATA(cmsg);
			match ((*cmsg).cmsg_level, (*cmsg).cmsg_type) {
				(libc::SOL_SOCKET, libc::SCM_RIGHTS) => {
					let descriptor = Fd(data.cast::<c_int>().read_unaligned());
					if let Some(received) = &mut received {
						received.descriptor = Some(descriptor);
					}
				},
				(libc::SOL_SOCKET, libc::SCM_CREDENTIALS) => {
					if let Some(received) = &mut received {
						received.sender = data.cast::<libc::ucred>().read_unaligned().pid;
					}
				},
				_ => {},
			}
			cmsg = libc::CMSG_NXTHDR(&raw const header, cmsg);
		}
	}
	Ok(received)
}

/// Linux 6.9 and later: refer to one thread rather than its process.
pub const PIDFD_THREAD: u32 = libc::O_EXCL as u32;

pub fn pidfd_open(pid: pid_t, flags: u32) -> SysResult<Fd> {
	// SAFETY: plain integer arguments.
	owned(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, flags) })
}

pub fn pidfd_kill(pidfd: c_int, signal: c_int) -> SysResult<()> {
	// SAFETY: a null siginfo asks for the kill(2) behaviour.
	check(unsafe {
		libc::syscall(libc::SYS_pidfd_send_signal, pidfd, signal, std::ptr::null::<c_void>(), 0)
	})
	.map(drop)
}

/// Close every descriptor from 3 up except those in `keep`, which is sorted in
/// place.
pub fn close_others(keep: &mut [c_int]) {
	keep.sort_unstable();
	let mut next = 3u32;
	for fd in keep.iter().filter(|fd| **fd >= 3) {
		let fd = *fd as u32;
		if fd > next {
			// SAFETY: closing descriptors this process no longer uses.
			unsafe { libc::syscall(libc::SYS_close_range, next, fd - 1, 0) };
		}
		next = fd + 1;
	}
	// SAFETY: as above.
	unsafe { libc::syscall(libc::SYS_close_range, next, u32::MAX, 0) };
}

const CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// Set the permitted and effective capabilities; inheritable ones are cleared.
pub fn set_capabilities(effective: u64, permitted: u64) -> SysResult<()> {
	let header: [u32; 2] = [CAPABILITY_VERSION_3, 0];
	let data: [u32; 6] = [
		effective as u32,
		permitted as u32,
		0,
		(effective >> 32) as u32,
		(permitted >> 32) as u32,
		0,
	];
	// SAFETY: header and data have the layout capset expects for version 3.
	check(unsafe { libc::syscall(libc::SYS_capset, header.as_ptr(), data.as_ptr()) }).map(drop)
}

/// `/proc`-style decimal text of `value` followed by `suffix` and a NUL.
pub fn number_path<const N: usize>(prefix: &[u8], value: i64, suffix: &[u8]) -> [u8; N] {
	let mut digits = [0u8; 20];
	let mut start = digits.len();
	let mut rest = value.unsigned_abs();
	loop {
		start -= 1;
		digits[start] = b'0' + (rest % 10) as u8;
		rest /= 10;
		if rest == 0 {
			break;
		}
	}
	let mut path = [0u8; N];
	let parts = prefix.iter().chain(&digits[start..]).chain(suffix);
	// The last byte stays NUL.
	for (slot, byte) in path.iter_mut().take(N.saturating_sub(1)).zip(parts) {
		*slot = *byte;
	}
	path
}

/// The C string at the start of a NUL-padded buffer.
pub fn c_path(buffer: &[u8]) -> &CStr {
	CStr::from_bytes_until_nul(buffer).unwrap_or(c"")
}

/// Ends the process when dropped, so a panic in a forked child can never unwind
/// into the caller's copy of the runtime.
pub struct ExitOnUnwind;

impl Drop for ExitOnUnwind {
	fn drop(&mut self) {
		exit(70);
	}
}

pub fn exit(code: c_int) -> ! {
	// SAFETY: ends this process without running the runtime's exit handlers.
	unsafe { libc::_exit(code) }
}
