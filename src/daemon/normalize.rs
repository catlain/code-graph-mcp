//! Root path normalization for the daemon transport (2.2).
//!
//! One `?root=` value flows through exactly two stages, both here: percent
//! decoding (the query layer) and path canonicalization (the filesystem
//! layer). The canonicalization answers 2.2's four normalizations at once —
//! separator unification, trailing-slash removal and drive-letter case all
//! fall out of `std::fs::canonicalize` returning the OS's own spelling of
//! the real directory, with the Windows `\\?\` verbatim prefix stripped
//! afterwards (same shape the CLI uses).
//!
//! D16: a missing/empty parameter and a nonexistent directory are rejected
//! BEFORE canonicalization, so the error path touches no index state.

use std::path::PathBuf;

/// Resolve + normalize the `?root=` query parameter (D16 / 2.2).
///
/// The single funnel every daemon request goes through: missing/empty
/// parameter and nonexistent directory are errors, a valid directory comes
/// back in canonical form (see [`canonicalize_root`]).
pub fn normalize_root(query: Option<&str>) -> Result<PathBuf, String> {
    const MISSING: &str = "missing required query parameter `root`";
    let raw = query
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("root=")))
        .ok_or(MISSING)?;
    let decoded = percent_decode(raw)?;
    if decoded.trim().is_empty() {
        return Err("`root` must not be empty".to_string());
    }
    let path = PathBuf::from(&decoded);
    if !path.is_dir() {
        return Err(format!("`root` is not an existing directory: {decoded}"));
    }
    canonicalize_root(&path)
}

/// Canonical spelling of one existing directory (2.2).
///
/// `std::fs::canonicalize` already unifies separators, drops a trailing
/// separator and reports the drive letter in the filesystem's true case —
/// `d:\a\b\` and `D:/a/b` land on the same text. The Windows `\\?\` verbatim
/// prefix is stripped so the rest of the code (and `GET /health` output)
/// sees a plain path. The trailing-separator trim afterwards is defensive:
/// canonicalize normally leaves none, and a drive root (`X:\`) keeps its
/// only legal spelling.
fn canonicalize_root(path: &std::path::Path) -> Result<PathBuf, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| format!("cannot canonicalize `root` {}: {e}", path.display()))?;
    let text = canonical.to_string_lossy();
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
    let normalized = if stripped.len() <= 3 && stripped.ends_with('\\') {
        stripped.to_string()
    } else {
        stripped.trim_end_matches(['/', '\\']).to_string()
    };
    Ok(PathBuf::from(normalized))
}

/// Percent-decode one query value: `%XX` hex escapes and `+` as space
/// (application/x-www-form-urlencoded). Strict — a truncated or invalid
/// escape is an error, not silently-mangled bytes.
pub fn percent_decode(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .ok_or("truncated % escape in `root`")?;
                let hi = (hex[0] as char)
                    .to_digit(16)
                    .ok_or("invalid % escape in `root`")?;
                let lo = (hex[1] as char)
                    .to_digit(16)
                    .ok_or("invalid % escape in `root`")?;
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "decoded `root` is not valid UTF-8".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2.2: `D:/a/b`, `d:\a\b\` and `D:\a\b` must all land on the SAME root.
    /// Built over a real temp directory — canonicalization needs an existing
    /// directory, and the test asserts the three spellings collapse to the
    /// one canonical text (forward slashes, trailing separator and a
    /// lower-cased drive letter all vanish).
    #[test]
    fn spelling_variants_normalize_to_one_root() {
        let tag = format!("cg-norm-{}", std::process::id());
        let dir = std::env::temp_dir().join(&tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp fixture");

        // The canonical text of the fixture, verbatim prefix stripped — this
        // is what all three spellings must normalize to.
        let canonical = canonicalize_root(&dir).expect("canonicalize fixture");
        let expected = canonical.to_string_lossy().into_owned();

        let real = expected.clone();
        let forward = real.replace('\\', "/");
        let mut lower_trailing = real.clone();
        let drive = lower_trailing
            .get(0..1)
            .expect("drive letter")
            .to_lowercase();
        lower_trailing.replace_range(0..1, &drive);
        lower_trailing.push('\\');

        let via_query = |spelling: &str| -> Result<PathBuf, String> {
            normalize_root(Some(&format!("root={spelling}")))
        };

        let a = via_query(&forward).expect("forward-slash spelling");
        let b = via_query(&lower_trailing).expect("lower+trailing spelling");
        let c = via_query(&real).expect("plain spelling");
        assert_eq!(a, canonical, "forward slashes must normalize");
        assert_eq!(
            b, canonical,
            "lower drive letter + trailing `\\` must normalize"
        );
        assert_eq!(c, canonical, "plain spelling must be a fixed point");
        assert_eq!(a.to_string_lossy(), expected);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A drive-root spelling keeps its trailing separator (the only legal
    /// way to spell `X:\`) instead of being trimmed to a bare `X:`.
    #[test]
    fn drive_root_keeps_its_trailing_separator() {
        // `is_dir` guards normalize_root, so this probes canonicalize_root's
        // trim rule through it with the real temp drive root.
        let temp_root = std::env::temp_dir().to_string_lossy().into_owned();
        let drive_root = format!("{}\\", &temp_root[..3]); // e.g. `C:\`
        let normalized = normalize_root(Some(&format!("root={drive_root}")))
            .expect("drive root is an existing directory");
        assert_eq!(
            normalized.to_string_lossy(),
            temp_root[..3].to_string(),
            "drive root must not lose its trailing separator"
        );
    }
}
