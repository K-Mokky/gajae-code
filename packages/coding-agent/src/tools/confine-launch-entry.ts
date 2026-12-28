#!/usr/bin/env bun

import { runConfineLaunch } from "./confine-launch";

// The first argument is the one every source helper gets (see `helperArgv`).
runConfineLaunch(process.argv.slice(3));
