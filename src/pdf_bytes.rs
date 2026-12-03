//! Backing storage for open PDF files: memory-mapped on Windows so huge local
//! or SMB/network files open without downloading or copying the entire file up
//! front, and owned byte buffers for edited or fallback copies.

use hayro::hayro_syntax::PdfData;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub enum PdfBytes {
    Owned(Arc<Vec<u8>>),
    #[cfg(windows)]
    Mapped(Arc<Mmap>),
}

impl PdfBytes {
    pub fn empty() -> Self {
        Self::Owned(Arc::new(Vec::new()))
    }

    pub fn from_vec(v: Vec<u8>) -> Self {
        Self::Owned(Arc::new(v))
    }

    /// Open a file from disk. On Windows, memory-maps the file read-only so
    /// large local or network (SMB) PDFs only page in the xref table and the
    /// pages actually viewed instead of reading the entire file up front.
    pub fn open_file(path: &Path) -> Result<Self, std::io::Error> {
        #[cfg(windows)]
        {
            match Mmap::open(path) {
                Ok(Some(map)) => return Ok(Self::Mapped(Arc::new(map))),
                Ok(None) => return Ok(Self::empty()),
                Err(_) => {
                    // Fall back to regular read if the filesystem does not support mapping.
                }
            }
        }
        std::fs::read(path).map(Self::from_vec)
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Owned(a), Self::Owned(b)) => Arc::ptr_eq(a, b),
            #[cfg(windows)]
            (Self::Mapped(a), Self::Mapped(b)) => Arc::ptr_eq(a, b),
            #[cfg(windows)]
            _ => false,
        }
    }

    pub fn is_mapped(&self) -> bool {
        #[cfg(windows)]
        {
            matches!(self, Self::Mapped(_))
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub fn to_owned_bytes(&self) -> Self {
        match self {
            Self::Owned(b) => Self::Owned(b.clone()),
            #[cfg(windows)]
            Self::Mapped(m) => Self::from_vec(m.as_slice().to_vec()),
        }
    }

    pub fn to_pdf_data(&self) -> PdfData {
        match self {
            Self::Owned(b) => PdfData::from(b.clone()),
            #[cfg(windows)]
            Self::Mapped(m) => PdfData::from(m.clone()),
        }
    }
}

impl Deref for PdfBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(b) => b.as_slice(),
            #[cfg(windows)]
            Self::Mapped(m) => m.as_slice(),
        }
    }
}

impl AsRef<[u8]> for PdfBytes {
    fn as_ref(&self) -> &[u8] {
        self.deref()
    }
}

#[cfg(windows)]
pub struct Mmap {
    ptr: *const u8,
    len: usize,
}

#[cfg(windows)]
unsafe impl Send for Mmap {}
#[cfg(windows)]
unsafe impl Sync for Mmap {}

#[cfg(windows)]
impl Mmap {
    fn open(path: &Path) -> Result<Option<Self>, std::io::Error> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileSizeEx, OPEN_EXISTING,
        };
        use windows::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY,
        };
        use windows::core::{HSTRING, PCWSTR};

        let wide = HSTRING::from(path.as_os_str());
        let file = unsafe {
            CreateFileW(
                &wide,
                FILE_GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|_| std::io::Error::last_os_error())?;

        let mut size: i64 = 0;
        let ok = unsafe { GetFileSizeEx(file, &mut size) };
        if ok.is_err() {
            let err = std::io::Error::last_os_error();
            unsafe {
                let _ = CloseHandle(file);
            }
            return Err(err);
        }
        if size <= 0 {
            unsafe {
                let _ = CloseHandle(file);
            }
            return Ok(None);
        }
        let len = usize::try_from(size)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "file too large"))?;

        let mapping = unsafe {
            CreateFileMappingW(file, None, PAGE_READONLY, 0, 0, PCWSTR::null())
        };
        unsafe {
            let _ = CloseHandle(file);
        }
        let mapping = mapping.map_err(|_| std::io::Error::last_os_error())?;

        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        unsafe {
            let _ = CloseHandle(mapping);
        }
        if view.Value.is_null() {
            return Err(std::io::Error::last_os_error());
        }

        Ok(Some(Self { ptr: view.Value.cast::<u8>(), len }))
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

#[cfg(windows)]
impl AsRef<[u8]> for Mmap {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

#[cfg(windows)]
impl Drop for Mmap {
    fn drop(&mut self) {
        use windows::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ptr.cast_mut().cast() });
        }
    }
}
