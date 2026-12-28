//! The names a confined program may not touch.

/// How a path beneath a shared directory is protected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
	None,
	/// `bunfig.toml`: readable, but never created, changed, or replaced.
	BunConfig,
	/// `.gjc`, or anything beneath it: neither readable nor writable.
	Control,
}

/// Compare `name` with a protected ASCII name the way a volume that folds names
/// would: ASCII letters without case, and other characters skipped. A skipped
/// character stands for one the volume ignores (a zero-width joiner) or folds
/// to a letter; `spelling` lists the protected name with such letters left out.
fn folds_to(name: &[u8], spelling: &[u8]) -> bool {
	let mut rest = spelling;
	for byte in name.iter().filter(|byte| byte.is_ascii()) {
		match rest.split_first() {
			Some((expected, tail)) if byte.eq_ignore_ascii_case(expected) => rest = tail,
			_ => return false,
		}
	}
	rest.is_empty()
}

/// Whether `name` may be the short name that a Windows volume gives a file
/// besides its own: the start of the name without its dots, `~`, a number, and
/// the start of the extension, such as `BUNFIG~1.TOM` or `BU3F2A~1.TOM`.
fn is_short_name(name: &[u8], start: &[u8], extension: &[u8]) -> bool {
	let Some(tilde) = name.iter().position(|byte| *byte == b'~') else {
		return false;
	};
	let (stem, rest) = (&name[..tilde], &name[tilde + 1..]);
	let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
	digits > 0
		&& stem.len() >= start.len()
		&& stem[..start.len()].eq_ignore_ascii_case(start)
		&& rest[digits..].eq_ignore_ascii_case(extension)
}

/// The protection of one path component.
pub fn component(name: &[u8]) -> Protection {
	// Windows volumes ignore dots and spaces at the end of a name.
	let end = name
		.iter()
		.rposition(|byte| !matches!(byte, b'.' | b' '))
		.map_or(0, |at| at + 1);
	let name = &name[..end];
	if folds_to(name, b".gjc") || is_short_name(name, b"gj", b"") {
		return Protection::Control;
	}
	// `bunf\u{131}g.toml` (dotless i) and `bun\u{FB01}g.toml` (the `fi` ligature)
	// fold to the same name, so they are refused with the letters missing. A plain
	// ASCII `bung.toml` is another file.
	let folded = !name.is_ascii() && (folds_to(name, b"bunfg.toml") || folds_to(name, b"bung.toml"));
	if folds_to(name, b"bunfig.toml") || folded || is_short_name(name, b"bu", b".tom") {
		return Protection::BunConfig;
	}
	Protection::None
}

/// What `path` has after `directory`, when it is that directory or beneath it.
pub fn beneath<'a>(directory: &[u8], path: &'a [u8]) -> Option<&'a [u8]> {
	let rest = path.strip_prefix(directory)?;
	(rest.is_empty() || rest[0] == b'/').then_some(rest)
}

/// The protection of an absolute path, given the shared directories. A path
/// outside them is read-only system content and has none.
pub fn path<'a>(shared: impl Iterator<Item = &'a [u8]>, path: &[u8]) -> Protection {
	let mut protection = Protection::None;
	for directory in shared {
		let Some(rest) = beneath(directory, path) else {
			continue;
		};
		for name in rest
			.split(|byte| *byte == b'/')
			.filter(|name| !name.is_empty())
		{
			match component(name) {
				Protection::Control => return Protection::Control,
				Protection::BunConfig => protection = Protection::BunConfig,
				Protection::None => {},
			}
		}
	}
	protection
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn folds_the_names_a_volume_would() {
		for name in [
			".gjc",
			".GJC",
			".gJc",
			".g\u{200c}jc",
			".gjc\u{feff}",
			".gjc.",
			".GJC. .",
			"GJC~1",
			"GJ12AB~2",
		] {
			assert_eq!(component(name.as_bytes()), Protection::Control, "{name:?}");
		}
		for name in [
			"bunfig.toml",
			"BunFig.TOML",
			"bunf\u{131}g.toml",
			"bun\u{fb01}g.toml",
			"bunfig.toml.",
			"bunfig.toml ",
			"BUNFIG~1.TOM",
			"BU3F2A~1.TOM",
		] {
			assert_eq!(component(name.as_bytes()), Protection::BunConfig, "{name:?}");
		}
		for name in [
			"gjc",
			".gjcx",
			".gj",
			"gjc~",
			"gj~1.c",
			"bung.toml",
			"bunfg.toml",
			"bunfig.tom",
			"xbunfig.toml",
			"bu~1",
			"",
		] {
			assert_eq!(component(name.as_bytes()), Protection::None, "{name:?}");
		}
	}

	#[test]
	fn protects_only_beneath_a_shared_directory() {
		let shared = [b"/home/u/p".as_slice(), b"/tmp/c/home".as_slice()];
		let check = |value: &str| path(shared.iter().copied(), value.as_bytes());
		assert_eq!(check("/home/u/p/.gjc"), Protection::Control);
		assert_eq!(check("/home/u/p/a/.gjc/state/bunfig.toml"), Protection::Control);
		assert_eq!(check("/home/u/p/bunfig.toml/.GJC"), Protection::Control);
		assert_eq!(check("/home/u/p/a/bunfig.toml"), Protection::BunConfig);
		assert_eq!(check("/tmp/c/home/.gjc"), Protection::Control);
		assert_eq!(check("/home/u/p/src/main.ts"), Protection::None);
		assert_eq!(check("/home/u/.gjc/natives/a.node"), Protection::None);
		assert_eq!(check("/home/u/pq/.gjc"), Protection::None);
	}
}
