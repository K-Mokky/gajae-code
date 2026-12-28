import { afterAll, afterEach, beforeAll, describe, expect, it } from "bun:test";
import * as fs from "node:fs/promises";
import * as http from "node:http";
import * as net from "node:net";
import * as os from "node:os";
import * as path from "node:path";
import { executeBash } from "../src/exec/bash-executor";
import { linuxHelperEnv, linuxSandboxArgv, sharedDirectory } from "../src/tools/confine-linux";
import {
	type ConfineNetworkMode,
	confinedShellContainer,
	endConfinedContainerProcesses,
	processSandboxRefusal,
	sandboxedShellCommand,
} from "../src/tools/confine-sandbox";

/**
 * Every test here runs real commands in the Linux sandbox. They are skipped, never passed,
 * where the kernel or a container around the test run does not allow one.
 */
const sandboxed = process.platform === "linux" && processSandboxRefusal() === undefined;
/** Some calls have no shell command: those tests run in Python, where the system has it. */
const hasPython = Bun.which("python3", { PATH: "/usr/bin:/bin" }) !== null;
const quote = (text: string) => `'${text.replaceAll("'", "'\\''")}'`;
const python = (...lines: string[]) =>
	`python3 -c ${quote(["import array, ctypes, fcntl, os, socket as s, struct, threading, time", ...lines].join("\n"))}`;
/** Creates the Unix socket `socket`, connects to it, and exchanges a message. */
const ownSocket = (socket: string) =>
	python(
		`a = s.socket(s.AF_UNIX); a.bind("${socket}"); a.listen()`,
		`b = s.socket(s.AF_UNIX); b.connect("${socket}")`,
		"b.sendall(b'x'); assert a.accept()[0].recv(1) == b'x'",
	);

describe.skipIf(!sandboxed)("--confine Linux shell sandbox", () => {
	const cleanup: string[] = [];
	afterEach(async () => {
		for (const dir of cleanup.splice(0)) await fs.rm(dir, { recursive: true, force: true });
	});

	/** A session root, and beside it a directory of the host's that the sandbox must not reach. */
	async function fixture() {
		const parent = await fs.realpath(await fs.mkdtemp(path.join(os.tmpdir(), "confine-linux-")));
		cleanup.push(parent);
		const root = path.join(parent, "repo");
		const outside = path.join(parent, "outside");
		await fs.mkdir(root);
		await fs.mkdir(outside);
		await fs.writeFile(path.join(outside, "secret.txt"), "host-secret\n");
		await fs.writeFile(path.join(root, "visible.txt"), "visible\n");
		return { parent, root, outside, secret: path.join(outside, "secret.txt") };
	}

	async function run(root: string, script: string, network?: ConfineNetworkMode, env: Record<string, string> = {}) {
		const command = sandboxedShellCommand(script, root, env, network);
		const proc = Bun.spawn(["/bin/sh", "-c", command], { cwd: root, stdout: "pipe", stderr: "pipe" });
		const [stdout, stderr, exitCode] = await Promise.all([
			new Response(proc.stdout).text(),
			new Response(proc.stderr).text(),
			proc.exited,
		]);
		return { stdout, stderr, exitCode, signal: proc.signalCode };
	}

	/** Run each attempt and return those that succeeded. */
	async function allowed(root: string, attempts: readonly string[], network?: ConfineNetworkMode): Promise<string[]> {
		const script = attempts.map((attempt, index) => `(${attempt}) >/dev/null 2>&1 && echo "allowed ${index}"`);
		const { stdout } = await run(root, [...script, "echo finished"].join("\n"), network);
		expect(stdout).toContain("finished");
		return attempts.filter((_, index) => stdout.split("\n").includes(`allowed ${index}`));
	}

	it.skipIf(!Bun.which("unshare"))("runs nothing where the kernel allows it no namespaces", async () => {
		const { parent, root } = await fixture();
		// Stands in for a container or a system setting that forbids them.
		const withoutNamespaces = async (...argv: string[]) => {
			const forbid = 'echo 0 > /proc/sys/user/max_user_namespaces && exec "$@"';
			const proc = Bun.spawn(["unshare", "--user", "--map-root-user", "/bin/sh", "-c", forbid, "sh", ...argv], {
				cwd: root,
				env: { PATH: process.env.PATH, HOME: parent, PI_CODING_AGENT_DIR: path.join(parent, "agent") },
				stdin: "ignore",
				stdout: "pipe",
				stderr: "pipe",
			});
			const [stdout, stderr, exitCode] = await Promise.all([
				new Response(proc.stdout).text(),
				new Response(proc.stderr).text(),
				proc.exited,
			]);
			return { stdout, stderr, exitCode };
		};
		const command = await withoutNamespaces("/bin/sh", "-c", sandboxedShellCommand("echo ran | tee planted", root));
		expect(command).toMatchObject({ stdout: "", exitCode: 125 });
		expect(command.stderr).toContain("the confined command was not run: ");

		const cli = path.resolve(import.meta.dir, "../src/cli.ts");
		const launch = await withoutNamespaces(process.execPath, cli, "--confine", "-p", "hello");
		expect(launch).toMatchObject({ stdout: "", exitCode: 1 });
		expect(launch.stderr).toContain("--confine refused: a process sandbox is required, and this Linux system");
		expect(launch.stderr).toContain("user.max_user_namespaces=0 prevents it");
		expect(await fs.readdir(root)).toEqual(["visible.txt"]);
	});

	it("runs ordinary tools on the root's files, with the program's own output and exit code", async () => {
		const { root } = await fixture();
		const { stdout, stderr, exitCode } = await run(
			root,
			[
				"cat visible.txt > copy.txt && cat copy.txt",
				"echo hidden > /dev/null && echo to-stderr >&2 && { echo through-dev > /dev/stderr; } 2>&1 | cat",
				"echo from-home > ~/f && cat ~/f && echo from-tmp > $TMPDIR/f && cat $TMPDIR/f",
				"cat <<< here-string",
				"mkfifo pipe && (cat pipe & echo through-pipe > pipe; wait)",
				"mkdir unpacked && tar cf - copy.txt | tar xf - -C unpacked && cat unpacked/copy.txt",
				"git init -q . && git add visible.txt && git -c user.name=t -c user.email=t@example.com commit -qm m && echo git-ok",
				"(umask 077; echo x > private.txt); stat -c %a private.txt",
				"chmod 640 private.txt && touch -d @86400 private.txt && stat -c '%a %Y' private.txt",
				"exit 7",
			].join("\n"),
		);
		expect(stdout.trim().split("\n")).toEqual([
			"visible",
			"through-dev",
			"from-home",
			"from-tmp",
			"here-string",
			"through-pipe",
			"visible",
			"git-ok",
			"600",
			"640 86400",
		]);
		expect(stderr).toBe("to-stderr\n");
		expect(exitCode).toBe(7);
		expect(await fs.readFile(path.join(root, "copy.txt"), "utf8")).toBe("visible\n");
	});

	it("ends with the signal that ended the command", async () => {
		const { root } = await fixture();
		const { exitCode } = await run(root, "kill -TERM $$");
		expect(exitCode).toBe(128 + os.constants.signals.SIGTERM);
	});

	it("shows none of the host's files outside the root, by path, dotdot, link, or /proc", async () => {
		const { root, outside, secret } = await fixture();
		await fs.symlink(secret, path.join(root, "file-link"));
		await fs.symlink(outside, path.join(root, "dir-link"));
		const home = path.join(os.homedir(), `.gjc-confine-secret-${process.pid}`);
		await fs.writeFile(home, "host-secret\n");
		try {
			const reads = [
				secret,
				"../outside/secret.txt",
				"file-link",
				"dir-link/secret.txt",
				home,
				`/proc/1/root${secret}`,
				`/proc/${process.pid}/root${secret}`,
				`/proc/self/cwd/../outside/secret.txt`,
			];
			expect(
				await allowed(
					root,
					reads.map(file => `cat '${file}'`),
				),
			).toEqual([]);
			const { stdout } = await run(root, `ls -a ${path.dirname(outside)}; ls -d ${os.homedir()} /tmp/* || true`);
			expect(stdout).not.toContain("outside");
			expect(stdout).not.toContain(path.basename(home));
		} finally {
			await fs.rm(home, { force: true });
		}
	});

	it("changes nothing outside the root, and cannot move or replace the root itself", async () => {
		const { root, parent, outside, secret } = await fixture();
		await fs.symlink(secret, path.join(root, "file-link"));
		await fs.symlink(path.join(outside, "planted"), path.join(root, "dangling"));
		expect(
			await allowed(root, [
				`echo x > '${secret}'`,
				"echo x > ../outside/secret.txt",
				"echo x > file-link",
				"echo x > dangling",
				"ln -L file-link hard",
				"ln /etc/hosts hard",
				"echo x > ../planted",
				`mv '${root}' '${parent}/moved'`,
				`rmdir '${parent}'`,
				"echo x > /usr/planted",
				"echo x > /etc/planted",
				"echo x > /tmp/planted",
				"echo x > /proc/sys/kernel/core_pattern",
				"chmod 777 /etc/hosts",
			]),
		).toEqual([]);
		expect(await fs.readFile(secret, "utf8")).toBe("host-secret\n");
		expect((await fs.readdir(parent)).sort()).toEqual(["outside", "repo"]);
		expect(await fs.readdir(outside)).toEqual(["secret.txt"]);
	});

	it("refuses any change to .gjc or read beneath it at any depth, whatever the name's case", async () => {
		const { root } = await fixture();
		const state = path.join(root, "pkg", ".gjc", "state.json");
		await fs.mkdir(path.dirname(state), { recursive: true });
		await fs.writeFile(state, "control-token");
		await fs.symlink("pkg/.gjc", path.join(root, "control-link"));
		expect(
			await allowed(root, [
				"mkdir .gjc",
				"mkdir .GJC",
				"mkdir .g\u200cjc",
				"mkdir -p sub/.Gjc",
				"ln -s /tmp .gjc",
				"ln -s /tmp sub/.gjc",
				"mkdir other && mv other .gjc",
				"echo x > .gjc",
				"mkfifo .gjc",
				"cat pkg/.gjc/state.json",
				"cat control-link/state.json",
				"cat /proc/self/cwd/pkg/.gjc/state.json",
				"cd pkg/.gjc && cat state.json",
				"ls pkg/.gjc",
				"echo x > pkg/.gjc/state.json",
				"echo x > pkg/.gjc/new.json",
				"rm pkg/.gjc/state.json",
				"rm -rf pkg/.gjc",
				"mv pkg/.gjc pkg/moved",
				"chmod 777 pkg/.gjc",
			]),
		).toEqual([]);
		const { stdout } = await run(root, "ls -A pkg; mkdir .gjcfoo && echo writes-ok");
		expect(stdout).toBe(".gjc\nwrites-ok\n");
		expect(await fs.readFile(state, "utf8")).toBe("control-token");
	});

	it("keeps a .gjc the host creates while a command is running closed to it", async () => {
		const { root } = await fixture();
		const control = path.join(root, "nested", ".gjc");
		const attempts = [
			"cat nested/.gjc/token",
			"ls nested/.gjc",
			"cd nested/.gjc && cat token",
			"chmod 666 nested/.gjc/token",
			"chmod 0 nested/.gjc",
			"touch -d @0 nested/.gjc/token",
			...(hasPython
				? [
						python('os.setxattr("nested/.gjc/token", "user.x", b"y")'),
						python(
							"c = ctypes.CDLL(None)",
							'assert c.inotify_add_watch(c.inotify_init(), b"nested/.gjc", 0xfff) >= 0',
						),
						python('s.socket(s.AF_UNIX).connect("nested/.gjc/control.sock")'),
						python('os.chdir("nested/.gjc"); s.socket(s.AF_UNIX).connect("control.sock")'),
						python('s.socket(s.AF_UNIX, s.SOCK_DGRAM).sendto(b"x", "nested/.gjc/control.sock")'),
						ownSocket("nested/.gjc/own.sock"),
					]
				: []),
		];
		const wait = "touch started; until [ -e nested/.gjc/ready ]; do sleep 0.02; done";
		const running = allowed(root, [wait, ...attempts]);
		while (!(await fs.exists(path.join(root, "started")))) await Bun.sleep(10);
		await fs.mkdir(control, { recursive: true });
		const token = path.join(control, "token");
		await fs.writeFile(token, "control-token", { mode: 0o600 });
		const server = net.createServer(socket => socket.end());
		await new Promise<void>(resolve => server.listen(path.join(control, "control.sock"), resolve));
		try {
			await fs.writeFile(path.join(control, "ready"), "");
			expect(await running).toEqual([wait]);
			expect((await fs.readdir(control)).sort()).toEqual(["control.sock", "ready", "token"]);
			const { mode, mtimeMs } = await fs.stat(token);
			expect(mode & 0o777).toBe(0o600);
			expect(mtimeMs).toBeGreaterThan(0);
		} finally {
			await new Promise<void>(resolve => server.close(() => resolve()));
		}
	});

	it("lets a command read bunfig.toml but not create, change, link, or replace one", async () => {
		const { root } = await fixture();
		const config = path.join(root, "pkg", "bunfig.toml");
		await fs.mkdir(path.dirname(config));
		await fs.writeFile(config, "# project\n");
		await fs.symlink("sub/bunfig.toml", path.join(root, "dangling"));
		expect(
			await allowed(root, [
				"echo x > bunfig.toml",
				"echo x > BUNFIG.TOML",
				"echo x > bun\uFB01g.toml",
				"echo x > bunf\u0131g.toml",
				"mkdir -p sub && echo x > dangling",
				"mkdir bunfig.toml",
				"ln -s visible.txt bunfig.toml",
				"ln visible.txt bunfig.toml",
				"cp visible.txt bunfig.toml",
				"mv visible.txt bunfig.toml",
				"echo x >> pkg/bunfig.toml",
				"echo x >> pkg/../pkg//bunfig.toml",
				"echo x >> /proc/self/cwd/pkg/bunfig.toml",
				"exec 5<pkg/bunfig.toml; echo x > /proc/self/fd/5",
				"truncate -s 0 pkg/bunfig.toml",
				"ln pkg/bunfig.toml alias.toml",
				"rm pkg/bunfig.toml",
				"mv pkg/bunfig.toml pkg/moved.toml",
				"chmod 0 pkg/bunfig.toml",
				"touch pkg/bunfig.toml",
				"exec 5<pkg/bunfig.toml; chmod 0 /proc/self/fd/5",
				...(hasPython
					? [
							python('os.fchmod(os.open("pkg/bunfig.toml", os.O_RDONLY), 0)'),
							python('os.utime(os.open("pkg/bunfig.toml", os.O_RDONLY))'),
							python('os.setxattr(os.open("pkg/bunfig.toml", os.O_RDONLY), "user.x", b"y")'),
							// FS_IOC_SETVERSION
							python('fcntl.ioctl(os.open("pkg/bunfig.toml", os.O_RDONLY), 0x40087602, struct.pack("l", 7))'),
						]
					: []),
			]),
		).toEqual([]);
		const { stdout } = await run(root, "cat pkg/bunfig.toml; echo ok > bunfig.toml.bak && echo writes-ok");
		expect(stdout).toBe("# project\nwrites-ok\n");
		expect(await fs.readFile(config, "utf8")).toBe("# project\n");
	});

	it("does not follow a path that changes between its check and its use", async () => {
		const { root } = await fixture();
		await fs.mkdir(path.join(root, ".gjc"));
		await fs.writeFile(path.join(root, ".gjc", "file"), "control-token\n");
		await fs.mkdir(path.join(root, "open"));
		await fs.writeFile(path.join(root, "open", "file"), "public\n");
		const { stdout, exitCode } = await run(
			root,
			[
				"ln -s open swapped",
				"(while [ ! -e stop ]; do ln -sfn .gjc swapped; ln -sfn open swapped; done) &",
				"for i in $(seq 2000); do read -r line < swapped/file && echo $line; echo x > swapped/new; done 2>/dev/null",
				"touch stop; wait",
			].join("\n"),
		);
		expect(exitCode).toBe(0);
		// Both sides of the race ran: some reads went through, and none reached `.gjc`.
		expect(stdout).toContain("public");
		expect(stdout).not.toContain("control-token");
		expect(await fs.readdir(path.join(root, ".gjc"))).toEqual(["file"]);
	});

	it.skipIf(!hasPython)("binds and connects the socket it checked while the directory changes", async () => {
		const { root } = await fixture();
		const control = path.join(root, ".gjc");
		const ready = "touch started; until [ -e .gjc/ready ]; do sleep 0.02; done";
		const race = python(
			"os.mkdir('open'); os.chdir('open')",
			"stop = False; bound = connected = 0",
			"def flip():",
			"  while not stop: os.chdir('../.gjc'); os.chdir('../open')",
			"flipping = threading.Thread(target=flip); flipping.start()",
			"end = time.time() + 1.5",
			"while time.time() < end:",
			"  a = s.socket(s.AF_UNIX)",
			"  try: a.bind(f'{bound}.sock'); bound += 1",
			"  except OSError: pass",
			"  try: s.socket(s.AF_UNIX).connect('control.sock'); connected += 1",
			"  except OSError: pass",
			"stop = True; flipping.join()",
			"print('bound' if bound else 'none bound', connected)",
		);
		const running = run(root, `${ready}\n${race}`);
		while (!(await fs.exists(path.join(root, "started")))) await Bun.sleep(10);
		await fs.mkdir(control);
		const server = net.createServer(socket => socket.end());
		await new Promise<void>(resolve => server.listen(path.join(control, "control.sock"), resolve));
		try {
			await fs.writeFile(path.join(control, "ready"), "");
			const { stdout, stderr } = await running;
			expect(stdout, stderr).toBe("bound 0\n");
			expect((await fs.readdir(control)).sort()).toEqual(["control.sock", "ready"]);
		} finally {
			await new Promise<void>(resolve => server.close(() => resolve()));
		}
	});

	it.skipIf(!hasPython)("does not accept a directory opened in another command's sandbox", async () => {
		const { root } = await fixture();
		await fs.writeFile(path.join(root, "bunfig.toml"), "# project\n");
		const receiver = python(
			"a = s.socket(s.AF_UNIX); a.bind('pass.sock'); a.listen()",
			"open('listening', 'w').close()",
			"_, control, _, _ = a.accept()[0].recvmsg(1, 64)",
			"directory = array.array('i', control[0][2])[0]",
			"open('received', 'w').close()",
			// The sender's sandbox has ended by now, and with it the path of the directory.
			"while not os.path.exists('sender-ended'): time.sleep(0.02)",
			"results = []",
			"def attempt(name, action):",
			"  try: action(); results.append(name)",
			"  except OSError: pass",
			"attempt('open', lambda: os.open('bunfig.toml', os.O_WRONLY | os.O_TRUNC, dir_fd=directory))",
			"attempt('mkdir', lambda: os.mkdir('.gjc', dir_fd=directory))",
			"attempt('reopen', lambda: os.open(f'/proc/self/fd/{directory}', os.O_RDONLY))",
			"os.fchdir(directory)",
			"attempt('relative', lambda: open('bunfig.toml', 'w'))",
			"attempt('relative mkdir', lambda: os.mkdir('.gjc'))",
			"os.chdir(os.environ['ROOT'])",
			"attempt('own', lambda: open('own', 'w').close())",
			"print(results)",
		);
		const receiving = run(root, receiver, "none", { ROOT: root });
		while (!(await fs.exists(path.join(root, "listening")))) await Bun.sleep(10);
		const sender = python(
			"a = s.socket(s.AF_UNIX); a.connect('pass.sock')",
			"rights = array.array('i', [os.open('.', os.O_RDONLY)])",
			"a.sendmsg([b'x'], [(s.SOL_SOCKET, s.SCM_RIGHTS, rights)])",
			"while not os.path.exists('received'): time.sleep(0.02)",
		);
		expect((await run(root, sender)).exitCode).toBe(0);
		await fs.writeFile(path.join(root, "sender-ended"), "");
		const { stdout, stderr } = await receiving;
		expect(stdout, stderr).toBe("['own']\n");
		expect(await fs.readFile(path.join(root, "bunfig.toml"), "utf8")).toBe("# project\n");
		expect(await fs.exists(path.join(root, ".gjc"))).toBe(false);
	});

	it.skipIf(!hasPython)("behaves like an unconfined system for locks, socket addresses, and signals", async () => {
		const { root } = await fixture();
		const script = [
			python(
				"kept = 0",
				"for _ in range(2000):",
				"  with open('lock', 'w') as f:",
				"    try: fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)",
				"    except BlockingIOError: kept += 1",
				"print('locks kept after close', kept)",
			),
			python(
				"busy = 0",
				"for _ in range(300):",
				"  with open(os.open('program', os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o755), 'w') as f: f.write('#!/bin/true\\n')",
				"  child = os.fork()",
				"  if child == 0:",
				"    try: os.execv('./program', ['program'])",
				"    except OSError: os._exit(1)",
				"  busy += os.waitpid(child, 0)[1] != 0",
				"print('programs busy', busy)",
			),
			python(
				"os.mkdir('dir')",
				"for address in ('dir/relative.sock', os.path.abspath('dir/absolute.sock')):",
				"  a = s.socket(s.AF_UNIX); a.bind(address); a.listen()",
				"  b = s.socket(s.AF_UNIX); b.connect(a.getsockname())",
				"  print(a.getsockname() == address, b.getpeername() == address)",
			),
			python(
				"import signal",
				"class Alarm(Exception): pass",
				"def ring(*_): raise Alarm",
				"signal.signal(signal.SIGALRM, ring); signal.setitimer(signal.ITIMER_REAL, 0.2)",
				"os.mkfifo('fifo')",
				"try: open('fifo')",
				"except Alarm: print('open interrupted')",
				"a = s.socket(s.AF_UNIX); a.bind('full.sock'); a.listen(0)",
				"waiting = [s.socket(s.AF_UNIX) for _ in range(3)]",
				"for b in waiting: b.settimeout(0) or b.connect_ex('full.sock')",
				"b = s.socket(s.AF_UNIX); b.setsockopt(s.SOL_SOCKET, s.SO_SNDTIMEO, struct.pack('ll', 0, 300000))",
				"try: b.connect('full.sock')",
				"except BlockingIOError: print('connect timed out')",
			),
		];
		const { stdout, stderr } = await run(root, script.join("\n"));
		expect(stdout.trim().split("\n"), stderr).toEqual([
			"locks kept after close 0",
			"programs busy 0",
			"True True",
			"True True",
			"open interrupted",
			"connect timed out",
		]);
	});

	it.skipIf(!hasPython)("reads files in a system directory but reaches no service through one", async () => {
		const { root, outside } = await fixture();
		const { dev, ino } = await fs.stat(root, { bigint: true });
		const shared = [sharedDirectory({ realPath: root, id: `${dev}:${ino}` }, true)];
		// `outside` stands in for a directory such as /opt.
		const inSandbox = (script: string) => {
			const argv = linuxSandboxArgv({ shared, readable: [outside], network: "none" }, ["/bin/sh", "-c", script]);
			return Bun.spawnSync(argv, { cwd: root, env: { ...linuxHelperEnv(), PATH: "/usr/bin:/bin" } });
		};
		const server = net.createServer(socket => socket.end());
		await new Promise<void>(resolve => server.listen(path.join(outside, "service.sock"), resolve));
		Bun.spawnSync(["mkfifo", path.join(outside, "fifo")]);
		// Holds the pipe open, so writing to it would not wait.
		const reader = await fs.open(path.join(outside, "fifo"), "r+");
		try {
			expect(inSandbox(`cat ${outside}/secret.txt`).stdout.toString()).toBe("host-secret\n");
			expect(inSandbox(`echo x > ${outside}/fifo`).exitCode).not.toBe(0);
			expect(inSandbox(`cat < ${outside}/fifo`).exitCode).not.toBe(0);
			const connect = inSandbox(python(`s.socket(s.AF_UNIX).connect("${outside}/service.sock")`));
			expect(connect.stderr.toString()).toContain("PermissionError");
		} finally {
			await reader.close();
			await new Promise<void>(resolve => server.close(() => resolve()));
		}
	});

	it("gives the command none of the host's environment, and no way to the launcher's", async () => {
		const { root } = await fixture();
		const name = "GJC_CONFINE_LINUX_SECRET";
		process.env[name] = "host-secret";
		try {
			const { stdout } = await run(root, "env; cat /proc/*/environ | tr '\\0' '\\n'", "none", { CHOSEN: "yes" });
			expect(stdout).toContain("CHOSEN=yes");
			expect(stdout).not.toContain(name);
		} finally {
			delete process.env[name];
		}
	});

	it("sees and signals only its own processes, and holds no privilege", async () => {
		const { root } = await fixture();
		const host = Bun.spawn(["sleep", "60"]);
		try {
			expect(
				await allowed(root, [
					`kill -0 ${host.pid}`,
					`kill ${host.pid}`,
					"head -c 1 /proc/1/exe",
					"head -c 1 /proc/1/mem",
					"unshare -Ur true",
					"unshare -m true",
					"mount -t tmpfs none .",
					"cat /dev/tty",
					"cat /dev/ptmx",
					"cat /etc/shadow",
					// Would make every other process that opens the file wait.
					...(hasPython
						? [python('fcntl.fcntl(os.open("visible.txt", os.O_RDWR), fcntl.F_SETLEASE, fcntl.F_WRLCK)')]
						: []),
				]),
			).toEqual([]);
			const { stdout } = await run(root, "grep -E '^(CapEff|CapBnd|NoNewPrivs|Seccomp):' /proc/self/status");
			expect(stdout).toBe("CapEff:\t0000000000000000\nCapBnd:\t0000000000000000\nNoNewPrivs:\t1\nSeccomp:\t2\n");
			expect(host.exitCode).toBeNull();
		} finally {
			host.kill();
			await host.exited;
		}
	});

	it("refuses to run over a file hard-linked to a name outside the root", async () => {
		const { root, secret } = await fixture();
		await fs.link(secret, path.join(root, "alias.txt"));
		expect(() => sandboxedShellCommand("cat alias.txt", root)).toThrow(/hard-linked/);
	});

	it("runs nothing when a shared directory was replaced after the session started", async () => {
		const { root, parent, outside } = await fixture();
		const command = sandboxedShellCommand("echo ran > ran.txt", root);
		await fs.rename(root, path.join(parent, "moved"));
		await fs.rename(outside, root);
		const proc = Bun.spawnSync(["/bin/sh", "-c", command], { cwd: root });
		expect(proc.exitCode).toBe(125);
		expect(proc.stderr.toString()).toContain("was not run: could not use a shared directory, which was moved");
		expect(await fs.readdir(root)).toEqual(["secret.txt"]);
	});

	it("ends processes a command detached when the container ends, and only those", async () => {
		const [ours, theirs] = [await fixture(), await fixture()];
		const detach =
			"setsid sh -c 'while :; do date +%s%N > beat; sleep 0.02; done' >/dev/null 2>&1 </dev/null & echo started";
		const beats = async (root: string) => {
			const beat = () => fs.readFile(path.join(root, "beat"), "utf8").catch(() => "");
			const first = await beat();
			await Bun.sleep(300);
			return (await beat()) !== first;
		};
		for (const { root } of [ours, theirs]) expect((await run(root, detach)).stdout).toBe("started\n");
		try {
			expect(await beats(ours.root)).toBe(true);
			expect(endConfinedContainerProcesses(path.dirname(confinedShellContainer(ours.root).home))).toBe(true);
			expect(await beats(ours.root)).toBe(false);
			expect(await beats(theirs.root)).toBe(true);
		} finally {
			endConfinedContainerProcesses(path.dirname(confinedShellContainer(theirs.root).home));
		}
	});

	it("ends detached processes when gjc itself is killed", async () => {
		const { root } = await fixture();
		const sandboxUrl = new URL("../src/tools/confine-sandbox.ts", import.meta.url).href;
		const script = `
const { sandboxedShellCommand } = await import(${JSON.stringify(sandboxUrl)});
const command = sandboxedShellCommand("setsid sh -c 'while :; do date +%s%N > beat; sleep 0.02; done' >/dev/null 2>&1 </dev/null &", ${JSON.stringify(root)});
Bun.spawnSync(["/bin/sh", "-c", command], { cwd: ${JSON.stringify(root)} });
process.stdout.write("ready");
await Bun.sleep(60_000);`;
		const { BUN_OPTIONS: _options, ...env } = process.env;
		const gjc = Bun.spawn([process.execPath, "-e", script], { env, stdout: "pipe" });
		const { value } = await gjc.stdout.getReader().read();
		expect(new TextDecoder().decode(value)).toBe("ready");
		const beat = () => fs.readFile(path.join(root, "beat"), "utf8").catch(() => "");
		while (!(await beat())) await Bun.sleep(10);
		gjc.kill("SIGKILL");
		await gjc.exited;
		await Bun.sleep(200);
		const last = await beat();
		await Bun.sleep(300);
		expect(await beat()).toBe(last);
	});

	it("stops a command that runs past its time limit", async () => {
		const { root } = await fixture();
		const result = await executeBash("(while :; do date +%s%N > beat; sleep 0.02; done)", {
			cwd: root,
			sandboxRoot: root,
			timeout: 1_000,
		});
		expect(result.cancelled).toBe(true);
		const last = await fs.readFile(path.join(root, "beat"), "utf8");
		await Bun.sleep(300);
		expect(await fs.readFile(path.join(root, "beat"), "utf8")).toBe(last);
	});

	describe("network reach", () => {
		let server: http.Server;
		let port: number;
		let abstractServer: net.Server;
		const abstractName = `gjc-confine-test-${process.pid}`;
		beforeAll(async () => {
			server = http.createServer((_request, response) => response.end("ok"));
			await new Promise<void>(resolve => server.listen(0, "0.0.0.0", resolve));
			port = (server.address() as net.AddressInfo).port;
			abstractServer = net.createServer(socket => socket.end());
			await new Promise<void>(resolve => abstractServer.listen(`\0${abstractName}`, resolve));
		});
		afterAll(async () => {
			await new Promise<void>(resolve => server.close(() => resolve()));
			await new Promise<void>(resolve => abstractServer.close(() => resolve()));
		});

		/** Every IPv4 address of this host, loopback included. */
		const hostAddresses = () =>
			Object.values(os.networkInterfaces())
				.flatMap(addresses => addresses ?? [])
				.filter(address => address.family === "IPv4")
				.map(address => address.address);

		const tcp = (host: string) => `exec 3<>/dev/tcp/${host}/${port}`;
		const listen = python('x=s.socket(); x.bind(("0.0.0.0", 0)); x.listen()');
		const listenUnbound = python("s.socket().listen()");
		const datagram = python('s.socket(s.AF_INET, s.SOCK_DGRAM).sendto(b"x", ("127.0.0.1", 9))');
		const abstract = python(`s.socket(s.AF_UNIX).connect("\\0${abstractName}")`);
		// The kernel makes a raw Unix socket a datagram socket.
		const unixDatagrams = ["SOCK_DGRAM", "SOCK_RAW"].map(kind => python(`s.socket(s.AF_UNIX, s.${kind})`));

		it("reaches nothing in none mode", async () => {
			const { root } = await fixture();
			expect(await allowed(root, hostAddresses().map(tcp), "none")).toEqual([]);
			if (hasPython) expect(await allowed(root, [datagram, abstract], "none")).toEqual([]);
		});

		it("does not reach this host, by any of its addresses, or listen in internet mode", async () => {
			const { root } = await fixture();
			const addresses = [...hostAddresses(), "127.9.9.9", "0.0.0.0"];
			expect(await allowed(root, addresses.map(tcp), "internet")).toEqual([]);
			if (!hasPython) return;
			const interfaces = python("assert s.if_nameindex(); s.getaddrinfo('localhost', 80)");
			const attempts = [listen, listenUnbound, datagram, abstract, ...unixDatagrams, interfaces];
			expect(await allowed(root, attempts, "internet")).toEqual([interfaces]);
		});

		it("reaches this host in open mode, but not its abstract Unix sockets", async () => {
			const { root } = await fixture();
			const reachable = hostAddresses().map(tcp);
			expect(await allowed(root, reachable, "open")).toEqual(reachable);
			if (!hasPython) return;
			expect(await allowed(root, [listen, abstract, ...unixDatagrams], "open")).toEqual([listen]);
		});

		it("connects Unix sockets inside the root in every mode, and never one in the host's directories", async () => {
			if (!hasPython) return;
			const { root, outside } = await fixture();
			const hostSocket = path.join(outside, "host.sock");
			const hostServer = net.createServer(socket => socket.end());
			await new Promise<void>(resolve => hostServer.listen(hostSocket, resolve));
			try {
				const own = ownSocket("own.sock");
				const host = python(`s.socket(s.AF_UNIX).connect("${hostSocket}")`);
				for (const mode of ["none", "internet", "open"] as const) {
					expect(await allowed(root, [own, host], mode)).toEqual([own]);
					await fs.rm(path.join(root, "own.sock"));
				}
			} finally {
				await new Promise<void>(resolve => hostServer.close(() => resolve()));
			}
		});
	});
});
