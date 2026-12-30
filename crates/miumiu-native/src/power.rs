//! Process-owned assertion against idle system sleep. The display can still sleep.
use std::ffi::c_void;
use std::ptr;

type CFStringRef = *const c_void;
const UTF8: u32 = 0x0800_0100;
const ASSERTION_LEVEL_ON: u32 = 255;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        allocator: *const c_void,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        external: u8,
    ) -> CFStringRef;
    fn CFRelease(value: *const c_void);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        kind: CFStringRef,
        level: u32,
        name: CFStringRef,
        id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

struct CFString(CFStringRef);

impl CFString {
    fn new(text: &str) -> Result<Self, String> {
        // SAFETY: CoreFoundation copies the valid UTF-8 slice during this call.
        let value = unsafe {
            CFStringCreateWithBytes(ptr::null(), text.as_ptr(), text.len() as isize, UTF8, 0)
        };
        if value.is_null() {
            return Err("CFStringCreateWithBytes failed".into());
        }
        Ok(Self(value))
    }
}

impl Drop for CFString {
    fn drop(&mut self) {
        // SAFETY: Each successful Create returns one owned, non-null reference.
        unsafe { CFRelease(self.0) };
    }
}

pub(super) struct Awake(u32);

impl Awake {
    pub(super) fn new(reason: &str) -> Result<Self, String> {
        let kind = CFString::new("PreventUserIdleSystemSleep")?;
        let name = CFString::new(reason)?;
        let mut id = 0;
        // SAFETY: Both strings stay alive through the call and id is writable.
        let status =
            unsafe { IOPMAssertionCreateWithName(kind.0, ASSERTION_LEVEL_ON, name.0, &mut id) };
        if status != 0 {
            return Err(format!("IOPMAssertionCreateWithName failed: {status:#x}"));
        }
        Ok(Self(id))
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: Only this guard owns the successfully created assertion.
        let status = unsafe { IOPMAssertionRelease(self.0) };
        if status != 0 {
            tracing::warn!(status, "IOPMAssertionRelease failed");
        }
    }
}

#[test]
fn idle_sleep_assertion_lasts_only_for_the_guard() {
    let held = || {
        let output = std::process::Command::new("/usr/bin/pmset")
            .args(["-g", "assertions"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let owner = format!("pid {}(", std::process::id());
        String::from_utf8_lossy(&output.stdout).lines().any(|line| {
            line.contains(&owner)
                && line.contains("PreventUserIdleSystemSleep")
                && line.contains("MiuMiu test")
        })
    };
    let guard = Awake::new("MiuMiu test").unwrap();
    assert!(held());
    drop(guard);
    assert!(!held());
}
