//! The seccomp filter of a confined program.
//!
//! The filter can only see register values, so it sorts system calls into three
//! groups: refused outright, handed to the broker because the decision needs a
//! path or an address in memory, and allowed. A call newer than the last one
//! reviewed here is refused as unimplemented, because it may be another way to
//! do something the broker must see.

use libc::{c_long, sock_filter};

use super::sys::{Fd, SysResult, check};

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;

/// `file_setattr`, the newest system call checked against the rules below.
const LAST_REVIEWED_CALL: u32 = 469;

/// How far the program may reach the network. See `ConfineNetworkMode` in
/// `packages/coding-agent/src/tools/confine-sandbox.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
	/// A network namespace of its own with no interface up.
	None,
	/// Outbound TCP to other hosts, over the host's network.
	Internet,
	/// The host's network without limits.
	Open,
}

const LOAD_WORD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
const JUMP_EQUAL: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
const JUMP_GREATER: u16 = (libc::BPF_JMP | libc::BPF_JGT | libc::BPF_K) as u16;
const MASK: u16 = (libc::BPF_ALU | libc::BPF_AND | libc::BPF_K) as u16;
const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;

const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
const BROKER: u32 = libc::SECCOMP_RET_USER_NOTIF;

const fn refuse(errno: i32) -> u32 {
	libc::SECCOMP_RET_ERRNO | errno as u32
}

const fn op(code: u16, k: u32, jt: u8, jf: u8) -> sock_filter {
	sock_filter { code, jt, jf, k }
}

/// A test on 32 bits of an argument: whether `word & mask` equals `value`, or
/// differs from it. Both supported architectures are little-endian.
struct Test {
	offset: u32,
	mask:   u32,
	value:  u32,
	equal:  bool,
}

const fn low(argument: u32) -> u32 {
	16 + 8 * argument
}

const fn is(argument: u32, value: i32) -> Test {
	Test { offset: low(argument), mask: u32::MAX, value: value as u32, equal: true }
}

const fn any_bit(argument: u32, bits: u32) -> Test {
	Test { offset: low(argument), mask: bits, value: 0, equal: false }
}

/// The low four bits of a socket type; the others are flags.
const fn socket_type(argument: u32, value: i32) -> Test {
	Test { offset: low(argument), mask: 0xf, value: value as u32, equal: true }
}

/// Instructions one test compiles to.
const TEST_LENGTH: usize = 3;

struct Program(Vec<sock_filter>);

impl Program {
	/// For `call`, take the action of the first rule whose tests all hold, or
	/// `otherwise`.
	fn on(&mut self, call: c_long, rules: &[(&[Test], u32)], otherwise: u32) {
		let mut body = Vec::new();
		for (tests, action) in rules {
			for (index, test) in tests.iter().enumerate() {
				// To the instruction after this rule's return.
				let next =
					u8::try_from((tests.len() - index - 1) * TEST_LENGTH + 1).expect("short rule");
				let (jt, jf) = if test.equal { (0, next) } else { (next, 0) };
				body.push(op(LOAD_WORD, test.offset, 0, 0));
				body.push(op(MASK, test.mask, 0, 0));
				body.push(op(JUMP_EQUAL, test.value, jt, jf));
			}
			body.push(op(RETURN, *action, 0, 0));
		}
		body.push(op(RETURN, otherwise, 0, 0));
		let length = u8::try_from(body.len()).expect("short rule list");
		self.0.push(op(JUMP_EQUAL, call as u32, 0, length));
		self.0.append(&mut body);
	}

	fn all(&mut self, calls: &[c_long], action: u32) {
		for call in calls {
			self.on(*call, &[], action);
		}
	}
}

#[cfg(target_arch = "x86_64")]
const RENAMEAT: c_long = libc::SYS_renameat;
#[cfg(target_arch = "aarch64")]
const RENAMEAT: c_long = 38;

/// Missing from `libc` for arm64.
pub const FCHMODAT2: c_long = 452;

const TCP_FASTOPEN: i32 = 23;
const TCP_FASTOPEN_CONNECT: i32 = 30;

/// `CLONE_NEW*`, except `CLONE_NEWTIME`, which `clone` reads as part of the
/// exit signal.
const NEW_NAMESPACES: u32 = 0x7e02_0000;
const CLONE_NEWTIME: u32 = 0x80;

/// The type byte of an `ioctl` number.
const IOCTL_TYPE: u32 = 0xff00;
/// btrfs and bcachefs calls create named subvolumes, which the broker would not
/// see. The three btrfs numbers that share file data are used by `cp`.
const NAMING_IOCTLS: [u32; 2] = [0x94 << 8, 0xbc << 8];
const DATA_IOCTLS: [u32; 3] = [0x4004_9409, 0x4020_940d, 0xc018_9436];
/// Calls that change a file's metadata through a descriptor that only reads it,
/// such as `FS_IOC_SETFLAGS` and `FS_IOC_ENABLE_VERITY`.
const METADATA_IOCTLS: [u32; 2] = [(b'f' as u32) << 8, (b'v' as u32) << 8];
/// Those of the same types that only read: `FS_IOC_GETFLAGS`, its 32-bit form,
/// `FS_IOC_GETVERSION`, and `FS_IOC_FIEMAP`.
const READING_IOCTLS: [u32; 4] = [0x8008_6601, 0x8004_6601, 0x8008_7601, 0xc020_660b];
/// `FS_IOC_FSSETXATTR`, and `OCFS2_IOC_REFLINK`, which creates a named file.
const OTHER_IOCTLS: [u32; 2] = [0x401c_5820, 0x4018_6f04];

/// A lease or a delegation lets a program delay every other process that opens
/// the file.
const F_SETLEASE: i32 = 1024;
const F_SETDELEG: i32 = 1040;
/// Success, without carrying the call out.
const PRETEND: u32 = refuse(0);

/// Build the filter.
pub fn build(network: Network) -> Vec<sock_filter> {
	let mut program = Program(vec![
		op(LOAD_WORD, 4, 0, 0),
		op(JUMP_EQUAL, AUDIT_ARCH, 1, 0),
		// 32-bit system calls have other numbers.
		op(RETURN, refuse(libc::ENOSYS), 0, 0),
		op(LOAD_WORD, 0, 0, 0),
		// Includes the x32 calls, whose numbers have a high bit set.
		op(JUMP_GREATER, LAST_REVIEWED_CALL, 0, 1),
		op(RETURN, refuse(libc::ENOSYS), 0, 0),
	]);

	// Second ways to open, create, or mount that take their arguments in memory.
	// Programs fall back to the calls handled below.
	program.all(
		&[
			libc::SYS_openat2,
			libc::SYS_clone3,
			libc::SYS_io_uring_setup,
			libc::SYS_io_uring_enter,
			libc::SYS_io_uring_register,
			libc::SYS_open_tree,
			libc::SYS_move_mount,
			libc::SYS_fsopen,
			libc::SYS_fsconfig,
			libc::SYS_fsmount,
			libc::SYS_fspick,
			libc::SYS_mount_setattr,
			467, // open_tree_attr
			// Second ways to change a file's metadata.
			463, // setxattrat
			466, // removexattrat
			469, // file_setattr
		],
		refuse(libc::ENOSYS),
	);
	// Changing the sandbox, reading or driving another process, and kernel state
	// that no namespace separates.
	program.all(
		&[
			libc::SYS_mount,
			libc::SYS_umount2,
			libc::SYS_pivot_root,
			libc::SYS_chroot,
			libc::SYS_setns,
			libc::SYS_ptrace,
			libc::SYS_process_vm_readv,
			libc::SYS_process_vm_writev,
			libc::SYS_pidfd_getfd,
			libc::SYS_kcmp,
			libc::SYS_keyctl,
			libc::SYS_add_key,
			libc::SYS_request_key,
			libc::SYS_bpf,
			libc::SYS_perf_event_open,
			libc::SYS_userfaultfd,
			libc::SYS_syslog,
			libc::SYS_open_by_handle_at,
			libc::SYS_fanotify_init,
			libc::SYS_quotactl,
			443, // quotactl_fd
			libc::SYS_acct,
			libc::SYS_swapon,
			libc::SYS_swapoff,
			libc::SYS_reboot,
			libc::SYS_kexec_load,
			libc::SYS_kexec_file_load,
			libc::SYS_init_module,
			libc::SYS_finit_module,
			libc::SYS_delete_module,
		],
		refuse(libc::EPERM),
	);
	program.on(libc::SYS_clone, &[(&[any_bit(0, NEW_NAMESPACES)], refuse(libc::EPERM))], ALLOW);
	program.on(
		libc::SYS_unshare,
		&[(&[any_bit(0, NEW_NAMESPACES | CLONE_NEWTIME)], refuse(libc::EPERM))],
		ALLOW,
	);
	let ioctl_type =
		|kind: u32| [Test { offset: low(1), mask: IOCTL_TYPE, value: kind, equal: true }];
	program.on(
		libc::SYS_ioctl,
		&[
			// Typing into a terminal another process reads.
			(&[is(1, libc::TIOCSTI as i32)], refuse(libc::EPERM)),
			(&[is(1, libc::TIOCLINUX as i32)], refuse(libc::EPERM)),
			(&[is(1, DATA_IOCTLS[0] as i32)], ALLOW),
			(&[is(1, DATA_IOCTLS[1] as i32)], ALLOW),
			(&[is(1, DATA_IOCTLS[2] as i32)], ALLOW),
			(&ioctl_type(NAMING_IOCTLS[0]), refuse(libc::EPERM)),
			(&ioctl_type(NAMING_IOCTLS[1]), refuse(libc::EPERM)),
			(&[is(1, READING_IOCTLS[0] as i32)], ALLOW),
			(&[is(1, READING_IOCTLS[1] as i32)], ALLOW),
			(&[is(1, READING_IOCTLS[2] as i32)], ALLOW),
			(&[is(1, READING_IOCTLS[3] as i32)], ALLOW),
			(&ioctl_type(METADATA_IOCTLS[0]), refuse(libc::EOPNOTSUPP)),
			(&ioctl_type(METADATA_IOCTLS[1]), refuse(libc::EOPNOTSUPP)),
			(&[is(1, OTHER_IOCTLS[0] as i32)], refuse(libc::EOPNOTSUPP)),
			(&[is(1, OTHER_IOCTLS[1] as i32)], refuse(libc::EOPNOTSUPP)),
		],
		ALLOW,
	);
	program.on(
		libc::SYS_fcntl,
		&[(&[is(1, F_SETLEASE)], refuse(libc::EPERM)), (&[is(1, F_SETDELEG)], refuse(libc::EPERM))],
		ALLOW,
	);
	// The launcher's limit keeps a crash from starting the host's crash handler.
	let core = libc::RLIMIT_CORE as i32;
	let new_limit_high = Test { offset: low(2) + 4, mask: u32::MAX, value: 0, equal: false };
	program.on(libc::SYS_setrlimit, &[(&[is(0, core)], PRETEND)], ALLOW);
	program.on(
		libc::SYS_prlimit64,
		&[(&[is(1, core), any_bit(2, u32::MAX)], PRETEND), (&[is(1, core), new_limit_high], PRETEND)],
		ALLOW,
	);

	// An O_PATH descriptor only names a file, as a path does: whatever opens or
	// changes the file through it comes to the broker again. The broker could not
	// return one.
	let names_only = |flags: u32| [any_bit(flags, libc::O_PATH as u32)];
	program.on(libc::SYS_openat, &[(&names_only(2), ALLOW)], BROKER);
	#[cfg(target_arch = "x86_64")]
	program.on(libc::SYS_open, &[(&names_only(1), ALLOW)], BROKER);
	program.all(
		&[
			libc::SYS_mkdirat,
			libc::SYS_mknodat,
			libc::SYS_symlinkat,
			libc::SYS_linkat,
			libc::SYS_unlinkat,
			RENAMEAT,
			libc::SYS_renameat2,
			libc::SYS_truncate,
			libc::SYS_bind,
			libc::SYS_connect,
			libc::SYS_fchmod,
			libc::SYS_fchmodat,
			FCHMODAT2,
			libc::SYS_fchown,
			libc::SYS_fchownat,
			libc::SYS_utimensat,
			libc::SYS_setxattr,
			libc::SYS_lsetxattr,
			libc::SYS_fsetxattr,
			libc::SYS_removexattr,
			libc::SYS_lremovexattr,
			libc::SYS_fremovexattr,
			libc::SYS_inotify_add_watch,
		],
		BROKER,
	);
	#[cfg(target_arch = "x86_64")]
	program.all(
		&[
			libc::SYS_creat,
			libc::SYS_mkdir,
			libc::SYS_mknod,
			libc::SYS_symlink,
			libc::SYS_link,
			libc::SYS_unlink,
			libc::SYS_rmdir,
			libc::SYS_rename,
			libc::SYS_chmod,
			libc::SYS_chown,
			libc::SYS_lchown,
			libc::SYS_utime,
			libc::SYS_utimes,
			libc::SYS_futimesat,
		],
		BROKER,
	);

	network_rules(&mut program, network);
	program.0.push(op(RETURN, ALLOW, 0, 0));
	program.0
}

fn network_rules(program: &mut Program, network: Network) {
	let unsupported = refuse(libc::EPROTONOSUPPORT);
	// A Unix datagram names its destination inside each message, where the filter
	// cannot read it. Other Unix sockets connect, which the broker checks. The
	// kernel makes a raw Unix socket a datagram socket.
	let connecting_unix = |kind: i32| [is(0, libc::AF_UNIX), socket_type(1, kind)];
	let (unix_stream, unix_packet) =
		(connecting_unix(libc::SOCK_STREAM), connecting_unix(libc::SOCK_SEQPACKET));
	let inet: &[(&[Test], u32)] = if network == Network::Internet {
		// The broker sees where a TCP socket connects. Every other protocol can name
		// a destination per message, which the filter cannot read.
		&[
			(&[is(0, libc::AF_INET), socket_type(1, libc::SOCK_STREAM), is(2, 0)], ALLOW),
			(
				&[is(0, libc::AF_INET), socket_type(1, libc::SOCK_STREAM), is(2, libc::IPPROTO_TCP)],
				ALLOW,
			),
			(&[is(0, libc::AF_INET6), socket_type(1, libc::SOCK_STREAM), is(2, 0)], ALLOW),
			(
				&[is(0, libc::AF_INET6), socket_type(1, libc::SOCK_STREAM), is(2, libc::IPPROTO_TCP)],
				ALLOW,
			),
			(&[is(0, libc::AF_INET)], refuse(libc::EPROTONOSUPPORT)),
			(&[is(0, libc::AF_INET6)], refuse(libc::EPROTONOSUPPORT)),
		]
	} else {
		&[(&[is(0, libc::AF_INET)], ALLOW), (&[is(0, libc::AF_INET6)], ALLOW)]
	};
	let other_unix = [is(0, libc::AF_UNIX)];
	// Interface and route lookups, which name resolution makes.
	let route_tests = [is(0, libc::AF_NETLINK), is(2, libc::NETLINK_ROUTE)];
	let mut families: Vec<(&[Test], u32)> = vec![
		(&unix_stream, ALLOW),
		(&unix_packet, ALLOW),
		(&other_unix, unsupported),
		(&route_tests, ALLOW),
	];
	families.extend_from_slice(inet);
	// Other families, such as vsock and Bluetooth, are not separated by a network
	// namespace.
	program.on(libc::SYS_socket, &families, refuse(libc::EAFNOSUPPORT));
	program.on(libc::SYS_socketpair, &[(&unix_stream, ALLOW), (&unix_packet, ALLOW)], unsupported);
	if network != Network::Internet {
		return;
	}
	// Listening on an unbound socket binds it.
	program.all(&[libc::SYS_listen], BROKER);
	// TCP Fast Open connects while sending.
	let fast_open = |flags: u32| [any_bit(flags, libc::MSG_FASTOPEN as u32)];
	let refused = refuse(libc::EOPNOTSUPP);
	program.on(libc::SYS_sendto, &[(&fast_open(3), refused)], ALLOW);
	program.on(libc::SYS_sendmsg, &[(&fast_open(2), refused)], ALLOW);
	program.on(libc::SYS_sendmmsg, &[(&fast_open(3), refused)], ALLOW);
	program.on(
		libc::SYS_setsockopt,
		&[
			(&[is(1, libc::IPPROTO_TCP), is(2, TCP_FASTOPEN)], refuse(libc::ENOPROTOOPT)),
			(&[is(1, libc::IPPROTO_TCP), is(2, TCP_FASTOPEN_CONNECT)], refuse(libc::ENOPROTOOPT)),
		],
		ALLOW,
	);
}

/// Apply `filter` to this thread, which must be the process's only one, and
/// return the descriptor the broker receives its calls from.
pub fn install(filter: &[sock_filter]) -> SysResult<Fd> {
	let program =
		libc::sock_fprog { len: filter.len() as u16, filter: filter.as_ptr().cast_mut() };
	// Without WAIT_KILLABLE_RECV a signal could make the program repeat a call the
	// broker already carried out.
	let flags =
		libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | libc::SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV;
	// SAFETY: program points at a live filter; the kernel copies and checks it.
	check(unsafe {
		libc::syscall(libc::SYS_seccomp, libc::SECCOMP_SET_MODE_FILTER, flags, &raw const program)
	})
	.map(|fd| Fd(fd as i32))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Run `filter` the way the kernel does, on the instructions it uses.
	fn run(filter: &[sock_filter], call: c_long, arguments: [u64; 6]) -> u32 {
		let mut data = [0u32; 16];
		data[0] = call as u32;
		data[1] = AUDIT_ARCH;
		for (index, value) in arguments.iter().enumerate() {
			data[4 + 2 * index] = *value as u32;
			data[5 + 2 * index] = (*value >> 32) as u32;
		}
		let (mut accumulator, mut at) = (0u32, 0usize);
		loop {
			let op = filter[at];
			at += 1;
			match op.code {
				LOAD_WORD => accumulator = data[op.k as usize / 4],
				MASK => accumulator &= op.k,
				JUMP_EQUAL => at += usize::from(if accumulator == op.k { op.jt } else { op.jf }),
				JUMP_GREATER => at += usize::from(if accumulator > op.k { op.jt } else { op.jf }),
				RETURN => return op.k,
				code => panic!("unexpected instruction {code}"),
			}
		}
	}

	#[test]
	fn sorts_calls_by_what_their_registers_show() {
		let filter = build(Network::None);
		let run = |call, arguments| run(&filter, call, arguments);
		for call in [libc::SYS_openat, libc::SYS_renameat2, libc::SYS_connect, libc::SYS_fchmod] {
			assert_eq!(run(call, [0; 6]), BROKER, "{call}");
		}
		let path_only = (libc::O_PATH | libc::O_DIRECTORY) as u64;
		assert_eq!(run(libc::SYS_openat, [0, 0, path_only, 0, 0, 0]), ALLOW);
		assert_eq!(run(libc::SYS_openat2, [0; 6]), refuse(libc::ENOSYS));
		assert_eq!(run(c_long::from(LAST_REVIEWED_CALL) + 1, [0; 6]), refuse(libc::ENOSYS));
		assert_eq!(run(0x4000_0000, [0; 6]), refuse(libc::ENOSYS));
		assert_eq!(run(libc::SYS_mount, [0; 6]), refuse(libc::EPERM));
		assert_eq!(run(libc::SYS_clone, [libc::SIGCHLD as u64, 0, 0, 0, 0, 0]), ALLOW);
		assert_eq!(
			run(libc::SYS_clone, [libc::CLONE_NEWUSER as u64, 0, 0, 0, 0, 0]),
			refuse(libc::EPERM)
		);
		let ioctl = |request: u64| run(libc::SYS_ioctl, [0, request, 0, 0, 0, 0]);
		// The kernel reads only 32 bits of the request.
		assert_eq!(ioctl(libc::TIOCSTI | 1 << 40), refuse(libc::EPERM));
		assert_eq!(ioctl(0x5000_940e), refuse(libc::EPERM), "btrfs subvolume creation");
		assert_eq!(ioctl(0x4004_9409), ALLOW, "FICLONE");
		assert_eq!(ioctl(libc::TIOCGWINSZ), ALLOW);
		assert_eq!(ioctl(0x4080_6685), refuse(libc::EOPNOTSUPP), "FS_IOC_ENABLE_VERITY");
		assert_eq!(ioctl(0x4008_7602), refuse(libc::EOPNOTSUPP), "FS_IOC_SETVERSION");
		assert_eq!(ioctl(0x8008_6601), ALLOW, "FS_IOC_GETFLAGS");
		assert_eq!(run(libc::SYS_read, [0; 6]), ALLOW);
		assert_eq!(run(libc::SYS_fcntl, [3, libc::F_GETFL as u64, 0, 0, 0, 0]), ALLOW);
		assert_eq!(run(libc::SYS_fcntl, [3, F_SETLEASE as u64, 0, 0, 0, 0]), refuse(libc::EPERM));
		let limit = |resource: u64, new: u64| run(libc::SYS_prlimit64, [0, resource, new, 0, 0, 0]);
		assert_eq!(limit(u64::from(libc::RLIMIT_CORE), 1 << 32), PRETEND);
		assert_eq!(limit(u64::from(libc::RLIMIT_CORE), 0), ALLOW);
		assert_eq!(limit(u64::from(libc::RLIMIT_NOFILE), 1), ALLOW);
	}

	#[test]
	fn limits_sockets_to_what_the_broker_can_check() {
		let socket = |network, domain: i32, kind: i32, protocol: i32| {
			run(&build(network), libc::SYS_socket, [
				domain as u64,
				(kind | libc::SOCK_CLOEXEC) as u64,
				protocol as u64,
				0,
				0,
				0,
			])
		};
		let refused = refuse(libc::EPROTONOSUPPORT);
		let (stream, datagram) = (libc::SOCK_STREAM, libc::SOCK_DGRAM);
		for network in [Network::None, Network::Internet, Network::Open] {
			assert_eq!(socket(network, libc::AF_UNIX, stream, 0), ALLOW);
			assert_eq!(socket(network, libc::AF_UNIX, libc::SOCK_SEQPACKET, 0), ALLOW);
			for kind in [datagram, libc::SOCK_RAW] {
				assert_eq!(socket(network, libc::AF_UNIX, kind, 0), refused);
				let pair = [libc::AF_UNIX as u64, kind as u64, 0, 0, 0, 0];
				assert_eq!(run(&build(network), libc::SYS_socketpair, pair), refused);
			}
			assert_eq!(socket(network, libc::AF_VSOCK, stream, 0), refuse(libc::EAFNOSUPPORT));
			assert_eq!(socket(network, libc::AF_NETLINK, libc::SOCK_RAW, 0), ALLOW);
			assert_eq!(
				socket(network, libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_KOBJECT_UEVENT),
				refuse(libc::EAFNOSUPPORT)
			);
			assert_eq!(socket(network, libc::AF_INET, stream, libc::IPPROTO_TCP), ALLOW);
		}
		assert_eq!(socket(Network::Open, libc::AF_INET, datagram, 0), ALLOW);
		for family in [libc::AF_INET, libc::AF_INET6] {
			assert_eq!(socket(Network::Internet, family, stream, 0), ALLOW);
			assert_eq!(socket(Network::Internet, family, datagram, 0), refused);
			assert_eq!(socket(Network::Internet, family, stream, libc::IPPROTO_SCTP), refused);
		}
		let internet = build(Network::Internet);
		let send = |flags: i32| run(&internet, libc::SYS_sendto, [3, 0, 0, flags as u64, 0, 0]);
		assert_eq!(send(libc::MSG_NOSIGNAL), ALLOW);
		assert_eq!(send(libc::MSG_FASTOPEN), refuse(libc::EOPNOTSUPP));
		assert_eq!(run(&internet, libc::SYS_connect, [0; 6]), BROKER);
		assert_eq!(run(&internet, libc::SYS_listen, [0; 6]), BROKER);
	}
}
