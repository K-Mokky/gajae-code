/** argv[1] of a compiled gjc binary started as the Linux sandbox launcher. */
export const CONFINE_LAUNCH_ARG = "--internal-confine-launch";

/** What the launcher writes before its reason for running nothing. */
export const CONFINE_LAUNCH_FAILURE_PREFIX = "gjc: the confined command was not run: ";
