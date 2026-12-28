import { type ConfinedLaunchOptions, confinedLaunch } from "@gajae-code/natives";
import { CONFINE_LAUNCH_FAILURE_PREFIX } from "./confine-launch-protocol";

/** Exit code of a launch that ran nothing. */
export const CONFINE_LAUNCH_FAILED = 125;

/**
 * The Linux sandbox launcher: `argv` is the sandbox as JSON, then the program and its
 * arguments. Runs the program in place of this process, as `sandbox-exec` does on macOS:
 * same standard streams, same exit code or signal. When any part of the sandbox cannot be
 * set up it runs nothing and says why.
 */
export function runConfineLaunch(argv: readonly string[]): never {
	const [sandbox, ...program] = argv;
	try {
		const options = JSON.parse(sandbox ?? "") as Omit<ConfinedLaunchOptions, "argv">;
		process.exit(confinedLaunch({ ...options, argv: program }));
	} catch (error) {
		const reason = error instanceof Error ? error.message : String(error);
		process.stderr.write(`${CONFINE_LAUNCH_FAILURE_PREFIX}${reason}\n`);
		process.exit(CONFINE_LAUNCH_FAILED);
	}
}
