//! macOS 13+ signed running-client verification, bound to LOCAL_PEERTOKEN.
//! A valid ad-hoc code signature alone is NOT a trusted Developer ID client.

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;

#[derive(Clone, Copy)]
pub(super) struct PinnedDeveloperId {
    pub(super) team_id: &'static str,
    pub(super) bundle_id: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SignatureResult {
    Trusted,
    GuestUnavailable,
    InvalidRequirement,
    RequirementRejected,
    IdentityMismatch,
}

/// Reject all release pins that could inject code requirement syntax.
pub(super) fn developer_id_requirement(pin: PinnedDeveloperId) -> Option<String> {
    if pin.team_id.len() != 10
        || !pin
            .team_id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        || !(4..=255).contains(&pin.bundle_id.len())
        || !pin.bundle_id.contains('.')
        || pin.bundle_id.starts_with('.')
        || pin.bundle_id.ends_with('.')
        || pin.bundle_id.contains("..")
        || !pin
            .bundle_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return None;
    }
    Some(format!(
        "identifier \"{}\" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"{}\"",
        pin.bundle_id, pin.team_id,
    ))
}

// The static callbacks are defined by CoreFoundation; the layout matches
// CFDictionary.h (six pointer-sized key fields; five value fields on Darwin).
#[repr(C)]
struct DictionaryKeyCallbacks([usize; 6]);
#[repr(C)]
struct DictionaryValueCallbacks([usize; 5]);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: DictionaryKeyCallbacks;
    static kCFTypeDictionaryValueCallBacks: DictionaryValueCallbacks;
    fn CFDataCreate(allocator: *const c_void, bytes: *const u8, length: isize) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_callbacks: *const DictionaryKeyCallbacks,
        value_callbacks: *const DictionaryValueCallbacks,
    ) -> *const c_void;
    fn CFDictionaryGetValue(dictionary: *const c_void, key: *const c_void) -> *const c_void;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        string: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFStringGetCString(
        string: *const c_void,
        buffer: *mut c_char,
        size: isize,
        encoding: u32,
    ) -> u8;
    fn CFStringGetTypeID() -> usize;
    fn CFGetTypeID(object: *const c_void) -> usize;
    fn CFRelease(object: *const c_void);
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributeAudit: *const c_void;
    static kSecCodeInfoTeamIdentifier: *const c_void;
    static kSecCodeInfoIdentifier: *const c_void;

    fn SecCodeCopyGuestWithAttributes(
        host: *const c_void,
        attributes: *const c_void,
        flags: u32,
        guest: *mut *const c_void,
    ) -> i32;
    fn SecRequirementCreateWithString(
        text: *const c_void,
        flags: u32,
        requirement: *mut *const c_void,
    ) -> i32;
    fn SecCodeCheckValidity(code: *const c_void, flags: u32, requirement: *const c_void) -> i32;
    fn SecCodeCopySigningInformation(
        code: *const c_void,
        flags: u32,
        information: *mut *const c_void,
    ) -> i32;
}

const UTF8: u32 = 0x0800_0100;
const SIGNING_INFORMATION: u32 = 1 << 1;

struct OwnedCf(*const c_void);

impl OwnedCf {
    fn new(value: *const c_void) -> Option<Self> {
        (!value.is_null()).then_some(Self(value))
    }

    fn get(&self) -> *const c_void {
        self.0
    }
}

impl Drop for OwnedCf {
    fn drop(&mut self) {
        // All values originate in CoreFoundation/Security Create or Copy APIs.
        unsafe { CFRelease(self.0) }
    }
}

fn owned_cf_string(value: &str) -> Option<OwnedCf> {
    let value = CString::new(value).ok()?;
    OwnedCf::new(unsafe { CFStringCreateWithCString(ptr::null(), value.as_ptr(), UTF8) })
}

fn borrowed_cf_string(value: *const c_void) -> Option<String> {
    if value.is_null() || unsafe { CFGetTypeID(value) } != unsafe { CFStringGetTypeID() } {
        return None;
    }
    let mut buffer = [0 as c_char; 512];
    let ok = unsafe { CFStringGetCString(value, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) };
    if ok == 0 {
        return None;
    }
    unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

/// The `token` is the exact 32-byte Darwin LOCAL_PEERTOKEN of the accepted FD.
/// Signing validity and signing metadata must BOTH agree with the immutable pin.
pub(super) fn verify_signed_guest(token: &[u32; 8], pin: PinnedDeveloperId) -> SignatureResult {
    let Some(requirement) = developer_id_requirement(pin) else {
        return SignatureResult::InvalidRequirement;
    };
    let Some(audit_data) = OwnedCf::new(unsafe {
        CFDataCreate(
            ptr::null(),
            token.as_ptr().cast(),
            std::mem::size_of_val(token) as isize,
        )
    }) else {
        return SignatureResult::GuestUnavailable;
    };
    let keys = [unsafe { kSecGuestAttributeAudit }];
    let values = [audit_data.get()];
    let Some(attributes) = OwnedCf::new(unsafe {
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
            ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
        )
    }) else {
        return SignatureResult::GuestUnavailable;
    };

    let mut guest = ptr::null();
    if unsafe { SecCodeCopyGuestWithAttributes(ptr::null(), attributes.get(), 0, &mut guest) } != 0
    {
        return SignatureResult::GuestUnavailable;
    }
    let Some(guest) = OwnedCf::new(guest) else {
        return SignatureResult::GuestUnavailable;
    };
    let Some(text) = owned_cf_string(&requirement) else {
        return SignatureResult::InvalidRequirement;
    };
    let mut requirement_ref = ptr::null();
    if unsafe { SecRequirementCreateWithString(text.get(), 0, &mut requirement_ref) } != 0 {
        return SignatureResult::InvalidRequirement;
    }
    let Some(requirement_ref) = OwnedCf::new(requirement_ref) else {
        return SignatureResult::InvalidRequirement;
    };
    // This is dynamic code validation against a pinned Apple Developer ID
    // chain, not generic signing validity (ad-hoc can pass generic validity).
    if unsafe { SecCodeCheckValidity(guest.get(), 0, requirement_ref.get()) } != 0 {
        return SignatureResult::RequirementRejected;
    }

    let mut information = ptr::null();
    if unsafe { SecCodeCopySigningInformation(guest.get(), SIGNING_INFORMATION, &mut information) }
        != 0
    {
        return SignatureResult::IdentityMismatch;
    }
    let Some(information) = OwnedCf::new(information) else {
        return SignatureResult::IdentityMismatch;
    };
    let bundle = borrowed_cf_string(unsafe {
        CFDictionaryGetValue(information.get(), kSecCodeInfoIdentifier)
    });
    let team = borrowed_cf_string(unsafe {
        CFDictionaryGetValue(information.get(), kSecCodeInfoTeamIdentifier)
    });
    if bundle.as_deref() == Some(pin.bundle_id) && team.as_deref() == Some(pin.team_id) {
        SignatureResult::Trusted
    } else {
        SignatureResult::IdentityMismatch
    }
}
