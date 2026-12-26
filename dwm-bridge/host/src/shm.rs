//! Memory shared with the VM. WSL publishes files created on its "wslg" DAX
//! filesystem as named section objects that the logged-in user may open.

use windows::core::{Result, HSTRING};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::*;

pub struct SharedMemory {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    size: usize,
}

impl SharedMemory {
    pub fn open(vm_id: &str, name: &str, size: u64) -> Result<Self> {
        let open = |vm_id: String| {
            let path = HSTRING::from(format!("WSL\\{vm_id}\\wslg\\{name}"));
            unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, &path) }
        };
        // These names are case sensitive. WSL 3.1 writes the ID in lower case, older
        // versions in upper case.
        let mapping = open(vm_id.to_lowercase()).or_else(|_| open(vm_id.to_uppercase()))?;
        unsafe {
            let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, size as usize);
            if view.Value.is_null() {
                let e = windows::core::Error::from_thread();
                let _ = CloseHandle(mapping);
                return Err(e);
            }
            Ok(SharedMemory { mapping, view, size: size as usize })
        }
    }

    /// The compositor leaves the range alone until it is told the scene was presented.
    pub fn range(&self, offset: u64, len: u64) -> Option<&[u8]> {
        let end = offset.checked_add(len)?;
        (end <= self.size as u64).then(|| unsafe {
            std::slice::from_raw_parts((self.view.Value as *const u8).add(offset as usize), len as usize)
        })
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }
}
