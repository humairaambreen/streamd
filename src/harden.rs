//! Process hardening for the keys that live in memory while something is unlocked.
//!
//! * No core dumps, so a crash can't write the keys to a file.
//! * On macOS release builds the process refuses debugger attach (set `STREAMD_ALLOW_DEBUG=1` to
//!   debug a release build).
//! * Key bytes are pinned in RAM (best effort) so the OS doesn't write them to swap.

pub fn init() {
    #[cfg(unix)]
    unsafe {
        let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        libc::setrlimit(libc::RLIMIT_CORE, &none);
    }
    #[cfg(all(target_os = "macos", not(debug_assertions)))]
    if std::env::var_os("STREAMD_ALLOW_DEBUG").is_none() {
        const PT_DENY_ATTACH: libc::c_int = 31;
        unsafe {
            libc::ptrace(PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0);
        }
    }
}

/// Keeps `len` bytes at `ptr` out of swap. Best effort: failure changes nothing else.
pub fn pin(ptr: *const u8, len: usize) {
    #[cfg(unix)]
    unsafe {
        libc::mlock(ptr.cast(), len);
    }
    #[cfg(not(unix))]
    let _ = (ptr, len);
}

pub fn unpin(ptr: *const u8, len: usize) {
    #[cfg(unix)]
    unsafe {
        libc::munlock(ptr.cast(), len);
    }
    #[cfg(not(unix))]
    let _ = (ptr, len);
}
