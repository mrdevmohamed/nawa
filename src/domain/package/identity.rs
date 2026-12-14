//! Package identity rules: what a package name or version may look like.
//!
//! This is the single home for these pure predicates. Names and versions
//! become paths — directory names in the local database, undo log and hooks
//! directories, and parts of archive file names
//! (`<name>-<version>-<rel>.nawa.tar.zst`) — so they must not be able to
//! contain path syntax. Adapters and other outer layers depend on these
//! domain rules; the domain itself depends on nothing outside it.

/// True when `name` is a valid package name: at most 128 bytes, starting
/// with an ASCII letter or digit, followed by ASCII letters/digits and
/// `+ _ . -`. Empty and non-ASCII names are rejected, so a valid name is
/// always safe to use as a single path component.
pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    name.len() <= 128
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '_' | '.' | '-'))
}

/// True when `version` is a valid package version: at most 128 bytes,
/// starting with an ASCII letter or digit, followed by ASCII
/// letters/digits and `+ _ . - ~ :` (the `~` and `:` allow pre-release and
/// epoch spellings such as `2.0.0~rc1` and `1:2.3`). Empty and non-ASCII
/// versions are rejected, so a valid version is always safe inside a file
/// name.
pub(crate) fn valid_version(version: &str) -> bool {
    let mut chars = version.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    version.len() <= 128
        && chars
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '_' | '.' | '-' | '~' | ':'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_with_path_syntax_are_rejected() {
        for ok in ["gzip", "libstdc++", "python-mako", "a.b_c-1", "7zip"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "", ".", "..", "../x", "a/b", "/etc", "-rf", ".hidden", "a b", "a\nb", "x\0y", "é",
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(valid_name(&"a".repeat(128)));
        assert!(!valid_name(&"a".repeat(129)));
        assert!(valid_version("1.13") && valid_version("2.0.0~rc1") && valid_version("1:2.3"));
        assert!(!valid_version("../1") && !valid_version("1/2") && !valid_version(""));
        assert!(!valid_version("é1") && !valid_version(&"1".repeat(129)));
    }
}
