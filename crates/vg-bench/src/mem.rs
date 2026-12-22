//! Process memory probes. Linux reads `/proc/self/status` (VmHWM = peak resident set, which
//! includes resident pages of memory-mapped files; RssAnon = heap + stacks). Other platforms
//! report `None` ("n/a" in reports): reading them would need FFI (`getrusage`,
//! `GetProcessMemoryInfo`), which this dev-only crate avoids to stay free of `unsafe`.

/// One `kB` field of `/proc/self/status`, in MB.
#[cfg(target_os = "linux")]
fn status_field_mb(key: &str) -> Option<f64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_kb_field(&s, key)
}

/// Parses `Key:   1234 kB` out of a `/proc/*/status` or `/proc/meminfo` text, in MB.
pub fn parse_kb_field(text: &str, key: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with(key))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0)
}

/// Peak resident set size of this process in MB (`VmHWM`), if the platform exposes it.
pub fn peak_rss_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        status_field_mb("VmHWM:")
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Current anonymous resident memory of this process in MB (`RssAnon`), if available.
pub fn rss_anon_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        status_field_mb("RssAnon:")
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Memory the OS could give this process without swapping, in MB (`MemAvailable`), if known.
pub fn available_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/meminfo").ok()?;
        parse_kb_field(&s, "MemAvailable:")
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Total physical memory in MB (`MemTotal`), if known.
pub fn total_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/meminfo").ok()?;
        parse_kb_field(&s, "MemTotal:")
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// CPU model name (`/proc/cpuinfo` on Linux), if known.
pub fn cpu_model() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/cpuinfo").ok()?;
        let line = s.lines().find(|l| l.starts_with("model name"))?;
        Some(line.split_once(':')?.1.trim().to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kb_fields() {
        let s = "Name:\tx\nVmHWM:\t  2048 kB\nRssAnon:\t1024 kB\n";
        assert_eq!(parse_kb_field(s, "VmHWM:"), Some(2.0));
        assert_eq!(parse_kb_field(s, "RssAnon:"), Some(1.0));
        assert_eq!(parse_kb_field(s, "VmRSS:"), None);
    }

    #[test]
    fn probes_work_on_linux() {
        if cfg!(target_os = "linux") {
            assert!(peak_rss_mb().is_some_and(|m| m > 0.0));
            assert!(rss_anon_mb().is_some_and(|m| m > 0.0));
            assert!(available_mb().is_some_and(|m| m > 0.0));
            assert!(total_mb().is_some_and(|m| m > 0.0));
        } else {
            assert!(peak_rss_mb().is_none());
        }
    }
}
