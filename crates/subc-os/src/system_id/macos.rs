#![allow(unsafe_code)]

use std::{ffi::c_void, io, ptr};

type CfRef = *const c_void;
type IoObject = u32;
const UTF8: u32 = 0x0800_0100;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const libc::c_char) -> CfRef;
    fn IOServiceGetMatchingService(port: u32, matching: CfRef) -> IoObject;
    fn IOObjectRelease(object: IoObject) -> libc::c_int;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: CfRef,
        allocator: CfRef,
        options: u32,
    ) -> CfRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(
        allocator: CfRef,
        text: *const libc::c_char,
        encoding: u32,
    ) -> CfRef;
    fn CFStringGetCString(
        string: CfRef,
        buffer: *mut libc::c_char,
        size: isize,
        encoding: u32,
    ) -> u8;
    fn CFGetTypeID(object: CfRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFRelease(object: CfRef);
}

pub(super) fn current() -> io::Result<Option<String>> {
    // SAFETY: IOKit reads a NUL-terminated constant. GetMatchingService
    // consumes the non-null matching dictionary, including on no match.
    let service = unsafe {
        let matching = IOServiceMatching(c"IOPlatformExpertDevice".as_ptr());
        if matching.is_null() {
            return Err(io::Error::other("could not create platform service query"));
        }
        IOServiceGetMatchingService(0, matching)
    };
    if service == 0 {
        return Ok(None);
    }
    // SAFETY: the string constructor reads a NUL-terminated constant and
    // null requests the default allocator. Release the service and key once.
    let property = unsafe {
        let key = CFStringCreateWithCString(ptr::null(), c"IOPlatformUUID".as_ptr(), UTF8);
        if key.is_null() {
            IOObjectRelease(service);
            return Err(io::Error::other("could not create platform property key"));
        }
        let property = IORegistryEntryCreateCFProperty(service, key, ptr::null(), 0);
        CFRelease(key);
        IOObjectRelease(service);
        property
    };
    if property.is_null() {
        return Ok(None);
    }
    let mut buffer = [0_u8; 64];
    // SAFETY: the owned property stays live through the type check and read.
    // The string function sees a CFString and a writable buffer of its stated size.
    let converted = unsafe {
        let converted = CFGetTypeID(property) == CFStringGetTypeID()
            && CFStringGetCString(property, buffer.as_mut_ptr().cast(), 64, UTF8) != 0;
        CFRelease(property);
        converted
    };
    if !converted {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid platform UUID property",
        ));
    }
    let end = buffer
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(buffer.len());
    String::from_utf8(buffer[..end].to_vec())
        .map(|value| (!value.is_empty()).then_some(value))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid platform UUID encoding"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_the_platform_uuid_with_iokit() {
        let id = super::super::current().unwrap().expect("platform UUID");
        assert_eq!(id.as_str().len(), 36);
        assert!(id.as_str().split('-').all(|part| part
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))));
        assert_eq!(format!("{id:?}"), "SystemId(<redacted>)");
    }
}
