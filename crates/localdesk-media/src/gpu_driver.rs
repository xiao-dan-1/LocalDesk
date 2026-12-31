//! Process-local NVIDIA driver libraries. The caller owns the module for
//! the entire lifetime of any function pointers resolved from it.
use anyhow::{ensure, Result};
use std::ffi::{c_char, c_void, CStr};

type Handle = *mut c_void;

#[cfg(unix)]
#[link(name = "dl")]
extern "C" {
    fn dlopen(path: *const c_char, mode: i32) -> Handle;
    fn dlsym(lib: Handle, name: *const c_char) -> Handle;
    fn dlclose(lib: Handle) -> i32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetSystemDirectoryA(path: *mut u8, size: u32) -> u32;
    fn LoadLibraryExA(path: *const c_char, file: *mut c_void, flags: u32) -> Handle;
    fn GetProcAddress(lib: Handle, name: *const c_char) -> Handle;
    fn FreeLibrary(lib: Handle) -> i32;
}

#[cfg(windows)]
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

// GetSystemDirectoryA returns the length without the terminator on success,
// or the required buffer size including the terminator on truncation.
#[cfg(any(windows, test))]
fn system_dll_path<'a>(buf: &'a mut [u8], len: usize, name: &CStr) -> Result<&'a CStr> {
    ensure!(
        len >= 3 && len < buf.len(),
        "invalid system directory length"
    );
    let dir = &buf[..len];
    ensure!(
        dir[0].is_ascii_alphabetic() && &dir[1..3] == b":\\" && !dir.contains(&0),
        "system directory must be an absolute drive path"
    );
    let file = name.to_bytes();
    ensure!(
        !file.is_empty()
            && file
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            && !file.windows(2).any(|w| w == b"..")
            && !file.ends_with(b"."),
        "expected a single driver filename"
    );
    let start = len + usize::from(!dir.ends_with(b"\\"));
    let file = name.to_bytes_with_nul();
    ensure!(file.len() <= buf.len() - start, "driver path too long");
    if start != len {
        buf[len] = b'\\';
    }
    let end = start + file.len();
    buf[start..end].copy_from_slice(file);
    Ok(CStr::from_bytes_with_nul(&buf[..end])?)
}

pub struct Library(Handle);

impl Library {
    const CUDA: &'static CStr = if cfg!(windows) {
        c"nvcuda.dll"
    } else {
        c"libcuda.so.1"
    };

    pub fn cuda() -> Result<Self> {
        Self::open(Self::CUDA, true)
    }

    #[cfg(target_pointer_width = "64")]
    pub(crate) fn cuda_eager() -> Result<Self> {
        Self::open(Self::CUDA, false)
    }

    #[cfg(target_pointer_width = "64")]
    pub(crate) fn nvenc() -> Result<Self> {
        Self::open(
            if cfg!(windows) {
                c"nvEncodeAPI64.dll"
            } else {
                c"libnvidia-encode.so.1"
            },
            false,
        )
    }

    fn open(name: &CStr, _lazy: bool) -> Result<Self> {
        #[cfg(unix)]
        let handle = unsafe { dlopen(name.as_ptr(), if _lazy { 1 } else { 2 }) };
        #[cfg(windows)]
        let handle = {
            let mut path = [0u8; 32768];
            let len = unsafe { GetSystemDirectoryA(path.as_mut_ptr(), path.len() as u32) };
            let path = system_dll_path(&mut path, len as usize, name)?;
            // Never search the executable directory or the current directory.
            unsafe {
                LoadLibraryExA(
                    path.as_ptr().cast(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            }
        };
        ensure!(!handle.is_null(), "cannot open {name:?}");
        Ok(Self(handle))
    }

    pub fn symbol(&self, name: &CStr) -> Result<Handle> {
        #[cfg(unix)]
        let address = unsafe { dlsym(self.0, name.as_ptr()) };
        #[cfg(windows)]
        let address = unsafe { GetProcAddress(self.0, name.as_ptr()) };
        ensure!(!address.is_null(), "missing driver symbol {name:?}");
        Ok(address)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            #[cfg(unix)]
            dlclose(self.0);
            #[cfg(windows)]
            FreeLibrary(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(dir: &[u8], file: &CStr, capacity: usize) -> Result<Vec<u8>> {
        let mut path = vec![0; capacity];
        path[..dir.len()].copy_from_slice(dir);
        Ok(system_dll_path(&mut path, dir.len(), file)?
            .to_bytes_with_nul()
            .to_vec())
    }

    #[test]
    fn system_dll_path_handles_separator_and_exact_capacity() {
        let expected = b"C:\\Windows\\System32\\nvcuda.dll\0";
        for dir in [br"C:\Windows\System32".as_slice(), br"C:\Windows\System32\"] {
            assert_eq!(join(dir, c"nvcuda.dll", expected.len()).unwrap(), expected);
            assert!(join(dir, c"nvcuda.dll", expected.len() - 1).is_err());
        }
        assert_eq!(
            join(br"D:\WINNT\System32", c"nvEncodeAPI64.dll", 128).unwrap(),
            b"D:\\WINNT\\System32\\nvEncodeAPI64.dll\0"
        );
    }

    #[test]
    fn system_dll_path_rejects_truncation_and_non_leaf_names() {
        for dir in [b"".as_slice(), b"System32", b"C:relative", b"C:\\bad\0path"] {
            assert!(join(dir, c"nvcuda.dll", 64).is_err());
        }
        for bad in [
            c"",
            c"..",
            c".",
            c"../cuda.dll",
            c"..\\cuda.dll",
            c"a/b.dll",
            c"a\\b.dll",
            c"a..b",
            c"C:cuda.dll",
        ] {
            assert!(join(br"C:\Windows\System32", bad, 64).is_err());
        }
        for len in [0, 32, 33, usize::MAX] {
            assert!(system_dll_path(&mut [0; 32], len, c"nvcuda.dll").is_err());
        }
    }
}
