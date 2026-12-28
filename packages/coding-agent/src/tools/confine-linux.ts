import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import type { ConfinedDirectory, ConfinedLaunchOptions } from "@gajae-code/natives";
import { isCompiledBinary } from "@gajae-code/utils/env";
import { helperArgv } from "../exec/helper-argv";
import { CONFINE_LAUNCH_ARG, CONFINE_LAUNCH_FAILURE_PREFIX } from "./confine-launch-protocol";
import { LINUX_SYSTEM_READ_SUBPATHS, type PinnedRoot } from "./workspace-confine";

/** What a caller decides about a Linux sandbox; the rest is the same for every launch. */
export interface LinuxSandbox extends Pick<ConfinedLaunchOptions, "shared" | "network" | "lock"> {
	/** Host paths readable besides the system's. */
	readable?: readonly string[];
	/**
	 * Host paths the program needs only to load its code. With these, they and the system's
	 * are closed to it once it calls `confinedStartupDone`.
	 */
	startup?: readonly string[];
	/** Directories that exist but hold only what `readable` places in them. */
	empty?: readonly string[];
	/** Paths beneath a shared directory shown as empty and unreadable. */
	hidden?: readonly string[];
}

/** `directory` as the launcher checks it: by path and by the identity pinned for it. */
export function sharedDirectory(directory: PinnedRoot, writable: boolean): ConfinedDirectory {
	return { path: directory.realPath, id: directory.id, writable };
}

/**
 * The command line that runs `argv` in `sandbox`. The launcher is a gjc helper process: it
 * needs the native library, and everything it starts in the sandbox ends when this process
 * does.
 */
export function linuxSandboxArgv(sandbox: LinuxSandbox, argv: readonly string[]): string[] {
	const options: Omit<ConfinedLaunchOptions, "argv"> = {
		shared: sandbox.shared,
		readable: [...(sandbox.startup ? [] : LINUX_SYSTEM_READ_SUBPATHS), ...(sandbox.readable ?? [])],
		startup: sandbox.startup ? [...LINUX_SYSTEM_READ_SUBPATHS, ...sandbox.startup] : [],
		empty: [...(sandbox.empty ?? [])],
		hidden: [...(sandbox.hidden ?? [])],
		network: sandbox.network,
		lock: sandbox.lock,
		owner: process.pid,
		staging: fs.realpathSync(os.tmpdir()),
	};
	return [
		...helperArgv(CONFINE_LAUNCH_ARG, path.join(import.meta.dir, "confine-launch-entry.ts")),
		JSON.stringify(options),
		...argv,
	];
}

/**
 * The environment a gjc helper needs to find its native library: nothing else from the host
 * reaches the launcher, which hands its environment on to the program.
 */
export function linuxHelperEnv(): Record<string, string> {
	const env: Record<string, string> = { HOME: os.homedir() };
	if (process.env.XDG_DATA_HOME) env.XDG_DATA_HOME = process.env.XDG_DATA_HOME;
	return env;
}

/**
 * Host paths a gjc helper that runs inside the sandbox loads its own code from. The
 * compiled binary carries its code and unpacks its native library; a source run reads its
 * packages and their dependencies. A confined root may contain none of them
 * (`confineSourceWorkerRefusal`, `confineStorageLaunchRefusal`).
 */
export function linuxHelperRuntimePaths(): string[] {
	const paths = [process.execPath];
	if (isCompiledBinary()) {
		const { HOME, XDG_DATA_HOME } = linuxHelperEnv();
		if (XDG_DATA_HOME) paths.push(path.join(XDG_DATA_HOME, "gjc", "natives"));
		paths.push(path.join(HOME!, ".gjc", "natives"));
	} else {
		const packageRoot = path.resolve(import.meta.dir, "../..");
		paths.push(packageRoot);
		for (let dir = packageRoot; dir !== path.dirname(dir); dir = path.dirname(dir)) {
			const modules = path.join(dir, "node_modules");
			paths.push(modules);
			// Workspace packages are links to their directories.
			for (const name of readdirOrEmpty(path.join(modules, "@gajae-code"))) {
				paths.push(path.join(modules, "@gajae-code", name));
			}
		}
	}
	const real = paths.flatMap(candidate => {
		try {
			return [fs.realpathSync(candidate)];
		} catch {
			return [];
		}
	});
	return [...new Set(real)];
}

function readdirOrEmpty(dir: string): string[] {
	try {
		return fs.readdirSync(dir);
	} catch {
		return [];
	}
}

/** Kernel settings that turn off what the launcher needs, with the value that does. */
const BLOCKING_SETTINGS = [
	{ file: "/proc/sys/kernel/apparmor_restrict_unprivileged_userns", blocks: "1" },
	{ file: "/proc/sys/kernel/unprivileged_userns_clone", blocks: "0" },
	{ file: "/proc/sys/user/max_user_namespaces", blocks: "0" },
] as const;

function blockingSetting(): string | undefined {
	for (const { file, blocks } of BLOCKING_SETTINGS) {
		try {
			if (fs.readFileSync(file, "utf8").trim() === blocks) {
				return `${file.slice("/proc/sys/".length).replaceAll("/", ".")}=${blocks}`;
			}
		} catch {
			// This kernel has no such setting.
		}
	}
	return undefined;
}

/** Writes a file, then fails unless the sandbox stops it from creating a `.gjc`. */
const PROBE_SCRIPT = "echo ok > written && ! mkdir .gjc 2>/dev/null && cat written";

function probeLinuxSandbox(): string | undefined {
	let probeDir: string | undefined;
	try {
		probeDir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "gjc-confine-probe-")));
		const { dev, ino } = fs.lstatSync(probeDir, { bigint: true });
		const shared = [sharedDirectory({ realPath: probeDir, id: `${dev}:${ino}` }, true)];
		const probe = Bun.spawnSync(linuxSandboxArgv({ shared, network: "none" }, ["/bin/sh", "-c", PROBE_SCRIPT]), {
			cwd: probeDir,
			env: linuxHelperEnv(),
			stdin: "ignore",
		});
		if (probe.exitCode === 0 && probe.stdout.toString() === "ok\n") return undefined;
		const output = probe.stderr.toString().trim().replace(CONFINE_LAUNCH_FAILURE_PREFIX, "");
		const reason = output || `the trial command ended with ${probe.signalCode ?? `code ${probe.exitCode}`}`;
		const setting = blockingSetting();
		return setting ? `${reason} (the system setting ${setting} prevents it)` : reason;
	} catch (error) {
		return error instanceof Error ? error.message : String(error);
	} finally {
		if (probeDir) fs.rmSync(probeDir, { recursive: true, force: true });
	}
}

let probed: { refusal: string | undefined } | undefined;

/**
 * Why this Linux system cannot run the sandbox, or `undefined` when it can. Whether the
 * kernel allows each step depends on its version, its settings, and any container around
 * gjc, so this runs a command in a sandbox once per process instead of guessing.
 */
export function linuxSandboxRefusal(): string | undefined {
	probed ??= { refusal: probeLinuxSandbox() };
	return probed.refusal;
}
