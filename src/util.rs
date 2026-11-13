//! Small shared helpers: aligned buffers, byte-range sets, formatting.

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::ops::{Deref, DerefMut};

/// Heap buffer aligned to 4096 bytes (required for raw / unbuffered disk I/O).
pub struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
    layout: Layout,
}
unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    pub fn new(len: usize) -> Self {
        let layout = Layout::from_size_align(len.max(4096), 4096).expect("layout");
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "out of memory");
        Self { ptr, len, layout }
    }
}
impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr, self.layout) }
    }
}
impl Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}
impl DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

pub fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
pub fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
pub fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

pub fn human(bytes: u64) -> String {
    const U: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 { format!("{bytes} B") } else { format!("{v:.2} {}", U[i]) }
}

pub fn human_duration(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--:--".into();
    }
    let s = secs as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60) } else { format!("{:02}:{:02}", s / 60, s % 60) }
}

/// Turn arbitrary text into a safe file-name fragment.
pub fn sanitize_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches(|c| c == '_' || c == '.').to_string()
}

/// Sorted, non-overlapping set of half-open byte ranges [start, end).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ranges(pub Vec<(u64, u64)>);

impl Ranges {
    pub fn push(&mut self, start: u64, end: u64) {
        if end > start {
            self.0.push((start, end));
        }
    }
    /// Sort and merge ranges closer than `gap` bytes.
    pub fn normalize(&mut self, gap: u64) {
        self.0.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(self.0.len());
        for &(s, e) in &self.0 {
            match out.last_mut() {
                Some(last) if s <= last.1.saturating_add(gap) => last.1 = last.1.max(e),
                _ => out.push((s, e)),
            }
        }
        self.0 = out;
    }
    pub fn total(&self) -> u64 {
        self.0.iter().map(|(s, e)| e - s).sum()
    }
    pub fn overlaps(&self, start: u64, end: u64) -> bool {
        // binary search for first range with end > start
        let i = self.0.partition_point(|&(_, e)| e <= start);
        i < self.0.len() && self.0[i].0 < end
    }
    pub fn clip(&mut self, end: u64) {
        self.0.retain(|&(s, _)| s < end);
        if let Some(l) = self.0.last_mut() {
            l.1 = l.1.min(end);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn free_space_of_temp_dir() {
        let f = super::free_space(&std::env::temp_dir().join("does/not/exist/yet.img")).expect("free space");
        assert!(f > 0);
    }
    use super::*;
    #[test]
    fn ranges_merge() {
        let mut r = Ranges::default();
        r.push(10, 20);
        r.push(0, 5);
        r.push(18, 30);
        r.push(33, 40);
        r.normalize(0);
        assert_eq!(r.0, vec![(0, 5), (10, 30), (33, 40)]);
        r.normalize(3);
        assert_eq!(r.0, vec![(0, 5), (10, 40)]);
        assert!(r.overlaps(4, 6));
        assert!(!r.overlaps(5, 10));
        assert_eq!(sanitize_name(" Raspberry Pi OS (bookworm) "), "Raspberry_Pi_OS_bookworm");
    }
}

/// Free bytes available to this user on the volume holding `path` (or its nearest existing parent).
pub fn free_space(path: &std::path::Path) -> Option<u64> {
    let mut p = path.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let w: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut avail = 0u64;
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) };
        (ok != 0).then_some(avail)
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
    }
}
