//! Building the sandbox and running a program in it.
//!
//! Four kinds of process take part:
//!
//! - The **launcher** is the calling process. It prepares everything that needs
//!   memory, forks the supervisor, and waits for the program's exit status.
//! - The **supervisor** creates the namespaces, assembles the filesystem, and
//!   then holds everything together: when the session's owner exits, when the
//!   launcher is killed before the program finished, or when a broker dies, it
//!   ends the PID namespace, and every process in it with it.
//! - The **init** process is PID 1 of the new PID namespace. It installs the
//!   filter, starts the program, reaps what the program leaves behind, and
//!   exits when nothing is left.
//! - The **brokers** answer the calls the filter hands over (see `broker`).
//!
//! Only the launcher may allocate: the others are forks of a multi-threaded
//! process (see `sys`).

use std::{
	ffi::{CStr, CString},
	fs, mem,
	os::unix::ffi::OsStrExt,
	path::{Component, Path},
	ptr,
	sync::atomic::{AtomicBool, AtomicI32, Ordering},
};

use libc::{c_char, c_int, pid_t, sock_filter};

use super::{
	ConfinedLaunchOptions, broker,
	filter::{self, Network},
	sys::{self, Errno, Fd, Received, SysResult, check},
};

/// Brokers answering in parallel, so one slow call does not hold up others.
const BROKERS: usize = 3;

/// Files that `/dev` holds. Terminals are left out: the sandbox has none.
const DEVICES: [&str; 5] = ["null", "zero", "full", "random", "urandom"];

/// One change to the new filesystem, in order. Paths are relative to its root.
enum Step {
	Directory {
		at: CString,
	},
	Symlink {
		at:     CString,
		target: CString,
	},
	/// Attach the host's tree at `source`.
	Bind {
		at:         CString,
		source:     CString,
		attributes: u64,
		id:         Option<(u64, u64)>,
	},
	/// Cover an existing file or directory with an empty, unreadable one.
	Hide {
		at: CString,
	},
	/// Cover or create a file with this content.
	File {
		at:      CString,
		content: Vec<u8>,
	},
	/// A new writable memory filesystem.
	Memory {
		at: CString,
	},
}

impl Step {
	const fn at(&self) -> &CString {
		match self {
			Self::Directory { at }
			| Self::Symlink { at, .. }
			| Self::Bind { at, .. }
			| Self::Hide { at }
			| Self::File { at, .. }
			| Self::Memory { at } => at,
		}
	}
}

/// More mounts than any host's system directories hold.
const MAX_MOUNTS: usize = 4096;

struct Plan {
	steps:       Vec<Step>,
	/// Host trees for the `Bind` steps, opened before the host is out of reach.
	trees:       Vec<c_int>,
	staging:     CString,
	shared:      Vec<CString>,
	network:     Network,
	nameservers: Vec<u32>,
	filter:      Vec<sock_filter>,
	/// The ids of the new filesystem's mounts, once it is complete. Has room for
	/// [`MAX_MOUNTS`], since only the launcher may allocate.
	mounts:      Vec<u64>,
	readable:    Vec<CString>,
	started:     Option<&'static AtomicBool>,
	lock:        Option<CString>,
	cwd:         CString,
	argv:        Vec<CString>,
	owner:       pid_t,
	uid_map:     String,
	gid_map:     String,
	last_cap:    i32,
}

/// Where a launch failed; the text completes "could not …".
#[derive(Clone, Copy)]
#[repr(i32)]
enum Stage {
	Watch,
	Namespaces,
	Identity,
	Mounts,
	Source,
	RootChanged,
	Step,
	Init,
	Proc,
	Enter,
	Privileges,
	Filter,
	Broker,
	WorkingDirectory,
	Program,
}

const STAGES: [&str; 15] = [
	"watch the session that started it",
	"create its namespaces",
	"map its user",
	"assemble its filesystem",
	"open a host directory",
	"use a shared directory, which was moved or replaced since the session started",
	"place a directory",
	"start its first process",
	"mount its own /proc",
	"enter its filesystem",
	"give up its privileges",
	"install its system-call filter",
	"start its broker",
	"enter the working directory",
	"run the program",
];

/// Message kinds between the processes; see [`sys::Message`].
const FAILED: i32 = 1;
const READY: i32 = 2;
const EXITED: i32 = 3;
const SIGNAL: i32 = 4;

/// An index into [`STAGES`], the error, and the step it concerns or -1.
type Failure = (i32, Errno, i32);

trait At<T> {
	fn at(self, stage: Stage) -> Result<T, Failure>;
}

impl<T> At<T> for SysResult<T> {
	fn at(self, stage: Stage) -> Result<T, Failure> {
		self.map_err(|error| (stage as i32, error, -1))
	}
}

fn c_string(value: impl AsRef<[u8]>) -> Result<CString, String> {
	CString::new(value.as_ref()).map_err(|_| "a path or argument contains a NUL byte".to_owned())
}

/// `path` relative to the new root.
fn relative(path: &Path) -> Result<CString, String> {
	if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
		return Err(format!("not a canonical absolute path: {}", path.display()));
	}
	let relative = path.strip_prefix("/").unwrap_or(path);
	if relative.as_os_str().is_empty() {
		return Err("the filesystem root cannot be shared".to_owned());
	}
	c_string(relative.as_os_str().as_bytes())
}

fn parse_id(id: &str) -> Option<(u64, u64)> {
	let (dev, ino) = id.split_once(':')?;
	Some((dev.parse().ok()?, ino.parse().ok()?))
}

impl Plan {
	fn new(options: &ConfinedLaunchOptions) -> Result<Self, String> {
		let network = match options.network.as_str() {
			"none" => Network::None,
			"internet" => Network::Internet,
			"open" => Network::Open,
			other => return Err(format!("unknown network mode {other:?}")),
		};
		let read_only = sys::MOUNT_ATTR_RDONLY | sys::MOUNT_ATTR_NOSUID | sys::MOUNT_ATTR_NODEV;
		let mut steps = Vec::new();
		for path in options.readable.iter().chain(&options.startup) {
			let path = Path::new(path);
			let Ok(metadata) = fs::symlink_metadata(path) else {
				continue;
			};
			let at = relative(path)?;
			if metadata.is_symlink() {
				let target =
					fs::read_link(path).map_err(|error| format!("{}: {error}", path.display()))?;
				steps.push(Step::Symlink { at, target: c_string(target.as_os_str().as_bytes())? });
			} else {
				let source = c_string(path.as_os_str().as_bytes())?;
				steps.push(Step::Bind { at, source, attributes: read_only, id: None });
			}
		}
		for device in DEVICES {
			let source = c_string(format!("/dev/{device}"))?;
			let at = c_string(format!("dev/{device}"))?;
			let attributes = sys::MOUNT_ATTR_RDONLY | sys::MOUNT_ATTR_NOSUID;
			steps.push(Step::Bind { at, source, attributes, id: None });
		}
		for (link, target) in [
			("dev/fd", "/proc/self/fd"),
			("dev/stdin", "/proc/self/fd/0"),
			("dev/stdout", "/proc/self/fd/1"),
			("dev/stderr", "/proc/self/fd/2"),
		] {
			steps.push(Step::Symlink { at: c_string(link)?, target: c_string(target)? });
		}
		steps.push(Step::Memory { at: c_string("dev/shm")? });
		steps.push(Step::Directory { at: c_string("proc")? });
		for path in &options.empty {
			steps.push(Step::Directory { at: relative(Path::new(path))? });
		}
		let mut nameservers = Vec::new();
		if network != Network::None {
			resolver_steps(network, &mut steps, &mut nameservers)?;
		}
		let mut shared = Vec::new();
		// The session root last, so nothing covers it.
		for directory in options.shared.iter().rev() {
			let path = Path::new(&directory.path);
			let id = parse_id(&directory.id).ok_or("malformed directory identity")?;
			let mut attributes = sys::MOUNT_ATTR_NOSUID | sys::MOUNT_ATTR_NODEV;
			if !directory.writable {
				attributes |= sys::MOUNT_ATTR_RDONLY;
			}
			let source = c_string(&directory.path)?;
			shared.push(source.clone());
			steps.push(Step::Bind { at: relative(path)?, source, attributes, id: Some(id) });
		}
		if shared.is_empty() {
			return Err("no session root given".to_owned());
		}
		for path in &options.hidden {
			steps.push(Step::Hide { at: relative(Path::new(path))? });
		}
		let argv = options
			.argv
			.iter()
			.map(c_string)
			.collect::<Result<Vec<_>, _>>()?;
		if !options
			.argv
			.first()
			.is_some_and(|program| program.starts_with('/'))
		{
			return Err("the program must be named by an absolute path".to_owned());
		}
		let cwd = std::env::current_dir().map_err(|error| format!("working directory: {error}"))?;
		// SAFETY: these cannot fail.
		let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
		let last_cap = fs::read_to_string("/proc/sys/kernel/cap_last_cap")
			.ok()
			.and_then(|text| text.trim().parse().ok())
			.unwrap_or(63);
		Ok(Self {
			steps,
			trees: Vec::new(),
			staging: c_string(&options.staging)?,
			shared,
			network,
			nameservers,
			filter: filter::build(network),
			mounts: Vec::with_capacity(MAX_MOUNTS),
			readable: options
				.readable
				.iter()
				.map(c_string)
				.collect::<Result<_, _>>()?,
			started: (!options.startup.is_empty())
				.then(shared_flag)
				.transpose()?,
			lock: options.lock.as_ref().map(c_string).transpose()?,
			cwd: c_string(cwd.as_os_str().as_bytes())?,
			argv,
			owner: options.owner as pid_t,
			uid_map: format!("{uid} {uid} 1"),
			gid_map: format!("{gid} {gid} 1"),
			last_cap,
		})
	}

	/// The path step `index` concerns.
	fn describe(&self, index: i32) -> Option<String> {
		let step = self.steps.get(usize::try_from(index).ok()?)?;
		Some(format!("/{}", step.at().to_string_lossy()))
	}
}

/// A flag that this process's future children share.
fn shared_flag() -> Result<&'static AtomicBool, String> {
	let access = libc::PROT_READ | libc::PROT_WRITE;
	let flags = libc::MAP_SHARED | libc::MAP_ANONYMOUS;
	// SAFETY: a new anonymous mapping that is never unmapped; zeroed memory is a
	// valid flag that is not set.
	unsafe {
		let page = libc::mmap(ptr::null_mut(), mem::size_of::<AtomicBool>(), access, flags, -1, 0);
		if page == libc::MAP_FAILED {
			return Err(std::io::Error::last_os_error().to_string());
		}
		Ok(&*page.cast::<AtomicBool>())
	}
}

/// Make the host's name servers usable. `/etc/resolv.conf` is often a link out
/// of `/etc`, so the file it leads to is placed there as well.
fn resolver_steps(
	network: Network,
	steps: &mut Vec<Step>,
	nameservers: &mut Vec<u32>,
) -> Result<(), String> {
	let Ok(path) = fs::canonicalize("/etc/resolv.conf") else {
		return Ok(());
	};
	let Ok(mut content) = fs::read(&path) else {
		return Ok(());
	};
	if network == Network::Internet {
		for line in String::from_utf8_lossy(&content).lines() {
			let mut words = line.split_whitespace();
			if words.next() == Some("nameserver")
				&& let Some(address) = words.next()
				&& let Ok(address) = address.parse::<std::net::Ipv4Addr>()
			{
				nameservers.push(u32::from_ne_bytes(address.octets()));
			}
		}
		// Datagram sockets are refused in this mode.
		content.extend_from_slice(b"\noptions use-vc\n");
	}
	steps.push(Step::File { at: relative(&path)?, content });
	Ok(())
}

/// Write end of the pipe the launcher's signal handler reports to.
static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);
const FORWARDED_SIGNALS: [c_int; 6] =
	[libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2];

extern "C" fn report_signal(signal: c_int) {
	let byte = [signal as u8];
	// SAFETY: write is async-signal-safe and byte is live. A full pipe drops the
	// signal, as a pending one would be merged.
	unsafe { libc::write(SIGNAL_PIPE.load(Ordering::Relaxed), byte.as_ptr().cast(), 1) };
}

fn signal_pipe() -> SysResult<(Fd, Fd)> {
	let mut fds = [-1; 2];
	// SAFETY: fds holds two descriptors.
	check(i64::from(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }))?;
	Ok((Fd(fds[0]), Fd(fds[1])))
}

/// See [`super::confined_launch`].
pub fn launch(options: &ConfinedLaunchOptions) -> Result<i32, String> {
	if !broker::notification_fits() {
		return Err("this kernel does not report system calls to a broker process".to_owned());
	}
	let mut plan = Plan::new(options)?;
	plan.trees = vec![-1; plan.steps.len()];
	let system = |error: Errno| std::io::Error::from_raw_os_error(error.0).to_string();
	let (ours, theirs) = sys::socket_pair().map_err(system)?;
	let (signals, report) = signal_pipe().map_err(system)?;
	SIGNAL_PIPE.store(report.0, Ordering::Relaxed);
	for signal in FORWARDED_SIGNALS {
		// SAFETY: report_signal only calls async-signal-safe functions.
		unsafe { libc::signal(signal, report_signal as *const () as libc::sighandler_t) };
	}
	// SAFETY: the child calls only code that neither allocates nor returns.
	let supervisor = check(i64::from(unsafe { libc::fork() })).map_err(system)? as pid_t;
	if supervisor == 0 {
		let _guard = sys::ExitOnUnwind;
		supervise(&mut plan, theirs.0);
	}
	drop(theirs);
	let reap = || {
		// SAFETY: a null status is allowed; the pid is this process's child.
		unsafe { libc::waitpid(supervisor, ptr::null_mut(), 0) };
	};
	loop {
		let mut polls =
			[libc::pollfd { fd: ours.0, events: libc::POLLIN, revents: 0 }, libc::pollfd {
				fd:      signals.0,
				events:  libc::POLLIN,
				revents: 0,
			}];
		// SAFETY: polls is live and its length is passed.
		unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, -1) };
		if polls[1].revents != 0 {
			let mut pending = [0u8; 16];
			let count = sys::read(signals.0, &mut pending).unwrap_or(0);
			for signal in &pending[..count] {
				// The program may have ended meanwhile.
				let _ = sys::send_message(ours.0, &[SIGNAL, i32::from(*signal), 0, 0], None);
			}
		}
		if polls[0].revents == 0 {
			continue;
		}
		match sys::receive_message(ours.0) {
			Ok(Some(Received { message: [FAILED, stage, errno, step], .. })) => {
				reap();
				let stage = STAGES.get(stage as usize).copied().unwrap_or("start");
				let subject = plan
					.describe(step)
					.map_or_else(String::new, |path| format!(" ({path})"));
				return Err(format!("could not {stage}{subject}: {}", system(Errno(errno))));
			},
			Ok(Some(Received { message: [EXITED, status, last, _], .. })) => {
				if last != 0 {
					reap();
				}
				if libc::WIFSIGNALED(status) {
					end_with_signal(libc::WTERMSIG(status));
				}
				return Ok(libc::WEXITSTATUS(status));
			},
			Ok(Some(_)) => {},
			Ok(None) | Err(_) => {
				reap();
				return Err("the sandbox ended before the program did".to_owned());
			},
		}
	}
}

/// End this process as `signal` ended the program.
fn end_with_signal(signal: c_int) -> ! {
	let limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
	// SAFETY: restores the default action, which for these signals ends the
	// process; no core of the launcher is wanted.
	unsafe {
		libc::setrlimit(libc::RLIMIT_CORE, &raw const limit);
		libc::signal(signal, libc::SIG_DFL);
		let mut set: libc::sigset_t = mem::zeroed();
		libc::sigemptyset(&raw mut set);
		libc::sigaddset(&raw mut set, signal);
		libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, ptr::null_mut());
		libc::kill(libc::getpid(), signal);
	}
	sys::exit(128 + signal)
}

/// Report `failure` to the process holding the other end of `socket` and end.
fn fail(socket: c_int, failure: Failure) -> ! {
	let (stage, errno, step) = failure;
	let _ = sys::send_message(socket, &[FAILED, stage, errno.0, step], None);
	sys::exit(1)
}

/// The supervisor process, from its first instruction to its end.
fn supervise(plan: &mut Plan, launcher: c_int) -> ! {
	// Whoever cancels a command signals its whole process tree. The supervisor
	// passes on what the launcher receives, and ends only on SIGKILL.
	default_signals();
	for signal in FORWARDED_SIGNALS {
		// SAFETY: ignoring a signal is always allowed.
		unsafe { libc::signal(signal, libc::SIG_IGN) };
	}
	match assemble(plan, launcher) {
		Err(failure) => fail(launcher, failure),
		Ok((init, init_socket, brokers)) => hold(launcher, &init, &init_socket, &brokers),
	}
}

/// Undo the signal handlers and mask inherited from the launcher's runtime.
fn default_signals() {
	// SAFETY: plain system calls on this process, which has one thread.
	unsafe {
		for signal in 1..=64 {
			libc::signal(signal, libc::SIG_DFL);
		}
		let mut none: libc::sigset_t = mem::zeroed();
		libc::sigemptyset(&raw mut none);
		libc::sigprocmask(libc::SIG_SETMASK, &raw const none, ptr::null_mut());
	}
}

/// What the supervisor watches once the program runs.
struct Watched {
	owner:   Fd,
	brokers: [Option<Fd>; BROKERS],
}

fn assemble(plan: &mut Plan, launcher: c_int) -> Result<(Fd, Fd, Watched), Failure> {
	let owner = sys::pidfd_open(plan.owner, 0).at(Stage::Watch)?;
	sys::close_others(&mut [launcher, owner.0]);
	let host_proc = sys::openat(libc::AT_FDCWD, c"/proc", libc::O_PATH | libc::O_DIRECTORY, 0)
		.at(Stage::Mounts)?;
	let open_lock = |path: &CString| sys::openat(libc::AT_FDCWD, path, libc::O_PATH, 0);
	let lock = plan
		.lock
		.as_ref()
		.map(open_lock)
		.transpose()
		.at(Stage::Source)?;

	let mut namespaces = libc::CLONE_NEWUSER | libc::CLONE_NEWNS | libc::CLONE_NEWIPC;
	if plan.network == Network::None {
		namespaces |= libc::CLONE_NEWNET;
	}
	// SAFETY: this process has one thread.
	check(i64::from(unsafe { libc::unshare(namespaces) })).at(Stage::Namespaces)?;
	// A changed credential hides this process's own /proc files from it, and from
	// the session that later looks for it.
	// SAFETY: plain integer arguments.
	unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };
	let map = |name: &CStr, text: &[u8]| sys::write_file(host_proc.0, name, text);
	map(c"self/setgroups", b"deny").at(Stage::Identity)?;
	map(c"self/uid_map", plan.uid_map.as_bytes()).at(Stage::Identity)?;
	map(c"self/gid_map", plan.gid_map.as_bytes()).at(Stage::Identity)?;

	let base = build_filesystem(plan)?;

	// Init mounts /proc for its PID namespace while the host's is still in reach,
	// as the kernel requires, and only then is the host's filesystem let go.
	let (supervisor_end, init_end) = sys::socket_pair().at(Stage::Init)?;
	sys::name_senders(supervisor_end.0).at(Stage::Init)?;
	let flags = libc::CLONE_NEWPID | libc::SIGCHLD;
	// SAFETY: without CLONE_VM or a stack this is fork(2) into a new PID namespace.
	let init =
		check(unsafe { libc::syscall(libc::SYS_clone, flags, 0, 0, 0, 0) }).at(Stage::Init)? as pid_t;
	if init == 0 {
		let _guard = sys::ExitOnUnwind;
		run_init(plan, &base, init_end.0);
	}
	let init = sys::pidfd_open(init, 0).at(Stage::Init)?;
	drop(init_end);
	expect_ready(supervisor_end.0)?;
	enter(&base).at(Stage::Enter)?;
	sys::restrict_mount(c"/", sys::MOUNT_ATTR_RDONLY).at(Stage::Enter)?;
	drop(base);
	sys::set_capabilities(broker::BROKER_CAPABILITIES, broker::BROKER_CAPABILITIES)
		.at(Stage::Privileges)?;
	sys::send_message(supervisor_end.0, &[READY, 0, 0, 0], None).at(Stage::Init)?;

	let listener =
		expect_ready(supervisor_end.0)?.ok_or((Stage::Filter as i32, Errno(libc::EBADF), -1))?;
	let root =
		sys::openat(libc::AT_FDCWD, c"/", libc::O_PATH | libc::O_DIRECTORY, 0).at(Stage::Broker)?;
	sys::list_mounts(host_proc.0, &mut plan.mounts).at(Stage::Broker)?;
	// SAFETY: geteuid cannot fail.
	let as_root = unsafe { libc::geteuid() } == 0;
	let mut watched = Watched { owner, brokers: [const { None }; BROKERS] };
	for slot in &mut watched.brokers {
		// SAFETY: this process has one thread.
		let broker = check(i64::from(unsafe { libc::fork() })).at(Stage::Broker)? as pid_t;
		if broker == 0 {
			let _guard = sys::ExitOnUnwind;
			broker::end_with_parent();
			// SAFETY: helper processes are never waited for.
			unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
			// A lock belongs to an open file, so every broker opens its own.
			let lock = lock.as_ref().map(|lock| {
				let link = sys::number_path::<32>(b"self/fd/", i64::from(lock.0), b"");
				sys::openat(host_proc.0, sys::c_path(&link), libc::O_RDONLY, 0)
					.unwrap_or_else(|_| sys::exit(1))
			});
			let held = lock.as_ref().map_or(listener.0, |lock| lock.0);
			sys::close_others(&mut [listener.0, host_proc.0, root.0, held]);
			leave_streams();
			broker::serve(listener.0, &broker::Policy {
				shared: &plan.shared,
				network: plan.network,
				nameservers: &plan.nameservers,
				host_proc: host_proc.0,
				root: root.0,
				mounts: &plan.mounts,
				as_root,
				readable: &plan.readable,
				started: plan.started,
				lock,
			});
		}
		*slot = Some(sys::pidfd_open(broker, 0).at(Stage::Broker)?);
	}
	leave_streams();
	sys::send_message(supervisor_end.0, &[READY, 0, 0, 0], None).at(Stage::Init)?;
	Ok((init, supervisor_end, watched))
}

/// Point the standard streams away from the program's, whose reader waits for
/// every holder to close them.
fn leave_streams() {
	let Ok(null) = sys::openat(libc::AT_FDCWD, c"/dev/null", libc::O_RDWR, 0) else {
		sys::exit(1);
	};
	for stream in 0..3 {
		// SAFETY: replaces this process's own descriptors.
		unsafe { libc::dup2(null.0, stream) };
	}
}

/// Wait for a ready message, passing on a failure.
fn expect_ready(socket: c_int) -> Result<Option<Fd>, Failure> {
	match sys::receive_message(socket) {
		Ok(Some(Received { message: [READY, ..], descriptor, .. })) => Ok(descriptor),
		Ok(Some(Received { message: [FAILED, stage, errno, step], .. })) => {
			Err((stage, Errno(errno), step))
		},
		_ => Err((Stage::Init as i32, Errno(libc::EPIPE), -1)),
	}
}

/// Assemble the new filesystem over the staging directory; returns its root.
fn build_filesystem(plan: &mut Plan) -> Result<Fd, Failure> {
	let private = libc::MS_REC | libc::MS_PRIVATE;
	mount(None, c"/", None, private, None).at(Stage::Mounts)?;
	for (index, step) in plan.steps.iter().enumerate() {
		let Step::Bind { source, attributes, id, .. } = step else {
			continue;
		};
		let failed = |stage: Stage| move |error: Errno| (stage as i32, error, index as i32);
		let host = sys::openat(libc::AT_FDCWD, source, libc::O_PATH | libc::O_NOFOLLOW, 0)
			.map_err(failed(Stage::Source))?;
		if let Some((dev, ino)) = id {
			let stat = sys::fstat(host.0).map_err(failed(Stage::Source))?;
			if stat.st_dev != *dev
				|| stat.st_ino != *ino
				|| stat.st_mode & libc::S_IFMT != libc::S_IFDIR
			{
				return Err((Stage::RootChanged as i32, Errno(libc::ESTALE), index as i32));
			}
		}
		let tree = sys::clone_tree(host.0, c"").map_err(failed(Stage::Source))?;
		sys::restrict_tree(tree.0, *attributes).map_err(failed(Stage::Source))?;
		plan.trees[index] = tree.0;
		mem::forget(tree);
	}
	// SAFETY: plain integer argument. Restored below for the program to inherit.
	let umask = unsafe { libc::umask(0o022) };
	let flags = libc::MS_NOSUID | libc::MS_NODEV;
	mount(Some(c"tmpfs"), &plan.staging, Some(c"tmpfs"), flags, Some(c"mode=0755"))
		.at(Stage::Mounts)?;
	let base = sys::openat(libc::AT_FDCWD, &plan.staging, libc::O_PATH | libc::O_DIRECTORY, 0)
		.at(Stage::Mounts)?;
	// Sources for the covers, removed again once every cover is in place.
	sys::mkdirat(base.0, COVER_DIRECTORY, 0).at(Stage::Mounts)?;
	sys::openat(base.0, COVER_FILE, libc::O_CREAT | libc::O_EXCL, 0).at(Stage::Mounts)?;
	for (index, step) in plan.steps.iter().enumerate() {
		apply(&base, step, plan.trees[index])
			.map_err(|error| (Stage::Step as i32, error, index as i32))?;
	}
	for (cover, flags) in [(COVER_DIRECTORY, libc::AT_REMOVEDIR), (COVER_FILE, 0)] {
		// SAFETY: the name is NUL-terminated.
		check(i64::from(unsafe { libc::unlinkat(base.0, cover.as_ptr(), flags) }))
			.at(Stage::Mounts)?;
	}
	// SAFETY: as above.
	unsafe { libc::umask(umask) };
	Ok(base)
}

const COVER_DIRECTORY: &CStr = c".cover-directory";
const COVER_FILE: &CStr = c".cover-file";
const CONTENT_FILE: &CStr = c".content";

fn apply(base: &Fd, step: &Step, tree: c_int) -> SysResult<()> {
	let at = step.at();
	match step {
		Step::Directory { .. } => {
			place(base, at, true)?;
		},
		Step::Symlink { target, .. } => {
			make_parents(base, at)?;
			// SAFETY: both strings are NUL-terminated.
			check(i64::from(unsafe { libc::symlinkat(target.as_ptr(), base.0, at.as_ptr()) }))?;
		},
		Step::Bind { .. } => {
			let tree = Fd(tree);
			let directory = sys::fstat(tree.0)?.st_mode & libc::S_IFMT == libc::S_IFDIR;
			sys::attach_tree(tree.0, place(base, at, directory)?.0)?;
		},
		Step::Hide { .. } => {
			let target = match sys::open_in_root(base.0, at, libc::O_PATH | libc::O_NOFOLLOW) {
				Ok(target) => target,
				// Removed by the host since it was listed; the broker still guards the name.
				Err(Errno(libc::ENOENT)) => return Ok(()),
				Err(error) => return Err(error),
			};
			let cover = match sys::fstat(target.0)?.st_mode & libc::S_IFMT {
				libc::S_IFDIR => COVER_DIRECTORY,
				// A link is not followed, and what it leads to has its own protection.
				libc::S_IFLNK => return Ok(()),
				_ => COVER_FILE,
			};
			attach_copy(base, cover, &target)?;
		},
		Step::File { content, .. } => {
			let file = sys::openat(
				base.0,
				CONTENT_FILE,
				libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
				0o644,
			)?;
			sys::write_all(file.0, content)?;
			attach_copy(base, CONTENT_FILE, &place(base, at, false)?)?;
			// SAFETY: the name is NUL-terminated.
			check(i64::from(unsafe { libc::unlinkat(base.0, CONTENT_FILE.as_ptr(), 0) }))?;
		},
		Step::Memory { .. } => {
			place(base, at, true)?;
			// SAFETY: plain integer argument; mount(2) needs a path, so enter the base.
			check(i64::from(unsafe { libc::fchdir(base.0) }))?;
			let flags = libc::MS_NOSUID | libc::MS_NODEV;
			mount(Some(c"tmpfs"), at, Some(c"tmpfs"), flags, Some(c"mode=1777"))?;
		},
	}
	Ok(())
}

/// Attach a read-only copy of the file or directory `name` in `base` on
/// `target`.
fn attach_copy(base: &Fd, name: &CStr, target: &Fd) -> SysResult<()> {
	let tree = sys::clone_tree(base.0, name)?;
	sys::restrict_tree(
		tree.0,
		sys::MOUNT_ATTR_RDONLY | sys::MOUNT_ATTR_NOSUID | sys::MOUNT_ATTR_NODEV,
	)?;
	sys::attach_tree(tree.0, target.0)
}

/// Create the directories above `at` that do not exist yet.
fn make_parents(base: &Fd, at: &CStr) -> SysResult<()> {
	let bytes = at.to_bytes();
	for (index, _) in bytes.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
		let mut parent = [0u8; libc::PATH_MAX as usize];
		if index >= parent.len() {
			return Err(Errno(libc::ENAMETOOLONG));
		}
		parent[..index].copy_from_slice(&bytes[..index]);
		match sys::mkdirat(base.0, sys::c_path(&parent), 0o755) {
			// One beneath a read-only system directory exists there or is an error at the
			// last component.
			Ok(()) | Err(Errno(libc::EEXIST | libc::EROFS)) => {},
			Err(error) => return Err(error),
		}
	}
	Ok(())
}

/// The mount point `at`, created when it does not exist.
fn place(base: &Fd, at: &CStr, directory: bool) -> SysResult<Fd> {
	make_parents(base, at)?;
	if directory {
		match sys::mkdirat(base.0, at, 0o755) {
			Ok(()) | Err(Errno(libc::EEXIST | libc::EROFS)) => {},
			Err(error) => return Err(error),
		}
	} else if let Err(error) =
		sys::openat(base.0, at, libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY, 0o644)
		&& error != Errno(libc::EEXIST)
		&& error != Errno(libc::EROFS)
	{
		return Err(error);
	}
	sys::open_in_root(base.0, at, libc::O_PATH | libc::O_NOFOLLOW)
}

fn mount(
	source: Option<&CStr>,
	target: &CStr,
	kind: Option<&CStr>,
	flags: libc::c_ulong,
	data: Option<&CStr>,
) -> SysResult<()> {
	let pointer = |value: Option<&CStr>| value.map_or(ptr::null(), CStr::as_ptr);
	// SAFETY: every pointer is null or a live NUL-terminated string.
	check(i64::from(unsafe {
		libc::mount(pointer(source), target.as_ptr(), pointer(kind), flags, pointer(data).cast())
	}))
	.map(drop)
}

/// Make `base` the root directory and let go of the old one.
fn enter(base: &Fd) -> SysResult<()> {
	// SAFETY: plain integer arguments and NUL-terminated paths. Pivoting onto the
	// same directory stacks the old root on the new one, from where it is detached.
	unsafe {
		check(i64::from(libc::fchdir(base.0)))?;
		check(libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()))?;
		check(i64::from(libc::umount2(c".".as_ptr(), libc::MNT_DETACH)))?;
		check(i64::from(libc::chdir(c"/".as_ptr())))?;
	}
	Ok(())
}

/// Wait for the end of the program and of everything it left behind.
fn hold(launcher: c_int, init: &Fd, init_socket: &Fd, watched: &Watched) -> ! {
	let mut launcher = Some(launcher);
	let mut program = 0;
	loop {
		let poll = |fd: Option<c_int>| libc::pollfd {
			// poll(2) skips a negative descriptor.
			fd:      fd.unwrap_or(-1),
			events:  libc::POLLIN,
			revents: 0,
		};
		let mut polls = [poll(None); 4 + BROKERS];
		polls[0] = poll(launcher);
		polls[1] = poll(Some(init_socket.0));
		polls[2] = poll(Some(init.0));
		polls[3] = poll(Some(watched.owner.0));
		for (slot, broker) in polls[4..].iter_mut().zip(&watched.brokers) {
			*slot = poll(broker.as_ref().map(|broker| broker.0));
		}
		// SAFETY: polls is live and its length is passed.
		if unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, -1) } < 0 {
			continue;
		}
		let ready = |index: usize| polls[index].revents != 0;
		if ready(1)
			&& let Ok(Some(Received { message, sender, .. })) = sys::receive_message(init_socket.0)
		{
			match message {
				// Sent by the program's process itself, just before it starts.
				[READY, ..] => program = sender,
				[EXITED | FAILED, ..] => {
					if let Some(socket) = launcher.take() {
						let _ = sys::send_message(socket, &message, None);
						// The launcher waits for this descriptor or for this process.
						drop(Fd(socket));
					}
				},
				_ => {},
			}
			continue;
		}
		if ready(2) {
			// Everything in the PID namespace has ended.
			sys::exit(0);
		}
		if ready(3) || polls[4..].iter().any(|broker| broker.revents != 0) {
			end_namespace(init);
		}
		if ready(0)
			&& let Some(socket) = launcher
		{
			match sys::receive_message(socket) {
				Ok(Some(Received { message: [SIGNAL, signal, ..], .. })) => {
					if program > 0 {
						// SAFETY: plain integer arguments. The program leads its own process group,
						// and init has not reaped it, or this message would follow EXITED.
						unsafe { libc::kill(-program, signal) };
					}
				},
				// The launcher was killed before the program ended.
				_ => end_namespace(init),
			}
		}
	}
}

/// End init, and with it every process in its PID namespace, and exit.
fn end_namespace(init: &Fd) -> ! {
	let _ = sys::pidfd_kill(init.0, libc::SIGKILL);
	let mut poll = libc::pollfd { fd: init.0, events: libc::POLLIN, revents: 0 };
	// SAFETY: poll is one live pollfd.
	unsafe { libc::poll(&raw mut poll, 1, 5_000) };
	sys::exit(1)
}

/// PID 1 of the sandbox.
fn run_init(plan: &Plan, base: &Fd, supervisor: c_int) -> ! {
	broker::end_with_parent();
	match prepare_init(plan, base, supervisor) {
		Err(failure) => fail(supervisor, failure),
		Ok(program) => reap(program, supervisor),
	}
}

fn prepare_init(plan: &Plan, base: &Fd, supervisor: c_int) -> Result<pid_t, Failure> {
	// SAFETY: plain integer argument.
	check(i64::from(unsafe { libc::fchdir(base.0) })).at(Stage::Proc)?;
	// Read-only, so a program that runs as the host's root cannot change a kernel
	// setting through it.
	let flags = libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
	mount(Some(c"proc"), c"proc", Some(c"proc"), flags, None).at(Stage::Proc)?;
	sys::send_message(supervisor, &[READY, 0, 0, 0], None).at(Stage::Init)?;
	expect_ready(supervisor)?;
	// SAFETY: plain integer argument and a NUL-terminated path. The supervisor
	// changed the root of the mount namespace; this names the same directory.
	unsafe {
		check(i64::from(libc::fchdir(base.0))).at(Stage::Enter)?;
		check(i64::from(libc::chroot(c".".as_ptr()))).at(Stage::Enter)?;
	}
	sys::close_others(&mut [supervisor]);
	drop_privileges(plan.last_cap).at(Stage::Privileges)?;
	let listener = filter::install(&plan.filter).at(Stage::Filter)?;
	sys::send_message(supervisor, &[READY, 0, 0, 0], Some(listener.0)).at(Stage::Filter)?;
	drop(listener);
	expect_ready(supervisor)?;
	// SAFETY: this process has one thread.
	let program = check(i64::from(unsafe { libc::fork() })).at(Stage::Program)? as pid_t;
	if program == 0 {
		let _guard = sys::ExitOnUnwind;
		fail(supervisor, run_program(plan, supervisor));
	}
	Ok(program)
}

fn drop_privileges(last_cap: i32) -> SysResult<()> {
	/// Capabilities are never regained by running as uid 0, and these settings
	/// cannot be changed back.
	const LOCKED_SECUREBITS: libc::c_ulong = 0xef;
	let limit = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
	let set = |option: c_int, value: libc::c_ulong| {
		// SAFETY: plain integer arguments.
		check(i64::from(unsafe {
			libc::prctl(option, value, 0 as libc::c_ulong, 0 as libc::c_ulong, 0 as libc::c_ulong)
		}))
	};
	for capability in 0..=last_cap {
		set(libc::PR_CAPBSET_DROP, capability as libc::c_ulong)?;
	}
	set(libc::PR_SET_SECUREBITS, LOCKED_SECUREBITS)?;
	sys::set_capabilities(0, 0)?;
	set(libc::PR_SET_NO_NEW_PRIVS, 1)?;
	// This process still has the launcher's executable mapped, from the host's
	// filesystem. Unreadable, it cannot be reached through /proc/1.
	set(libc::PR_SET_DUMPABLE, 0)?;
	// The kernel would write a core file under a name the broker never sees, or
	// start the host's crash handler, which only a limit of 1 prevents.
	// SAFETY: limit is live.
	check(i64::from(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const limit) })).map(drop)
}

/// Become the program. Returns only on failure.
fn run_program(plan: &Plan, supervisor: c_int) -> Failure {
	default_signals();
	// A session of its own has no controlling terminal and leads the group that
	// forwarded signals go to.
	// SAFETY: no arguments.
	let session = check(i64::from(unsafe { libc::setsid() })).at(Stage::Program);
	// SAFETY: the path is NUL-terminated.
	let cwd =
		check(i64::from(unsafe { libc::chdir(plan.cwd.as_ptr()) })).at(Stage::WorkingDirectory);
	if let Err(failure) = session.and(cwd) {
		return failure;
	}
	// The kernel attaches this process's id, in the supervisor's numbering.
	if let Err(failure) = sys::send_message(supervisor, &[READY, 0, 0, 0], None).at(Stage::Program) {
		return failure;
	}
	const MAX_ARGUMENTS: usize = 1024;
	let mut argv = [ptr::null::<c_char>(); MAX_ARGUMENTS + 1];
	if plan.argv.len() > MAX_ARGUMENTS {
		return (Stage::Program as i32, Errno(libc::E2BIG), -1);
	}
	for (slot, argument) in argv.iter_mut().zip(&plan.argv) {
		*slot = argument.as_ptr();
	}
	unsafe extern "C" {
		static environ: *const *const c_char;
	}
	// SAFETY: argv is null-terminated and environ is this process's own. The
	// socket closes when the program starts.
	unsafe { libc::execve(argv[0], argv.as_ptr(), environ) };
	(Stage::Program as i32, sys::errno(), -1)
}

/// Wait for the program, report its end, and reap everything else.
fn reap(program: pid_t, supervisor: c_int) -> ! {
	for stream in 0..3 {
		// SAFETY: closes this process's own streams, which are the program's.
		unsafe { libc::close(stream) };
	}
	let mut ended = None;
	loop {
		// Once the program has ended, look without waiting whether others are left, so
		// the launcher knows whether to wait for the supervisor.
		let options = if ended.is_some() { libc::WNOHANG } else { 0 };
		let mut status = 0;
		// SAFETY: status is live.
		let pid = unsafe { libc::waitpid(-1, &raw mut status, options | libc::__WALL) };
		if pid == program {
			ended = Some(status);
			continue;
		}
		if pid > 0 {
			continue;
		}
		if pid < 0 && sys::errno() == Errno(libc::EINTR) {
			continue;
		}
		let last = pid < 0;
		if let Some(status) = ended.take() {
			let _ = sys::send_message(supervisor, &[EXITED, status, i32::from(last), 0], None);
		}
		if last {
			sys::exit(0);
		}
	}
}
