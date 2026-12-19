//! What the OS says about this process: resident memory and CPU time, for
//! `GET /api/info`. Linux only (`/proc/self`); elsewhere, and on any read or
//! parse failure, the answer is `None`, never an error.

/// Resident set size in bytes, from the contents of `/proc/self/statm`
/// (`size resident shared …`, all in pages).
pub fn parse_statm(statm: &str, page_size: u64) -> Option<u64> {
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    pages.checked_mul(page_size)
}

/// User plus system CPU seconds from the contents of `/proc/self/stat`,
/// given the clock ticks per second. The command name (field 2) is in
/// parentheses and may itself hold spaces or parentheses, so fields are
/// counted from the last `)`: `state` is the first after it, `utime` and
/// `stime` the 12th and 13th.
pub fn parse_stat_cpu(stat: &str, ticks_per_s: u64) -> Option<f64> {
    if ticks_per_s == 0 {
        return None;
    }
    let after = &stat[stat.rfind(')')? + 1..];
    let mut fields = after.split_whitespace().skip(11);
    let utime: u64 = fields.next()?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some((utime + stime) as f64 / ticks_per_s as f64)
}

/// Resident memory of this process, if the OS tells.
#[cfg(target_os = "linux")]
pub fn rss_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    parse_statm(&statm, rustix::param::page_size() as u64)
}

#[cfg(not(target_os = "linux"))]
pub fn rss_bytes() -> Option<u64> {
    None
}

/// CPU seconds (user + system) this process has used, if the OS tells.
#[cfg(target_os = "linux")]
pub fn cpu_seconds() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    parse_stat_cpu(&stat, rustix::param::clock_ticks_per_second())
}

#[cfg(not(target_os = "linux"))]
pub fn cpu_seconds() -> Option<f64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statm_is_resident_pages_times_page_size() {
        assert_eq!(
            parse_statm("52341 1234 987 12 0 4000 0\n", 4096),
            Some(1234 * 4096)
        );
        assert_eq!(parse_statm("1", 4096), None);
        assert_eq!(parse_statm("1 x 3", 4096), None);
        assert_eq!(parse_statm("", 4096), None);
        assert_eq!(parse_statm("1 18446744073709551615", 4096), None);
    }

    #[test]
    fn stat_cpu_counts_from_the_last_paren() {
        // utime 1500, stime 250 at 100 ticks/s: 17.5 s. The name has spaces
        // and a ")" in it.
        let stat = "4242 (wii (mr) x) S 1 4242 4242 0 -1 4194560 100 0 0 0 1500 250 0 0 20 0 9 0 12345 1000 300 18446744073709551615";
        assert_eq!(parse_stat_cpu(stat, 100), Some(17.5));
        assert_eq!(parse_stat_cpu(stat, 0), None);
        assert_eq!(parse_stat_cpu("4242 (x) S 1 2", 100), None);
        assert_eq!(parse_stat_cpu("no parens", 100), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_reports_something() {
        assert!(rss_bytes().is_some_and(|b| b > 0));
        assert!(cpu_seconds().is_some_and(|s| s >= 0.0));
    }
}
