//! Running a program inside the Linux sandbox of a `--confine` session.
//!
//! macOS confines the shell and the file walks with a Seatbelt profile. Linux
//! has no single equivalent, so this launcher combines kernel features that
//! need no privilege and no installed helper:
//!
//! - **What exists.** New user, mount, PID, and IPC namespaces give the program
//!   a filesystem that holds only the system directories (read-only), the
//!   session root, and the session's private home and temp directory, and a
//!   process table that holds only its own processes. Without a network mode, a
//!   new network namespace holds no interface that is up.
//! - **What it may ask for.** It runs with no capabilities and `no_new_privs`,
//!   under a seccomp filter that refuses new namespaces, mounts, tracing,
//!   keyrings, and terminal input injection.
//! - **Names.** A mount cannot protect a name that does not exist yet, so the
//!   filter hands every call that opens, creates, removes, renames, or changes
//!   a file, or names a socket, to a broker process outside the PID namespace
//!   (see `broker`). The broker resolves the path itself, refuses `.gjc` and
//!   `bunfig.toml` as Seatbelt's name rules do, and performs the operation on
//!   the descriptors it resolved. The program's memory is read once, so
//!   rewriting an argument from another thread changes nothing.
//!
//! Every step that fails ends the launch. Nothing here runs a program with less
//! than the whole sandbox.

use napi::Result;
use napi_derive::napi;

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod broker;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod filter;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod launcher;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod names;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) mod sweep;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod sys;

/// A directory the sandbox shares with the host, pinned by identity.
#[napi(object)]
pub struct ConfinedDirectory {
	/// Canonical absolute path, the same inside the sandbox and outside.
	pub path:     String,
	/// `"<dev>:<ino>"`; the launch fails when `path` names another directory.
	pub id:       String,
	pub writable: bool,
}

/// What {@link confinedLaunch} builds and runs.
#[napi(object)]
pub struct ConfinedLaunchOptions {
	/// The session root first, then any private directories.
	pub shared:   Vec<ConfinedDirectory>,
	/// Host paths readable inside the sandbox. A symbolic link is recreated as a
	/// link; a path that does not exist is left out.
	pub readable: Vec<String>,
	/// The same, but readable only until the program calls
	/// {@link confinedStartupDone}.
	pub startup:  Vec<String>,
	/// Directories that exist inside the sandbox and hold only what the other
	/// lists place in them.
	pub empty:    Vec<String>,
	/// Canonical paths beneath a shared directory that appear empty and
	/// unreadable.
	pub hidden:   Vec<String>,
	/// `"none"`, `"internet"`, or `"open"`.
	pub network:  String,
	/// The program, by absolute path, and its arguments. It inherits this
	/// process's environment, standard streams, and working directory, which
	/// must exist inside the sandbox.
	pub argv:     Vec<String>,
	/// Process whose exit ends everything started in the sandbox.
	pub owner:    u32,
	/// A file or directory that no sandbox shows, the same for all sandboxes
	/// that share a directory. They lock it while a path must not change.
	/// Without it, a Unix socket bound in the sandbox reports a shortened
	/// address.
	pub lock:     Option<String>,
	/// Any existing directory; the new filesystem is assembled over it in a
	/// mount namespace of its own, so the host never sees a change there.
	pub staging:  String,
}

/// Run a program in the Linux sandbox and return its exit code.
///
/// Blocks until the program exits. Processes it leaves behind keep running in
/// the sandbox until `owner` exits. When a signal ended the program, this
/// process ends itself with the same signal. Fails, having run nothing, when
/// any part of the sandbox cannot be set up, and always on another platform.
#[napi]
pub fn confined_launch(options: ConfinedLaunchOptions) -> Result<i32> {
	#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
	{
		launcher::launch(&options).map_err(napi::Error::from_reason)
	}
	#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
	{
		let _ = options;
		Err(napi::Error::from_reason("the confined launcher requires Linux on x86-64 or arm64"))
	}
}

/// Give up what this process and its relatives in the sandbox could read only
/// to start (`startup`). Fails when this process is not in a sandbox that
/// {@link confinedLaunch} built with such paths.
#[napi]
pub fn confined_startup_done() -> Result<()> {
	#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
	{
		let opened = sys::openat(libc::AT_FDCWD, broker::STARTED_PATH, libc::O_RDONLY, 0);
		if matches!(opened, Err(sys::Errno(broker::STARTED_ERRNO))) {
			return Ok(());
		}
	}
	Err(napi::Error::from_reason("this process was started outside the sandbox"))
}
