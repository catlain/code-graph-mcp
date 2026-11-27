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
/// `d:\a\b\` and `D:/a/b` land on the same text. The Windows verbatim
/// prefix handling is [`normalize_verbatim`] so the rest of the code (and
/// `GET /health` output) sees a plain path.
fn canonicalize_root(path: &std::path::Path) -> Result<PathBuf, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| format!("cannot canonicalize `root` {}: {e}", path.display()))?;
    Ok(PathBuf::from(normalize_verbatim(&canonical.to_string_lossy())))
}

/// Pure string step over the canonical text `std::fs::canonicalize` produced
/// (D4 / A4): unwind the verbatim prefix and apply the trailing-separator
/// rule. No filesystem access — unit-testable as-is.
///
/// A network root keeps the `\\server\share` spelling the query arrived in:
/// canonicalize spells it `\\?\UNC\server\share`, and a plain verbatim strip
/// would corrupt the root key to `UNC\...`, so the `UNC\` part is unwound
/// back to the leading double separator. A local drive keeps the existing
/// plain-path strip (`\\?\C:\proj` → `C:\proj`). The trailing-separator trim
/// afterwards is defensive: canonicalize normally leaves none, and a drive
/// root (`X:\`) keeps its only legal spelling.
fn normalize_verbatim(text: &str) -> String {
    let unwound = match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).to_string(),
    };
    if unwound.len() <= 3 && unwound.ends_with('\\') {
        unwound
    } else {
        unwound.trim_end_matches(['/', '\\']).to_string()
    }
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

    /// D4: canonicalize spells a network root `\\?\UNC\server\share\proj`;
    /// the root key must come back in the plain `\\server\share` form the
    /// query arrived in — verbatim prefix unwound, not stripped (a plain
    /// strip corrupts the key to `UNC\...`). Pure string step: the input is
    /// the text `std::fs::canonicalize` produces for a live share, no
    /// filesystem access here.
    #[test]
    fn unc_root_unwinds_to_plain_share_form() {
        let out = normalize_verbatim(r"\\?\UNC\server\share\proj");
        assert_eq!(out, r"\\server\share\proj", "UNC root key must keep the leading `\\\\`");
    }

    /// D4: a trailing separator on a UNC root is trimmed like on a local
    /// drive; the share prefix itself survives.
    #[test]
    fn unc_root_trailing_separator_is_trimmed() {
        let out = normalize_verbatim(r"\\?\UNC\server\share\proj\");
        assert_eq!(out, r"\\server\share\proj");
    }

    /// D4: the filesystem's true letter case of the share path is kept —
    /// unwinding only touches the verbatim prefix, never the text after it.
    #[test]
    fn unc_share_letter_case_is_preserved() {
        let out = normalize_verbatim(r"\\?\UNC\Srv\Share");
        assert_eq!(out, r"\\Srv\Share");
    }

    /// D4 baseline: a VerbatimDisk path keeps the existing plain-path strip.
    #[test]
    fn verbatim_disk_prefix_is_stripped() {
        let out = normalize_verbatim(r"\\?\C:\proj");
        assert_eq!(out, r"C:\proj");
    }

    /// D4 baseline: a verbatim drive root keeps its trailing separator
    /// (the only legal way to spell `X:\`).
    #[test]
    fn verbatim_drive_root_keeps_trailing_separator() {
        let out = normalize_verbatim(r"\\?\C:\");
        assert_eq!(out, r"C:\");
    }

    /// Text without a verbatim prefix (already plain) passes through
    /// unchanged — the unwrap_or branch.
    #[test]
    fn plain_text_is_a_fixed_point() {
        let out = normalize_verbatim(r"C:\proj");
        assert_eq!(out, r"C:\proj");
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
