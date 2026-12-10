//! Tiny table helpers shared by the listing commands: truncate with an
//! ellipsis, short hashes, and separators sized to the rendered table.
//!
//! Tables compute their column widths from the data (see `render_plan`);
//! these helpers keep the truncation rules in one place so a long name or
//! a 64-character SHA-256 cannot blow a table's alignment.

/// Truncate `s` to at most `width` characters, ending in `…` when cut.
/// Widths below 2 degrade to a plain cut so the ellipsis never dominates.
pub(crate) fn truncate(s: &str, width: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= width {
        return s.to_string();
    }
    if width < 2 {
        return chars[..width].iter().collect();
    }
    let mut out: String = chars[..width - 1].iter().collect();
    out.push('…');
    out
}

/// A SHA-256 (or any long hex digest) as shown in tables: the first 12
/// characters. The full hash belongs in `info` output and `--verbose` runs.
pub(crate) fn short_hash(hash: &str) -> &str {
    hash.get(..12).unwrap_or(hash)
}

/// A separator line exactly `width` dashes wide (callers size it to the
/// rendered table instead of a fixed 52/60/64).
pub(crate) fn separator(width: usize) -> String {
    "-".repeat(width)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_keeps_short_strings_and_ellipsizes() {
        assert_eq!(truncate("curl", 24), "curl");
        assert_eq!(truncate("averylongpackagename", 10), "averylong…");
        assert_eq!(truncate("averylongpackagename", 10).chars().count(), 10);
        assert_eq!(truncate("abc", 1), "a");
        assert_eq!(truncate("abc", 0), "");
    }

    #[test]
    fn short_hash_shows_twelve_chars() {
        let hash = "93bcfd9b81dc748793d48396c23a1913278666ee7dc39189e1733c47f89418e0";
        assert_eq!(short_hash(hash), "93bcfd9b81dc");
        assert_eq!(short_hash("abc"), "abc");
        assert_eq!(short_hash(""), "");
    }

    #[test]
    fn separator_is_sized() {
        assert_eq!(separator(4), "----");
        assert_eq!(separator(0), "");
    }
}
