import { afterEach, describe, expect, it } from "bun:test";
import * as fs from "node:fs/promises";
import * as os from "node:os";
import * as path from "node:path";
import { processSandboxRefusal } from "../../src/tools/confine-sandbox";
import {
	confinedAstEdit,
	confinedAstGrep,
	confinedDirectoryTree,
	confinedGlob,
	confinedGrep,
	confineWalkWorkerArgv,
} from "../../src/tools/confine-walk";

/** Skipped, never passed, where this system cannot run the sandbox. */
const sandboxed = process.platform === "linux" && processSandboxRefusal() === undefined;

describe.skipIf(!sandboxed)("--confine Linux walk sandbox", () => {
	const cleanup: string[] = [];
	afterEach(async () => {
		for (const dir of cleanup.splice(0)) await fs.rm(dir, { recursive: true, force: true });
	});

	async function fixture() {
		const parent = await fs.realpath(await fs.mkdtemp(path.join(os.tmpdir(), "confine-linux-walk-")));
		cleanup.push(parent);
		const root = path.join(parent, "repo");
		const outside = path.join(parent, "outside");
		await fs.mkdir(path.join(root, "dir"), { recursive: true });
		await fs.mkdir(outside);
		await fs.writeFile(path.join(root, "dir", "inside.txt"), "needle inside\n");
		await fs.writeFile(path.join(outside, "secret.txt"), "needle host-secret\n");
		await fs.writeFile(path.join(outside, "secret.ts"), "legacyWrap(hostSecret, token)\n");
		return { parent, root, outside };
	}

	const grep = (root: string, target: string, pattern = "needle") =>
		confinedGrep(root)({ pattern, path: target, hidden: true, cache: false });

	it("searches, lists, and edits beneath the root", async () => {
		const { root } = await fixture();
		expect((await grep(root, root)).matches.map(match => match.path)).toEqual(["dir/inside.txt"]);
		const streamed: string[] = [];
		await confinedGlob(root, { pattern: "**/*.txt", path: root }, (_error, match) => streamed.push(match.path));
		expect(streamed).toEqual(["dir/inside.txt"]);
		expect((await confinedDirectoryTree(root, root, { maxDepth: 2 })).rendered).toContain("inside.txt");

		const file = path.join(root, "code.ts");
		await fs.writeFile(file, "legacyWrap(x, y)\n");
		const edit = { rewrites: { "legacyWrap($A, $B)": "modernWrap($A, $B)" }, path: file, literalPath: true };
		expect(await confinedAstEdit(root, { ...edit, dryRun: true })).toMatchObject({ applied: false });
		expect(await fs.readFile(file, "utf8")).toBe("legacyWrap(x, y)\n");
		expect(await confinedAstEdit(root, { ...edit, dryRun: false })).toMatchObject({ applied: true });
		expect(await fs.readFile(file, "utf8")).toBe("modernWrap(x, y)\n");
	});

	it("does not open an outside file or directory through a link beneath the root", async () => {
		const { root, outside } = await fixture();
		// What a swap between the tool's path check and the walk leaves behind.
		await fs.symlink(outside, path.join(root, "dir-link"));
		await fs.symlink(path.join(outside, "secret.txt"), path.join(root, "file-link.txt"));
		await fs.symlink(path.join(outside, "secret.ts"), path.join(root, "code-link.ts"));
		const codeLink = path.join(root, "code-link.ts");
		// Files the worker itself could read while it started.
		const worker = path.resolve(import.meta.dir, "../../package.json");
		await fs.symlink(worker, path.join(root, "worker-link.json"));
		await fs.symlink("/etc/passwd", path.join(root, "system-link.txt"));
		const reads = async (name: string) => (await grep(root, path.join(root, name), ".")).matches.length;
		expect(await reads("worker-link.json").catch(() => 0)).toBe(0);
		expect(await reads("system-link.txt").catch(() => 0)).toBe(0);
		const outcomes = await Promise.allSettled([
			grep(root, path.join(root, "dir-link")),
			grep(root, path.join(root, "file-link.txt")),
			grep(root, path.join(outside, "secret.txt")),
			confinedGlob(root, { pattern: "**/*", path: path.join(root, "dir-link") }),
			confinedGlob(root, { pattern: "**/*", path: outside }),
			confinedDirectoryTree(root, path.join(root, "dir-link"), {}),
			confinedAstGrep(root, { patterns: ["legacyWrap($A, $B)"], path: codeLink, literalPath: true }),
			confinedAstEdit(root, {
				rewrites: { "legacyWrap($A, $B)": "modernWrap($A, $B)" },
				path: codeLink,
				literalPath: true,
				dryRun: false,
			}),
		]);
		const seen = JSON.stringify(
			outcomes.map(outcome => (outcome.status === "fulfilled" ? outcome.value : String(outcome.reason))),
		);
		expect(seen).not.toContain("host-secret");
		expect(seen).not.toContain("hostSecret");
		expect(seen).not.toContain('"secret.t');
		expect(await fs.readFile(path.join(outside, "secret.ts"), "utf8")).toBe("legacyWrap(hostSecret, token)\n");
	});

	it("reads nothing beneath .gjc, even through a link, and never writes there or to bunfig.toml", async () => {
		const { root } = await fixture();
		const control = path.join(root, "pkg", ".gjc");
		await fs.mkdir(control, { recursive: true });
		await fs.writeFile(path.join(control, "state.txt"), "needle control-token\n");
		await fs.writeFile(path.join(control, "rules.ts"), "legacyWrap(x, y)\n");
		await fs.symlink("pkg/.gjc", path.join(root, "control-link"));
		const outcomes = await Promise.allSettled([
			grep(root, root),
			grep(root, control),
			grep(root, path.join(root, "control-link")),
			confinedGlob(root, { pattern: "**/*", path: path.join(root, "control-link"), hidden: true }),
			confinedAstEdit(root, {
				rewrites: { "legacyWrap($A, $B)": "modernWrap($A, $B)" },
				path: path.join(control, "rules.ts"),
				literalPath: true,
				dryRun: false,
			}),
		]);
		const seen = JSON.stringify(outcomes);
		expect(seen).not.toContain("control-token");
		expect(seen).not.toContain("state.txt");
		expect(await fs.readFile(path.join(control, "rules.ts"), "utf8")).toBe("legacyWrap(x, y)\n");
	});

	it("keeps ignore rules above the root in effect without showing anything else there", async () => {
		const { parent, root } = await fixture();
		await fs.mkdir(path.join(parent, ".git", "info"), { recursive: true });
		await fs.writeFile(path.join(parent, ".git", "config"), "host-secret");
		await fs.writeFile(path.join(parent, ".git", "info", "exclude"), "excluded.txt\n");
		await fs.writeFile(path.join(parent, ".gitignore"), "ignored.txt\n");
		for (const name of ["ignored.txt", "excluded.txt", "kept.txt"]) await fs.writeFile(path.join(root, name), "x");
		const found = await confinedGlob(root, { pattern: "*.txt", path: root });
		expect(found.matches.map(match => match.path).sort()).toEqual(["dir/inside.txt", "kept.txt"]);
		// The worker looks those files up by name; the directory itself stays closed.
		const above = await confinedGlob(root, { pattern: "**/*", path: parent, hidden: true, gitignore: false });
		expect(above.matches).toEqual([]);
	});

	it("walks an ordinary directory only from inside the sandbox", async () => {
		const { root } = await fixture();
		const { dev, ino } = await fs.lstat(root, { bigint: true });
		const request = { op: "glob", root, rootId: `${dev}:${ino}`, options: { pattern: "**/*", path: root } };
		const worker = Bun.spawnSync(confineWalkWorkerArgv(), { stdin: Buffer.from(JSON.stringify(request)) });
		expect(worker.stdout.toString()).toContain("started outside the sandbox");
		expect(worker.stdout.toString()).not.toContain("inside.txt");
	});
});
