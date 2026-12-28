### Added

- On Linux a confined launch is also refused when `LD_LIBRARY_PATH`, `LD_PRELOAD`, or `LD_AUDIT` leads into the session directory or to the current directory, for example through the empty entry after a trailing `:`.
