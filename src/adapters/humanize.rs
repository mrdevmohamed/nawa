//! Small human-readable formatters that are not presentation: pure
//! functions over numbers, used by build/fetch/install reporting as well
//! as the command layer. (The date/duration formatters stay in
//! `presentation::humanize`, whose only callers are commands.)

/// Byte count in human units.
pub(crate) fn format_size(bytes: u64) -> String {
    const K: f64 = 1024.0;
    let b = bytes as f64;
    if bytes >= 1 << 30 {
        format!("{:.1} GiB", b / (K * K * K))
    } else if bytes >= 1 << 20 {
        format!("{:.1} MiB", b / (K * K))
    } else if bytes >= 1 << 10 {
        format!("{:.1} KiB", b / K)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_formatting() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(2048), "2.0 KiB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }
}
