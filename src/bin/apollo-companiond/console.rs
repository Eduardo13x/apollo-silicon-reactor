//! macOS 13+ *eligibility* of the current primary GUI console session.
//!
//! This only compares kernel/OS session metadata. It never reads screen
//! contents, apps, windows or personal behavior. It is NOT a screen unlock,
//! physical user presence, signed-app, or permission-granting mechanism.

use std::ffi::{c_char, c_void};
use std::ptr;

const UTF8_ENCODING: u32 = 0x0800_0100;
const CF_NUMBER_SINT32: isize = 3;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const c_void);
    fn CFGetTypeID(object: *const c_void) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: *const c_void, number_type: isize, value: *mut c_void) -> u8;
    fn CFDictionaryGetValue(dictionary: *const c_void, key: *const c_void) -> *const c_void;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        string: *const c_char,
        encoding: u32,
    ) -> *const c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
}

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCDynamicStoreCopyConsoleUser(
        store: *const c_void,
        uid: *mut libc::uid_t,
        gid: *mut libc::gid_t,
    ) -> *const c_void;
}

#[link(name = "System", kind = "dylib")]
unsafe extern "C" {
    fn notify_register_check(name: *const c_char, token: *mut libc::c_int) -> u32;
    fn notify_check(token: libc::c_int, changed: *mut libc::c_int) -> u32;
    fn notify_cancel(token: libc::c_int) -> u32;
}

/// Apple publishes both names in CoreGraphics/CGSession.h. `notify_check`
/// coalesces changes (and can report false positives), which is safe here:
/// every observed change conservatively retires volatile grants, with no
/// background callback, timer, thread, subscription to personal content, or
/// persistent session record.
pub(super) struct ConsoleLifecycleMonitor {
    tokens: [libc::c_int; 2],
}

impl ConsoleLifecycleMonitor {
    pub(super) fn new() -> Option<Self> {
        let names = [
            b"com.apple.coregraphics.GUIConsoleSessionChanged\0".as_slice(),
            b"com.apple.coregraphics.GUISessionUserChanged\0".as_slice(),
        ];
        let mut tokens = [-1; 2];
        for (index, name) in names.iter().enumerate() {
            if unsafe { notify_register_check(name.as_ptr().cast(), &mut tokens[index]) } != 0 {
                for token in tokens.iter().take(index) {
                    unsafe { notify_cancel(*token) };
                }
                return None;
            }
        }
        let monitor = Self { tokens };
        // notify.h documents the first notify_check returns true. Consume
        // that initial state before accepting requests as lifecycle events.
        monitor.poll_changed()?;
        Some(monitor)
    }

    /// None = cannot determine (deny), Some(true) = changed or false positive
    /// (retire), Some(false) = no change observed since previous check.
    pub(super) fn poll_changed(&self) -> Option<bool> {
        let mut changed_any = false;
        for token in self.tokens {
            let mut changed = 0;
            if unsafe { notify_check(token, &mut changed) } != 0 {
                return None;
            }
            changed_any |= changed != 0;
        }
        Some(changed_any)
    }
}

impl Drop for ConsoleLifecycleMonitor {
    fn drop(&mut self) {
        for token in self.tokens {
            unsafe { notify_cancel(token) };
        }
    }
}

/// The caller owns the result of a CF Create/Copy call. Get values are BORROWED
/// and must not be wrapped in this type or released independently.
struct CfOwned(*const c_void);

impl CfOwned {
    fn new(pointer: *const c_void) -> Option<Self> {
        (!pointer.is_null()).then_some(Self(pointer))
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

fn value_for_key(dictionary: *const c_void, key: &'static [u8]) -> Option<*const c_void> {
    debug_assert_eq!(key.last(), Some(&0));
    let cf_key = CfOwned::new(unsafe {
        CFStringCreateWithCString(ptr::null(), key.as_ptr().cast(), UTF8_ENCODING)
    })?;
    let value = unsafe { CFDictionaryGetValue(dictionary, cf_key.0) };
    (!value.is_null()).then_some(value)
}

fn typed_bool(dictionary: *const c_void, key: &'static [u8]) -> Option<bool> {
    let value = value_for_key(dictionary, key)?;
    if unsafe { CFGetTypeID(value) } != unsafe { CFBooleanGetTypeID() } {
        return None;
    }
    Some(unsafe { CFBooleanGetValue(value) != 0 })
}

fn typed_session_uid(dictionary: *const c_void) -> Option<u32> {
    let value = value_for_key(dictionary, b"kCGSSessionUserIDKey\0")?;
    if unsafe { CFGetTypeID(value) } != unsafe { CFNumberGetTypeID() } {
        return None;
    }
    let mut uid: i32 = -1;
    let valid = unsafe { CFNumberGetValue(value, CF_NUMBER_SINT32, (&mut uid as *mut i32).cast()) };
    (valid != 0 && uid > 0).then_some(uid as u32)
}

/// Conservative, pure check. No user supplied name/UID is an authority source;
/// the production caller obtains all fields from documented macOS APIs.
pub(super) fn eligible_console_state(
    own_euid: u32,
    primary_console_uid: Option<u32>,
    quartz_session: Option<(u32, bool, bool)>,
) -> bool {
    matches!(
        (primary_console_uid, quartz_session),
        (Some(primary), Some((session, true, true)))
            if own_euid > 0 && primary == own_euid && session == own_euid
    )
}

/// Check only on admitted broker connections, never in the hot Core/daemon.
/// A screen can be locked while these values remain true; that case is NOT
/// accepted as proof of presence for any destructive action.
pub(super) fn current_primary_console_eligible() -> bool {
    let own = unsafe { libc::geteuid() };
    if own == 0 {
        return false;
    }
    let mut primary_uid = libc::uid_t::MAX;
    let mut primary_gid = libc::gid_t::MAX;
    let Some(_console_name) = CfOwned::new(unsafe {
        SCDynamicStoreCopyConsoleUser(ptr::null(), &mut primary_uid, &mut primary_gid)
    }) else {
        return false;
    };
    if primary_uid != own {
        return false;
    }
    let Some(session) = CfOwned::new(unsafe { CGSessionCopyCurrentDictionary() }) else {
        return false;
    };
    let session_uid = typed_session_uid(session.0);
    let on_console = typed_bool(session.0, b"kCGSSessionOnConsoleKey\0");
    // Unlike UserID and OnConsole, Apple's SDK spells this one
    // `kCGSessionLoginDoneKey` (no extra S after CG).
    let login_done = typed_bool(session.0, b"kCGSessionLoginDoneKey\0");
    eligible_console_state(
        own,
        Some(primary_uid),
        match (session_uid, on_console, login_done) {
            (Some(uid), Some(on), Some(login)) => Some((uid, on, login)),
            _ => None,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l01_l02_fail_closed_for_missing_primary_switched_out_or_incomplete_login() {
        assert!(eligible_console_state(
            501,
            Some(501),
            Some((501, true, true))
        ));
        for (uid, primary, session) in [
            (0, Some(0), Some((0, true, true))),
            (501, None, Some((501, true, true))),
            (501, Some(0), Some((501, true, true))),
            (501, Some(502), Some((501, true, true))),
            (501, Some(501), None),
            (501, Some(501), Some((502, true, true))),
            (501, Some(501), Some((501, false, true))),
            (501, Some(501), Some((501, true, false))),
        ] {
            assert!(!eligible_console_state(uid, primary, session));
        }
    }

    /// Explicit interactive-only diagnostic: headless CI should not have to
    /// pretend a primary Quartz session is available. No UID/name is logged.
    #[test]
    #[ignore = "requires interactive macOS primary GUI console"]
    fn l00_real_console_and_notifications_are_eligible_when_interactive() {
        assert!(
            current_primary_console_eligible(),
            "native Quartz/console eligibility rejected"
        );
        let monitor = ConsoleLifecycleMonitor::new().expect("GUI notification registration denied");
        assert_eq!(
            monitor.poll_changed(),
            Some(false),
            "new monitor did not drain initial notification"
        );
    }
}
