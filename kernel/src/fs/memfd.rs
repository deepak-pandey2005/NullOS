//! Anonymous Memory-Backed File Descriptors (`memfd_create(2)`)
//!
//! Provides zero-copy shared memory buffers for Wayland (`wl_shm`), `wlroots`,
//! and POSIX `memfd_create` + `ftruncate` + `mmap(..., MAP_SHARED, fd, 0)`.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::fs::vfs::{DirEntry, FileStat, FileType, FsError, Inode, POLLIN, POLLOUT};
use crate::memory::address::{PhysFrame, PAGE_SIZE_4K};
use crate::sync::Spinlock;

static NEXT_MEMFD_INODE: AtomicU64 = AtomicU64::new(0xA000_0000);

pub const F_SEAL_SEAL: u32 = 0x0001;
pub const F_SEAL_SHRINK: u32 = 0x0002;
pub const F_SEAL_GROW: u32 = 0x0004;
pub const F_SEAL_WRITE: u32 = 0x0008;

struct MemfdInner {
    size: usize,
    frames: Vec<PhysFrame>,
    seals: u32,
}

impl Drop for MemfdInner {
    fn drop(&mut self) {
        for frame in self.frames.drain(..) {
            crate::memory::dealloc_frame(frame);
        }
    }
}

/// An anonymous memory-backed file inode created by `memfd_create(2)`.
pub struct MemfdInode {
    inode_num: u64,
    pub name: String,
    inner: Spinlock<MemfdInner>,
}

impl MemfdInode {
    pub fn new(name: String) -> Self {
        Self {
            inode_num: NEXT_MEMFD_INODE.fetch_add(1, Ordering::Relaxed),
            name,
            inner: Spinlock::new(MemfdInner {
                size: 0,
                frames: Vec::new(),
                seals: 0,
            }),
        }
    }

    pub fn add_seals(&self, seals: u32) -> Result<u32, FsError> {
        let mut inner = self.inner.lock();
        if (inner.seals & F_SEAL_SEAL) != 0 {
            return Err(FsError::PermissionDenied);
        }
        inner.seals |= seals;
        Ok(inner.seals)
    }

    pub fn get_seals(&self) -> u32 {
        self.inner.lock().seals
    }

    /// Resizes the memfd to `new_size` bytes, allocating or freeing 4 KiB frames as needed.
    pub fn truncate(&self, new_size: usize) -> Result<(), FsError> {
        let mut inner = self.inner.lock();
        if new_size < inner.size && (inner.seals & F_SEAL_SHRINK) != 0 {
            return Err(FsError::PermissionDenied);
        }
        if new_size > inner.size && (inner.seals & F_SEAL_GROW) != 0 {
            return Err(FsError::PermissionDenied);
        }

        let page_size = PAGE_SIZE_4K as usize;
        let needed_pages = (new_size + page_size - 1) / page_size;

        while inner.frames.len() < needed_pages {
            let frame = crate::memory::alloc_frame().ok_or(FsError::NoSpace)?;
            unsafe {
                core::ptr::write_bytes(frame.start_address().as_mut_ptr::<u8>(), 0, page_size);
            }
            inner.frames.push(frame);
        }

        while inner.frames.len() > needed_pages {
            if let Some(frame) = inner.frames.pop() {
                crate::memory::dealloc_frame(frame);
            }
        }

        if new_size < inner.size && needed_pages > 0 {
            let rem = new_size % page_size;
            if rem != 0 {
                let last_frame = inner.frames[needed_pages - 1];
                unsafe {
                    core::ptr::write_bytes(
                        last_frame.start_address().as_mut_ptr::<u8>().add(rem),
                        0,
                        page_size - rem,
                    );
                }
            }
        }

        inner.size = new_size;
        Ok(())
    }

    /// Returns physical frames covering `[offset_pages, offset_pages + num_pages)`.
    /// Extends backing frames if `mmap` spans beyond the current `frames.len()`.
    pub fn get_frames_for_mmap(&self, offset_bytes: usize, num_pages: usize) -> Result<Vec<PhysFrame>, FsError> {
        let page_size = PAGE_SIZE_4K as usize;
        let start_page = offset_bytes / page_size;
        let end_page = start_page + num_pages;
        let mut inner = self.inner.lock();

        while inner.frames.len() < end_page {
            let frame = crate::memory::alloc_frame().ok_or(FsError::NoSpace)?;
            unsafe {
                core::ptr::write_bytes(frame.start_address().as_mut_ptr::<u8>(), 0, page_size);
            }
            inner.frames.push(frame);
        }

        Ok(inner.frames[start_page..end_page].to_vec())
    }
}

impl Inode for MemfdInode {
    fn stat(&self) -> FileStat {
        let inner = self.inner.lock();
        FileStat {
            inode_num: self.inode_num,
            file_type: FileType::File,
            size: inner.size,
            mode: 0o600,
        }
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
        let inner = self.inner.lock();
        if offset >= inner.size || buf.is_empty() {
            return Ok(0);
        }
        let page_size = PAGE_SIZE_4K as usize;
        let to_read = (inner.size - offset).min(buf.len());
        let mut copied = 0usize;
        while copied < to_read {
            let pos = offset + copied;
            let page_idx = pos / page_size;
            let page_off = pos % page_size;
            let chunk = (page_size - page_off).min(to_read - copied);
            let frame = inner.frames[page_idx];
            unsafe {
                let src = frame.start_address().as_ptr::<u8>().add(page_off);
                core::ptr::copy_nonoverlapping(src, buf.as_mut_ptr().add(copied), chunk);
            }
            copied += chunk;
        }
        Ok(copied)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, FsError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let end = offset.saturating_add(buf.len());
        {
            let inner = self.inner.lock();
            if (inner.seals & F_SEAL_WRITE) != 0 {
                return Err(FsError::PermissionDenied);
            }
        }
        let cur_size = self.inner.lock().size;
        if end > cur_size {
            self.truncate(end)?;
        }

        let inner = self.inner.lock();
        let page_size = PAGE_SIZE_4K as usize;
        let mut copied = 0usize;
        while copied < buf.len() {
            let pos = offset + copied;
            let page_idx = pos / page_size;
            let page_off = pos % page_size;
            let chunk = (page_size - page_off).min(buf.len() - copied);
            let frame = inner.frames[page_idx];
            unsafe {
                let dst = frame.start_address().as_mut_ptr::<u8>().add(page_off);
                core::ptr::copy_nonoverlapping(buf.as_ptr().add(copied), dst, chunk);
            }
            copied += chunk;
        }
        Ok(copied)
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn Inode>, FsError> {
        Err(FsError::NotADirectory)
    }

    fn read_dir(&self) -> Result<Vec<DirEntry>, FsError> {
        Err(FsError::NotADirectory)
    }

    fn create(&self, _name: &str, _file_type: FileType) -> Result<Arc<dyn Inode>, FsError> {
        Err(FsError::NotADirectory)
    }

    fn poll(&self) -> u32 {
        POLLIN | POLLOUT
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }
}
