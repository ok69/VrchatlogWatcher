#![cfg(windows)]

// Read the resources from the built PE without running the application.
use std::slice;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    FindResourceW, LoadLibraryExW, LoadResource, LockResource, SizeofResource,
    LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE,
};

struct Resources(HMODULE);

impl Drop for Resources {
    fn drop(&mut self) {
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

impl Resources {
    fn get(&self, kind: u16, id: u16) -> &[u8] {
        unsafe {
            let name = PCWSTR(id as usize as *const u16);
            let kind = PCWSTR(kind as usize as *const u16);
            let resource = FindResourceW(self.0, name, kind);
            assert!(!resource.is_invalid(), "missing Win32 resource {id}");
            let data = LoadResource(self.0, resource).expect("load Win32 resource");
            let size = SizeofResource(self.0, resource) as usize;
            let ptr = LockResource(data).cast::<u8>();
            assert!(!ptr.is_null() && size != 0, "empty Win32 resource {id}");
            slice::from_raw_parts(ptr, size)
        }
    }
}

fn u16_le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}

fn u32_le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

#[test]
fn windows_exe_embeds_the_approved_icon_at_all_sizes() {
    let exe = HSTRING::from(env!("CARGO_BIN_EXE_vrchat-url-relay"));
    let resources = Resources(unsafe {
        LoadLibraryExW(&exe, None, LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE)
            .expect("map the Windows executable for resource reads")
    });
    let approved = include_bytes!("../assets/branding/vrchatlogwatcher.ico");
    let group = resources.get(14, 1); // RT_GROUP_ICON, application icon
    assert_eq!(&group[..6], &approved[..6]);
    let sizes = u16_le(group, 4) as usize;
    assert!(sizes >= 2, "include both small and large icons");
    for i in 0..sizes {
        let ico = &approved[6 + i * 16..][..16];
        let pe = &group[6 + i * 14..][..14];
        // The PE replaces the ICO's byte offset with a resource ID.
        // Resource compilers may normalize the plane/bit fields for PNG entries.
        assert_eq!(&pe[..2], &ico[..2]);
        assert_eq!(u32_le(pe, 8), u32_le(ico, 8));
        let pos = u32_le(ico, 12) as usize;
        let size = u32_le(ico, 8) as usize;
        let data = resources.get(3, u16_le(pe, 12)); // RT_ICON
        assert_eq!(data, &approved[pos..pos + size]);
    }
}
