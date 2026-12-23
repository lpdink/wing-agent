use std::{
    fs::File,
    io::{self, Write},
};

use bytes::Bytes;

const INLINE: usize = 1024 * 1024;

#[derive(Default)]
pub(super) struct Payload {
    memory: Vec<u8>,
    file: Option<File>,
    len: usize,
}

impl Payload {
    pub(super) fn push(&mut self, chunk: &[u8]) -> io::Result<()> {
        let len = self
            .len
            .checked_add(chunk.len())
            .ok_or(io::ErrorKind::FileTooLarge)?;
        if self.file.is_none() && len > INLINE {
            let mut file = tempfile::tempfile()?;
            file.write_all(&self.memory)?;
            self.memory = Vec::new();
            self.file = Some(file);
        }
        if let Some(file) = self.file.as_mut() {
            file.write_all(chunk)?;
        } else {
            self.memory.extend_from_slice(chunk);
        }
        self.len = len;
        Ok(())
    }

    pub(super) fn finish(self) -> io::Result<Bytes> {
        match self.file {
            Some(file) => mapped_bytes(file, self.len),
            None => Ok(Bytes::from(self.memory)),
        }
    }
}

#[cfg(unix)]
fn mapped_bytes(file: File, len: usize) -> io::Result<Bytes> {
    use std::os::fd::AsRawFd;

    if len > isize::MAX as usize {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    // The unlinked file has one descriptor. No writer remains after this function returns.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    if ptr.is_null() {
        unsafe {
            libc::munmap(ptr, len);
        }
        return Err(io::Error::other(
            "could not map staged bytes at a non-null address",
        ));
    }
    drop(file);
    // Sequential access lets the kernel reclaim pages behind the storage port's scans.
    unsafe {
        libc::madvise(ptr, len, libc::MADV_SEQUENTIAL);
    }
    Ok(Bytes::from_owner(Mapping {
        ptr: ptr.cast(),
        len,
    }))
}

#[cfg(unix)]
struct Mapping {
    ptr: *mut u8,
    len: usize,
}

// Only immutable initialized bytes are exposed. The last Bytes owner unmaps them.
#[cfg(unix)]
unsafe impl Send for Mapping {}

#[cfg(unix)]
impl AsRef<[u8]> for Mapping {
    fn as_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

#[cfg(unix)]
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

#[cfg(not(unix))]
fn mapped_bytes(mut file: File, len: usize) -> io::Result<Bytes> {
    use std::io::{Read, Seek, SeekFrom};

    if len > 64 * 1024 * 1024 {
        return Err(io::Error::other(
            "large staged bytes require file mapping on this platform",
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    Ok(Bytes::from(bytes))
}
