### Added

- `gjc --confine` works on Linux 5.19 or later (x86-64 and arm64) without anything to install: `bash`, `!`, `search`, `find`, `ast_grep`, `ast_edit`, and `read` of a directory run in a sandbox that gjc builds from kernel namespaces and a system-call filter. As on macOS, commands reach only the session directory and a private home and temp directory, cannot read or create `.gjc`, and cannot change a `bunfig.toml`.
- On Linux, `--confine-network internet` allows TCP over IPv4 only, DNS lookups included. UDP, QUIC, and `ping` do not work.
- `--confine` is refused, with the reason, on a Linux system that does not let gjc build the sandbox. Ubuntu 23.10 and later (`kernel.apparmor_restrict_unprivileged_userns=1`) and Docker's default seccomp profile are two of them.
- On Linux a confined launch is also refused when `LD_LIBRARY_PATH`, `LD_PRELOAD`, or `LD_AUDIT` leads into the session directory or to the current directory, for example through the empty entry after a trailing `:`.
