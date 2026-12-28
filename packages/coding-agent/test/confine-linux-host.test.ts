import { afterEach, describe, expect, it } from "bun:test";
import * as fs from "node:fs/promises";
import * as os from "node:os";
import * as path from "node:path";
import { confinedHostEnvironmentRefusal } from "../src/tools/workspace-confine";

/** What the host itself loads and runs around a confined session, where Linux differs from macOS. */
describe.skipIf(process.platform !== "linux")("--confine Linux host inputs", () => {
	const cleanup: string[] = [];
	afterEach(async () => {
		for (const dir of cleanup.splice(0)) await fs.rm(dir, { recursive: true, force: true });
	});

	async function fixture() {
		const parent = await fs.realpath(await fs.mkdtemp(path.join(os.tmpdir(), "confine-linux-host-")));
		cleanup.push(parent);
		const root = path.join(parent, "root");
		await fs.mkdir(path.join(root, "bin"), { recursive: true });
		return { parent, root };
	}

	it("refuses a dynamic loader variable that leads into the root or to the current directory", async () => {
		const { parent, root } = await fixture();
		const refusal = (env: Record<string, string>) =>
			confinedHostEnvironmentRefusal(root, { PATH: "/usr/bin", ...env });
		for (const [name, value] of [
			["LD_LIBRARY_PATH", "/opt/lib:"],
			["LD_LIBRARY_PATH", ":/opt/lib"],
			["LD_LIBRARY_PATH", "/opt/a::/opt/b"],
			["LD_LIBRARY_PATH", "/opt/a;"],
			["LD_LIBRARY_PATH", "."],
			["LD_LIBRARY_PATH", "lib"],
			["LD_LIBRARY_PATH", `/opt/lib:${root}`],
			["LD_LIBRARY_PATH", `/opt/lib;${root}/lib`],
			["LD_PRELOAD", "./hook.so"],
			["LD_PRELOAD", `libc.so.6 ${root}/hook.so`],
			["LD_AUDIT", `/opt/audit.so:${root}/audit.so`],
		] as const) {
			expect(refusal({ [name]: value }), `${name}=${value}`).toContain(name);
		}
		for (const [name, value] of [
			["LD_LIBRARY_PATH", ""],
			["LD_LIBRARY_PATH", `/opt/lib:${parent}/lib`],
			["LD_PRELOAD", "libjemalloc.so.2"],
			["LD_PRELOAD", "/usr/lib/libjemalloc.so.2 "],
			["LD_AUDIT", ""],
		] as const) {
			expect(refusal({ [name]: value }), `${name}=${value}`).toBeUndefined();
		}
	});

	it("refuses a program the host starts by name that is a link into the root", async () => {
		const { parent, root } = await fixture();
		const bin = path.join(parent, "bin");
		await fs.mkdir(bin);
		await fs.symlink(path.join(root, "bin", "tool"), path.join(bin, "tool"));
		expect(confinedHostEnvironmentRefusal(root, { PATH: bin })).toBeUndefined();
		await fs.symlink(path.join(root, "bin", "xdg-open"), path.join(bin, "xdg-open"));
		expect(confinedHostEnvironmentRefusal(root, { PATH: bin })).toContain("xdg-open is a link");
	});

	it("refuses a PATH entry that reaches the root through /proc", async () => {
		const { root } = await fixture();
		const script = `import { confinedHostEnvironmentRefusal } from ${JSON.stringify(path.resolve(import.meta.dir, "../src/tools/workspace-confine.ts"))};
console.log(confinedHostEnvironmentRefusal(${JSON.stringify(root)}, { PATH: "/usr/bin:/proc/self/cwd/bin" }));`;
		const run = Bun.spawnSync([process.execPath, "--no-env-file", "-e", script], { cwd: root });
		expect(run.stdout.toString()).toContain('the PATH entry "/proc/self/cwd/bin" resolves');
	});
});
