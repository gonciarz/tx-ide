//! macOS screen backend: direct FFI to `ApplicationServices` (`AXUIElement`), `CoreFoundation`,
//! `CoreGraphics`, and `AppKit` (`NSRunningApplication`) with zero external crate dependencies.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char, c_void};
use std::mem;
use std::ptr;

use super::{PlatformBackend, Screen, WindowInfo, WindowQuery};

const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const CF_NUMBER_SINT32_TYPE: isize = 3;
const AX_VALUE_TYPE_CG_POINT: i32 = 1;
const AX_VALUE_TYPE_CG_SIZE: i32 = 2;
const AX_ERROR_SUCCESS: i32 = 0;

const CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const CG_NULL_WINDOW_ID: u32 = 0;

/// `NSApplicationActivationPolicyRegular` (0) and `NSApplicationActivationPolicyAccessory` (1).
const NS_ACTIVATION_POLICY_REGULAR: isize = 0;
const NS_ACTIVATION_POLICY_ACCESSORY: isize = 1;
/// `NSApplicationActivateIgnoringOtherApps`.
const NS_ACTIVATE_IGNORING_OTHER_APPS: usize = 1 << 1;

/// Minimum dimensions for a real terminal window (filters out titlebar/notch overlays like
/// iTerm2's 68 px fullscreen bar and tiny helper windows).
const MIN_WINDOW_WIDTH: f64 = 150.0;
const MIN_WINDOW_HEIGHT: f64 = 100.0;

const MAX_ANCESTOR_DEPTH: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CgPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CgSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CgRect {
    origin: CgPoint,
    size: CgSize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFAllocatorDefault: *const c_void;
    static kCFBooleanTrue: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRelease(object: *const c_void);
    fn CFRetain(object: *const c_void) -> *const c_void;
    fn CFGetTypeID(object: *const c_void) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> bool;
    fn CFStringCreateWithBytes(
        allocator: *const c_void,
        bytes: *const u8,
        byte_count: isize,
        encoding: u32,
        is_external_representation: bool,
    ) -> *const c_void;
    fn CFStringGetLength(string: *const c_void) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFDictionaryGetValue(dictionary: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(
        number: *const c_void,
        number_type: isize,
        value_pointer: *mut c_void,
    ) -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: *const c_void;

    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    fn AXUIElementCreateApplication(pid: libc::pid_t) -> *const c_void;
    fn AXUIElementCopyAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *mut *const c_void,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *const c_void,
    ) -> i32;
    fn AXUIElementPerformAction(element: *const c_void, action: *const c_void) -> i32;
    fn AXValueGetValue(
        value: *const c_void,
        value_type: i32,
        value_pointer: *mut c_void,
    ) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGWindowOwnerPID: *const c_void;
    static kCGWindowLayer: *const c_void;
    static kCGWindowBounds: *const c_void;

    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
    fn CGRectMakeWithDictionaryRepresentation(
        dictionary: *const c_void,
        rectangle: *mut CgRect,
    ) -> bool;
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_msgSend();
}

/// Owned CoreFoundation reference released on drop.
pub struct CfOwned(*const c_void);

impl CfOwned {
    fn from_raw(pointer: *const c_void) -> Option<Self> {
        (!pointer.is_null()).then_some(Self(pointer))
    }

    fn retained(pointer: *const c_void) -> Option<Self> {
        if pointer.is_null() {
            return None;
        }
        unsafe { CFRetain(pointer) };
        Some(Self(pointer))
    }

    fn as_ptr(&self) -> *const c_void {
        self.0
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

fn cf_string(text: &str) -> Option<CfOwned> {
    let pointer = unsafe {
        CFStringCreateWithBytes(
            kCFAllocatorDefault,
            text.as_ptr(),
            text.len() as isize,
            CF_STRING_ENCODING_UTF8,
            false,
        )
    };
    CfOwned::from_raw(pointer)
}

fn cf_to_string(object: *const c_void) -> Option<String> {
    if object.is_null() || unsafe { CFGetTypeID(object) != CFStringGetTypeID() } {
        return None;
    }
    let length = unsafe { CFStringGetLength(object) };
    let buffer_size = unsafe { CFStringGetMaximumSizeForEncoding(length, CF_STRING_ENCODING_UTF8) } + 1;
    if buffer_size <= 0 {
        return None;
    }
    let mut buffer = vec![0u8; buffer_size as usize];
    let ok = unsafe {
        CFStringGetCString(
            object,
            buffer.as_mut_ptr().cast::<c_char>(),
            buffer_size,
            CF_STRING_ENCODING_UTF8,
        )
    };
    if !ok {
        return None;
    }
    let c_string = CStr::from_bytes_until_nul(&buffer).ok()?;
    Some(c_string.to_string_lossy().into_owned())
}

fn cf_to_bool(object: *const c_void) -> Option<bool> {
    if object.is_null() || unsafe { CFGetTypeID(object) != CFBooleanGetTypeID() } {
        return None;
    }
    Some(unsafe { CFBooleanGetValue(object) })
}

fn cf_to_i32(object: *const c_void) -> Option<i32> {
    if object.is_null() {
        return None;
    }
    let mut value: i32 = 0;
    let ok = unsafe {
        CFNumberGetValue(
            object,
            CF_NUMBER_SINT32_TYPE,
            (&mut value as *mut i32).cast::<c_void>(),
        )
    };
    ok.then_some(value)
}

fn ax_copy_attribute(element: *const c_void, attribute: &str) -> Option<CfOwned> {
    let attribute_name = cf_string(attribute)?;
    let mut value: *const c_void = ptr::null();
    let error = unsafe { AXUIElementCopyAttributeValue(element, attribute_name.as_ptr(), &mut value) };
    if error != AX_ERROR_SUCCESS {
        return None;
    }
    CfOwned::from_raw(value)
}

fn ax_point(element: *const c_void, attribute: &str) -> Option<CgPoint> {
    let value = ax_copy_attribute(element, attribute)?;
    let mut point = CgPoint::default();
    let ok = unsafe {
        AXValueGetValue(
            value.as_ptr(),
            AX_VALUE_TYPE_CG_POINT,
            (&mut point as *mut CgPoint).cast::<c_void>(),
        )
    };
    ok.then_some(point)
}

fn ax_size(element: *const c_void, attribute: &str) -> Option<CgSize> {
    let value = ax_copy_attribute(element, attribute)?;
    let mut size = CgSize::default();
    let ok = unsafe {
        AXValueGetValue(
            value.as_ptr(),
            AX_VALUE_TYPE_CG_SIZE,
            (&mut size as *mut CgSize).cast::<c_void>(),
        )
    };
    ok.then_some(size)
}

fn running_application(pid: libc::pid_t) -> *mut c_void {
    unsafe {
        let class = objc_getClass(c"NSRunningApplication".as_ptr());
        if class.is_null() {
            return ptr::null_mut();
        }
        let selector = sel_registerName(c"runningApplicationWithProcessIdentifier:".as_ptr());
        let send: extern "C" fn(*mut c_void, *mut c_void, libc::pid_t) -> *mut c_void =
            mem::transmute(objc_msgSend as *const ());
        send(class, selector, pid)
    }
}

fn is_gui_application(pid: libc::pid_t) -> bool {
    let application = running_application(pid);
    if application.is_null() {
        return false;
    }
    let policy = unsafe {
        let selector = sel_registerName(c"activationPolicy".as_ptr());
        let send: extern "C" fn(*mut c_void, *mut c_void) -> isize =
            mem::transmute(objc_msgSend as *const ());
        send(application, selector)
    };
    policy == NS_ACTIVATION_POLICY_REGULAR || policy == NS_ACTIVATION_POLICY_ACCESSORY
}

fn activate_application(pid: libc::pid_t) -> bool {
    let application = running_application(pid);
    if application.is_null() {
        return false;
    }
    let activated = unsafe {
        let selector = sel_registerName(c"activateWithOptions:".as_ptr());
        let send: extern "C" fn(*mut c_void, *mut c_void, usize) -> i8 =
            mem::transmute(objc_msgSend as *const ());
        send(application, selector, NS_ACTIVATE_IGNORING_OTHER_APPS)
    };
    activated != 0
}

/// Reads a process's parent PID via `PROC_PIDT_SHORTBSDINFO` (unlike `PROC_PIDTBSDINFO`, this
/// succeeds across setuid-root processes such as `/usr/bin/login`, which terminals spawn).
fn parent_pid(pid: libc::pid_t) -> Option<libc::pid_t> {
    let mut info: libc::proc_bsdshortinfo = unsafe { mem::zeroed() };
    let size = mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdshortinfo).cast::<c_void>(),
            size,
        )
    };
    if written != size {
        return None;
    }
    i32::try_from(info.pbsi_ppid).ok()
}

fn list_ax_windows(application_pids: &[u32]) -> Vec<WindowInfo<MacWindowHandle>> {
    let mut windows = Vec::new();
    let mut seen_pids = HashSet::new();
    for &pid in application_pids {
        if !seen_pids.insert(pid) {
            continue;
        }
        let Some(application) =
            CfOwned::from_raw(unsafe { AXUIElementCreateApplication(pid as libc::pid_t) })
        else {
            continue;
        };
        let Some(ax_windows) = ax_copy_attribute(application.as_ptr(), "AXWindows") else {
            continue;
        };
        let count = unsafe { CFArrayGetCount(ax_windows.as_ptr()) };
        for index in 0..count {
            let element = unsafe { CFArrayGetValueAtIndex(ax_windows.as_ptr(), index) };
            if element.is_null() {
                continue;
            }
            if ax_copy_attribute(element, "AXMinimized")
                .and_then(|value| cf_to_bool(value.as_ptr()))
                .unwrap_or(false)
            {
                continue;
            }
            if let Some(subrole) =
                ax_copy_attribute(element, "AXSubrole").and_then(|value| cf_to_string(value.as_ptr()))
                && matches!(subrole.as_str(), "AXFloatingWindow" | "AXSystemDialog")
            {
                continue;
            }
            let Some(size) = ax_size(element, "AXSize") else {
                continue;
            };
            if size.width < MIN_WINDOW_WIDTH || size.height < MIN_WINDOW_HEIGHT {
                continue;
            }
            let Some(position) = ax_point(element, "AXPosition") else {
                continue;
            };
            let title = ax_copy_attribute(element, "AXTitle")
                .and_then(|value| cf_to_string(value.as_ptr()))
                .unwrap_or_default();
            let Some(handle) = CfOwned::retained(element) else {
                continue;
            };
            windows.push(WindowInfo {
                handle: MacWindowHandle::AxElement(handle),
                application_pid: pid,
                title,
                x: position.x.round() as i32,
                y: position.y.round() as i32,
            });
        }
    }
    windows
}

/// Unprivileged fast path when every outer screen belongs to a distinct terminal application:
/// reads on-screen bounds from `CGWindowListCopyWindowInfo` (no Accessibility or Screen Recording
/// permission required) and focuses by activating the target application.
fn list_cg_windows_distinct(application_pids: &[u32]) -> Vec<WindowInfo<MacWindowHandle>> {
    let wanted: HashSet<u32> = application_pids.iter().copied().collect();
    let Some(array) = CfOwned::from_raw(unsafe {
        CGWindowListCopyWindowInfo(
            CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            CG_NULL_WINDOW_ID,
        )
    }) else {
        return Vec::new();
    };

    let mut largest_per_pid: HashMap<u32, (f64, CgRect)> = HashMap::new();
    let count = unsafe { CFArrayGetCount(array.as_ptr()) };
    for index in 0..count {
        let dictionary = unsafe { CFArrayGetValueAtIndex(array.as_ptr(), index) };
        if dictionary.is_null() {
            continue;
        }
        let pid_value = unsafe { CFDictionaryGetValue(dictionary, kCGWindowOwnerPID) };
        let Some(pid) = cf_to_i32(pid_value).and_then(|value| u32::try_from(value).ok()) else {
            continue;
        };
        if !wanted.contains(&pid) {
            continue;
        }
        let layer_value = unsafe { CFDictionaryGetValue(dictionary, kCGWindowLayer) };
        if cf_to_i32(layer_value) != Some(0) {
            continue;
        }
        let bounds_value = unsafe { CFDictionaryGetValue(dictionary, kCGWindowBounds) };
        if bounds_value.is_null() {
            continue;
        }
        let mut rectangle = CgRect::default();
        if !unsafe { CGRectMakeWithDictionaryRepresentation(bounds_value, &mut rectangle) } {
            continue;
        }
        if rectangle.size.width < MIN_WINDOW_WIDTH || rectangle.size.height < MIN_WINDOW_HEIGHT {
            continue;
        }
        let area = rectangle.size.width * rectangle.size.height;
        largest_per_pid
            .entry(pid)
            .and_modify(|(best_area, best_rect)| {
                if area > *best_area {
                    *best_area = area;
                    *best_rect = rectangle;
                }
            })
            .or_insert((area, rectangle));
    }

    largest_per_pid
        .into_iter()
        .map(|(pid, (_, rectangle))| WindowInfo {
            handle: MacWindowHandle::ApplicationOnly,
            application_pid: pid,
            title: String::new(),
            x: rectangle.origin.x.round() as i32,
            y: rectangle.origin.y.round() as i32,
        })
        .collect()
}

pub enum MacWindowHandle {
    AxElement(CfOwned),
    ApplicationOnly,
}

pub struct MacOsBackend;

impl PlatformBackend for MacOsBackend {
    type Handle = MacWindowHandle;

    fn resolve_application_pid(&self, client_pid: u32, tmux_server_pid: u32) -> Option<u32> {
        let mut current = i32::try_from(client_pid).ok()?;
        let server_pid = i32::try_from(tmux_server_pid).unwrap_or(-1);
        for _ in 0..MAX_ANCESTOR_DEPTH {
            if current <= 1 {
                return None;
            }
            if current == server_pid {
                return None;
            }
            if is_gui_application(current) {
                return u32::try_from(current).ok();
            }
            let next = parent_pid(current)?;
            if next == current {
                return None;
            }
            current = next;
        }
        None
    }

    fn list_windows(
        &self,
        application_pids: &[u32],
        distinct_applications: bool,
    ) -> WindowQuery<Self::Handle> {
        if unsafe { AXIsProcessTrusted() } {
            return WindowQuery::Windows(list_ax_windows(application_pids));
        }
        if distinct_applications {
            return WindowQuery::Windows(list_cg_windows_distinct(application_pids));
        }
        WindowQuery::PermissionRequired
    }

    fn focus(&self, screen: &Screen<Self::Handle>) -> bool {
        if let MacWindowHandle::AxElement(element) = &screen.handle {
            if let Some(raise) = cf_string("AXRaise") {
                unsafe { AXUIElementPerformAction(element.as_ptr(), raise.as_ptr()) };
            }
            if let Some(main_attribute) = cf_string("AXMain") {
                unsafe {
                    AXUIElementSetAttributeValue(
                        element.as_ptr(),
                        main_attribute.as_ptr(),
                        kCFBooleanTrue,
                    );
                }
            }
        }
        activate_application(screen.application_pid as libc::pid_t)
    }

    fn prompt_permission(&self) {
        unsafe {
            let keys = [kAXTrustedCheckOptionPrompt];
            let values = [kCFBooleanTrue];
            let options = CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            if let Some(dictionary) = CfOwned::from_raw(options) {
                let _ = AXIsProcessTrustedWithOptions(dictionary.as_ptr());
            }
        }
    }
}
