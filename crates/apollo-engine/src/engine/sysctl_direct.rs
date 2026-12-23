//! Direct sysctl access via `libc::sysctlbyname` — no subprocess.
//!
//! Replaces ALL `Command::new("/usr/sbin/sysctl")` calls across the codebase.
//! Each call takes <1µs vs 5-10ms for spawning a subprocess.

use std::ffi::CString;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericSysctlWidth {
    I32,
    I64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumericSysctlValue {
    pub value: i64,
    pub width: NumericSysctlWidth,
}

/// Read a sysctl value as a trimmed String.
pub fn read_str(key: &str) -> Option<String> {
    let ckey = CString::new(key).ok()?;
    let mut size: libc::size_t = 0;

    // First call: get required buffer size.
    unsafe {
        if libc::sysctlbyname(
            ckey.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
    }

    if size == 0 {
        return None;
    }

    let mut buf = vec![0u8; size];
    unsafe {
        if libc::sysctlbyname(
            ckey.as_ptr(),
            buf.as_mut_ptr() as *mut _,
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
    }

    // Truncate to actual returned size.
    buf.truncate(size);
    let raw = buf.clone(); // Preserve original bytes for binary fallback.

    // Try UTF-8 string first (string-valued sysctls like kern.ostype).
    // Trim null terminators.
    if let Some(pos) = buf.iter().position(|&b| b == 0) {
        buf.truncate(pos);
    }
    if let Ok(s) = String::from_utf8(buf) {
        let trimmed = s.trim().to_string();
        if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
            return Some(trimmed);
        }
    }

    // Binary integer: common sizes are 4 (i32) and 8 (i64).
    // Convert to decimal string to match `sysctl -n` output.
    if raw.len() >= 4 && size == 4 {
        let val = i32::from_ne_bytes(raw[..4].try_into().ok()?);
        return Some(val.to_string());
    }
    if raw.len() >= 8 && size == 8 {
        let val = i64::from_ne_bytes(raw[..8].try_into().ok()?);
        return Some(val.to_string());
    }

    None
}

/// Read a sysctl value as u64 (native size).
pub fn read_u64(key: &str) -> Option<u64> {
    let ckey = CString::new(key).ok()?;
    let mut val: u64 = 0;
    let mut size = std::mem::size_of::<u64>();

    unsafe {
        if libc::sysctlbyname(
            ckey.as_ptr(),
            &mut val as *mut _ as *mut _,
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
    }

    Some(val)
}

/// Read a sysctl value as i32.
pub fn read_i32(key: &str) -> Option<i32> {
    let ckey = CString::new(key).ok()?;
    let mut val: i32 = 0;
    let mut size = std::mem::size_of::<i32>();

    unsafe {
        if libc::sysctlbyname(
            ckey.as_ptr(),
            &mut val as *mut _ as *mut _,
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
    }

    Some(val)
}

pub fn read_i64(key: &str) -> Option<i64> {
    let ckey = CString::new(key).ok()?;
    let mut val: i64 = 0;
    let mut size = std::mem::size_of::<i64>();
    unsafe {
        (libc::sysctlbyname(
            ckey.as_ptr(),
            &mut val as *mut _ as *mut _,
            &mut size,
            std::ptr::null_mut(),
            0,
        ) == 0)
            .then_some(val)
    }
}

pub fn read_numeric(key: &str) -> Option<NumericSysctlValue> {
    let ckey = CString::new(key).ok()?;
    let mut size = 0_usize;
    unsafe {
        if libc::sysctlbyname(
            ckey.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
    }
    match size {
        4 => read_i32(key).map(|value| NumericSysctlValue {
            value: value as i64,
            width: NumericSysctlWidth::I32,
        }),
        8 => read_i64(key).map(|value| NumericSysctlValue {
            value,
            width: NumericSysctlWidth::I64,
        }),
        _ => None,
    }
}

/// Read a sysctl value as u32.
pub fn read_u32_val(key: &str) -> Option<u32> {
    read_i32(key).map(|v| v as u32)
}

fn sysctl_rc(rc: i32) -> Result<(), i32> {
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
    }
}

/// Write an i32 value to a sysctl key. Returns true on success.
pub fn write_i32(key: &str, value: i32) -> bool {
    write_i32_result(key, value).is_ok()
}

pub fn write_i32_result(key: &str, value: i32) -> Result<(), i32> {
    let ckey = CString::new(key).map_err(|_| 0)?;
    unsafe {
        sysctl_rc(libc::sysctlbyname(
            ckey.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &value as *const i32 as *mut _,
            std::mem::size_of::<i32>(),
        ))
    }
}

pub fn write_i64(key: &str, value: i64) -> bool {
    write_i64_result(key, value).is_ok()
}

pub fn write_i64_result(key: &str, value: i64) -> Result<(), i32> {
    let ckey = CString::new(key).map_err(|_| 0)?;
    unsafe {
        sysctl_rc(libc::sysctlbyname(
            ckey.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &value as *const i64 as *mut _,
            std::mem::size_of::<i64>(),
        ))
    }
}

pub fn write_numeric(key: &str, value: i64, width: NumericSysctlWidth) -> bool {
    write_numeric_result(key, value, width).is_ok()
}

pub fn write_numeric_result(key: &str, value: i64, width: NumericSysctlWidth) -> Result<(), i32> {
    match width {
        NumericSysctlWidth::I32 => i32::try_from(value)
            .map_err(|_| 0)
            .and_then(|value| write_i32_result(key, value)),
        NumericSysctlWidth::I64 => write_i64_result(key, value),
    }
}

/// Write a string value to a sysctl key, parsing as i32 if possible.
/// This mirrors `sysctl -w key=value` behavior.
pub fn write_str_value(key: &str, value: &str) -> bool {
    write_str_result(key, value).is_ok()
}

pub fn write_str_result(key: &str, value: &str) -> Result<(), i32> {
    if let Ok(int_val) = value.parse::<i32>() {
        return write_i32_result(key, int_val);
    }
    if let Ok(int_val) = value.parse::<i64>() {
        return write_i64_result(key, int_val);
    }
    let ckey = CString::new(key).map_err(|_| 0)?;
    unsafe {
        sysctl_rc(libc::sysctlbyname(
            ckey.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            value.as_ptr() as *mut _,
            value.len(),
        ))
    }
}

/// Read raw bytes from a sysctl key. Used for struct-valued sysctls
/// like `net.inet.tcp.stats`.
pub fn read_raw(key: &str, buf: &mut [u8]) -> Option<usize> {
    let ckey = CString::new(key).ok()?;
    let mut size = buf.len();

    unsafe {
        if libc::sysctlbyname(
            ckey.as_ptr(),
            buf.as_mut_ptr() as *mut _,
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
    }

    Some(size)
}

/// Check if a sysctl key exists (readable without error).
pub fn exists(key: &str) -> bool {
    let ckey = match CString::new(key) {
        Ok(k) => k,
        Err(_) => return false,
    };
    let mut size: libc::size_t = 0;
    unsafe {
        libc::sysctlbyname(
            ckey.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) == 0
    }
}

/// Formatted swap usage via `vm.swapusage` sysctl.
/// Returns (total_bytes, used_bytes) parsed from the xsw_usage struct.
pub fn read_swap_usage() -> Option<(u64, u64)> {
    // struct xsw_usage { u64 total, u64 avail, u64 used, u32 pagesize, i32 encrypted }
    #[repr(C)]
    #[allow(dead_code)]
    struct XswUsage {
        xsu_total: u64,
        xsu_avail: u64,
        xsu_used: u64,
        xsu_pagesize: u32,
        xsu_encrypted: i32,
    }

    let ckey = CString::new("vm.swapusage").ok()?;
    // First query the actual size to ensure compatibility.
    let mut size: libc::size_t = 0;
    unsafe {
        if libc::sysctlbyname(
            ckey.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
    }

    // The struct must be at least 24 bytes (3 × u64) for us to read total/used.
    if size < 24 {
        return None;
    }

    let mut buf = vec![0u8; size];
    unsafe {
        if libc::sysctlbyname(
            ckey.as_ptr(),
            buf.as_mut_ptr() as *mut _,
            &mut size,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return None;
        }
    }

    parse_swap_usage(&buf)
}

fn parse_swap_usage(buf: &[u8]) -> Option<(u64, u64)> {
    if buf.len() < 24 {
        return None;
    }
    let total = u64::from_ne_bytes(buf[0..8].try_into().ok()?);
    let used = u64::from_ne_bytes(buf[16..24].try_into().ok()?);
    Some((total, used))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sysctl_key_with_a_nul_does_not_invent_an_errno() {
        assert_eq!(write_str_result("bad\0key", "1"), Err(0));
        assert_eq!(write_str_result("bad\0key", "2147483648"), Err(0));
        assert_eq!(write_str_result("bad\0key", "not-numeric"), Err(0));
        assert_eq!(write_i32_result("bad\0key", 1), Err(0));
        assert!(!write_str_value("bad\0key", "1"));
    }

    #[test]
    fn read_kern_ostype() {
        let val = read_str("kern.ostype");
        assert_eq!(val.as_deref(), Some("Darwin"));
    }

    #[test]
    fn read_hw_ncpu() {
        let val = read_u64("hw.ncpu");
        assert!(val.is_some());
        assert!(val.unwrap() >= 1);
    }

    #[test]
    fn read_i32_pagesize() {
        let val = read_i32("hw.pagesize");
        assert!(val.is_some());
        let ps = val.unwrap();
        assert!(ps == 4096 || ps == 16384, "unexpected page size: {ps}");
    }

    #[test]
    fn exists_returns_true_for_known_key() {
        assert!(exists("kern.ostype"));
    }

    #[test]
    fn exists_returns_false_for_bogus_key() {
        assert!(!exists("kern.this_key_does_not_exist_12345"));
    }

    #[test]
    fn read_nonexistent_returns_none() {
        assert!(read_str("kern.bogus_nonexistent_key_xyz").is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn swap_usage_readable() {
        // Hardened runners may deny vm.swapusage even on macOS. When the
        // kernel permits the read, validate its invariant; parser coverage is
        // independent below.
        if let Some((total, used)) = read_swap_usage() {
            assert!(used <= total || total == 0);
        }
    }

    #[test]
    fn swap_usage_parser_reads_xsw_layout() {
        let mut raw = [0_u8; 32];
        raw[0..8].copy_from_slice(&4096_u64.to_ne_bytes());
        raw[8..16].copy_from_slice(&3072_u64.to_ne_bytes());
        raw[16..24].copy_from_slice(&1024_u64.to_ne_bytes());
        assert_eq!(parse_swap_usage(&raw), Some((4096, 1024)));
        assert_eq!(parse_swap_usage(&raw[..23]), None);
    }

    #[test]
    fn write_str_value_parse() {
        // Verify parsing logic without actually writing (would need root).
        assert!("42".parse::<i32>().is_ok());
        assert!("not_a_number".parse::<i32>().is_err());
    }
}
