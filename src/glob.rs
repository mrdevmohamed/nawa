//! Tiny case-insensitive glob matcher shared by `search --glob` and `revdep`.

/// Case-insensitive glob with `*` (any run) and `?` (any single char),
/// anchored at both ends — `nawa search --glob`.
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    fn rec(p: &[char], t: &[char]) -> bool {
        match (p.first(), t.first()) {
            (None, None) => true,
            (None, Some(_)) => false,
            (Some('*'), _) => rec(&p[1..], t) || (!t.is_empty() && rec(p, &t[1..])),
            (Some('?'), Some(_)) => rec(&p[1..], &t[1..]),
            (Some(&c), Some(&x)) if c == x => rec(&p[1..], &t[1..]),
            _ => false,
        }
    }
    rec(&p, &t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matching() {
        assert!(glob_match("*", "anything"));
        assert!(glob_match("gz*", "gzip"));
        assert!(!glob_match("gz*", "zstd"));
        assert!(!glob_match("z?d", "zstd")); // 4 chars vs 3
        assert!(glob_match("z?d", "zad"));
        assert!(glob_match("*std*", "zstd"));
        assert!(glob_match("GZ*", "gzip"), "case-insensitive");
        assert!(glob_match("zstd", "zstd"));
        assert!(!glob_match("", "zstd"));
        assert!(glob_match("", ""));
    }

    #[test]
    fn consecutive_stars_and_backtracking() {
        assert!(glob_match("**", ""));
        assert!(glob_match("**", "anything"));
        assert!(glob_match("a**b", "ab"));
        assert!(glob_match("a**b", "aXXb"));
        assert!(!glob_match("a**b", "aXX"));
        // the matcher must backtrack: the first * cannot swallow the
        // final b that the pattern still needs
        assert!(glob_match("a*a*a*b", "aaab"));
        assert!(!glob_match("a*a*a*b", "aaa"));
        assert!(glob_match("*a*b*c*", "xaybzc"));
        assert!(!glob_match("*a*b*c*", "xcybz a"));
    }

    #[test]
    fn question_mark_at_the_edges() {
        assert!(!glob_match("?", ""));
        assert!(glob_match("?", "a"));
        assert!(!glob_match("?", "ab"));
        assert!(!glob_match("?a", "a"));
        assert!(glob_match("?a", "ba"));
        assert!(glob_match("a?", "ab"));
        assert!(!glob_match("a?", "a"));
        assert!(glob_match("??", "ab"));
        // ?*? needs at least two characters even though * matches empty
        assert!(!glob_match("?*?", "a"));
        assert!(glob_match("?*?", "ab"));
        assert!(glob_match("?*?", "abc"));
    }

    #[test]
    fn unicode_counts_characters_not_bytes() {
        assert!(glob_match("?", "é"));
        assert!(!glob_match("??", "é"));
        assert!(glob_match("Ä*", "äpfel"), "unicode case-insensitive");
        assert!(glob_match("مرح?ا", "مرحبا"));
        assert!(!glob_match("مرح?ا", "مرحباا"));
        assert!(glob_match("*", "مرحبا"));
    }

    #[test]
    fn other_metacharacters_are_literal_and_match_is_anchored() {
        assert!(!glob_match("a.c", "abc"), "dot is not a wildcard");
        assert!(glob_match("a.c", "a.c"));
        assert!(glob_match("[a]", "[a]"));
        assert!(!glob_match("[a]", "a"));
        assert!(glob_match("a\\b", "a\\b"));
        assert!(!glob_match("a\\b", "ab"));
        assert!(!glob_match("std", "zstd"), "anchored at the start");
        assert!(!glob_match("zstd", "zstdx"), "anchored at the end");
    }
}
