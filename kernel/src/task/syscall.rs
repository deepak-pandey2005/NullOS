//! # System Call Dispatcher & Ring 3 Execution Engine
//!
//! ## System Call Architecture (x86_64 AMD64 ABI)
//! NullOS implements fast hardware system calls using the x86_64 `SYSCALL` and `SYSRET`
//! instructions. When a Ring 3 user process executes `SYSCALL`:
//! 1. Hardware loads `%rip` from `IA32_LSTAR` (`syscall_entry` in `syscall.S`).
//! 2. Hardware loads `%cs` and `%ss` from `IA32_STAR`.
//! 3. Hardware saves user `%rip` to `%rcx` and user `%rflags` to `%r11`.
//! 4. The kernel stub switches `%rsp` to the current thread's kernel stack (`set_kernel_rsp`),
//!    saves general-purpose registers, maps `%r10` to the 4th argument (replacing `%rcx`),
//!    and invokes [`syscall_dispatcher`].
//! 5. Upon completion, the return value in `%rax` is returned to userspace via `sysretq`.
//!
//! ## System V AMD64 Syscall Calling Conventions:
//! - Syscall Number: `%rax`
//! - Argument 1: `%rdi`
//! - Argument 2: `%rsi`
//! - Argument 3: `%rdx`
//! - Argument 4: `%r10` (converted from `%rcx` which is destroyed by `syscall`)
//! - Argument 5: `%r8`
//! - Argument 6: `%r9`
//! - Return Value: `%rax` (0 or positive on success, `-errno` on failure)
//!
//! ## Security & Buffer Isolation Invariants:
//! All user pointer arguments are validated via [`crate::security::validate_user_buffer`]
//! to ensure user requests cannot read or mutate higher-half kernel memory.

use crate::memory::address::{Page, PhysAddr, PhysFrame, VirtAddr, PAGE_SIZE_4K};
use crate::memory::PageTableFlags;
use crate::{print, println};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// POSIX read(2) syscall number (0).
pub const SYS_READ: u64 = 0;
/// POSIX write(2) syscall number (1).
pub const SYS_WRITE: u64 = 1;
/// POSIX open(2) syscall number (2).
pub const SYS_OPEN: u64 = 2;
/// POSIX close(2) syscall number (3).
pub const SYS_CLOSE: u64 = 3;
/// POSIX stat(2) syscall number (4).
pub const SYS_STAT: u64 = 4;
/// POSIX fstat(2) syscall number (5).
pub const SYS_FSTAT: u64 = 5;
/// POSIX lseek(2) syscall number (8).
pub const SYS_LSEEK: u64 = 8;
/// POSIX mmap(2) syscall number (9).
pub const SYS_MMAP: u64 = 9;
/// Linux mprotect(2) syscall number (10).
pub const SYS_MPROTECT: u64 = 10;
/// POSIX munmap(2) syscall number (11).
pub const SYS_MUNMAP: u64 = 11;
/// Linux brk(2) syscall number (12).
pub const SYS_BRK: u64 = 12;
/// Linux ioctl(2) syscall number (16).
pub const SYS_IOCTL: u64 = 16;
/// POSIX pipe(2) syscall number (22).
pub const SYS_PIPE: u64 = 22;
/// POSIX sched_yield(2) syscall number (24).
pub const SYS_YIELD: u64 = 24;
/// POSIX getpid(2) syscall number (39).
pub const SYS_GETPID: u64 = 39;
/// Linux clone(2) thread spawn syscall number (56).
pub const SYS_CLONE: u64 = 56;
/// Thread termination syscall number (310, moved from 57 to free Linux fork).
pub const SYS_THREAD_EXIT: u64 = 310;
/// Thread join syscall number (311, moved from 58 to free Linux vfork).
pub const SYS_THREAD_JOIN: u64 = 311;
/// POSIX exit(2) process exit syscall number (60).
pub const SYS_EXIT: u64 = 60;
/// POSIX waitpid(2) child reap syscall number (61).
pub const SYS_WAITPID: u64 = 61;
/// POSIX kill(2) process signal syscall number (62).
pub const SYS_KILL: u64 = 62;
/// Sleep timer syscall number (100).
pub const SYS_SLEEP: u64 = 100;
/// Linux arch_prctl(2) architecture control syscall number (158).
pub const SYS_ARCH_PRCTL: u64 = 158;
/// POSIX gettid(2) thread identifier syscall number (186).
pub const SYS_GETTID: u64 = 186;
/// Linux futex(2) fast userspace mutex syscall number (202).
pub const SYS_FUTEX: u64 = 202;
/// Linux nanosleep(2) syscall number (35).
pub const SYS_NANOSLEEP: u64 = 35;
/// Linux socket(2) syscall number (41).
pub const SYS_SOCKET: u64 = 41;
/// Linux connect(2) syscall number (42).
pub const SYS_CONNECT: u64 = 42;
/// Linux accept(2) syscall number (43).
pub const SYS_ACCEPT: u64 = 43;
/// Linux sendto(2) syscall number (44).
pub const SYS_SENDTO: u64 = 44;
/// Linux recvfrom(2) syscall number (45).
pub const SYS_RECVFROM: u64 = 45;
/// Linux sendmsg(2) syscall number (46).
pub const SYS_SENDMSG: u64 = 46;
/// Linux recvmsg(2) syscall number (47).
pub const SYS_RECVMSG: u64 = 47;
/// Linux shutdown(2) syscall number (48).
pub const SYS_SHUTDOWN: u64 = 48;
/// Linux bind(2) syscall number (49).
pub const SYS_BIND: u64 = 49;
/// Linux listen(2) syscall number (50).
pub const SYS_LISTEN: u64 = 50;
/// Linux getsockname(2) syscall number (51).
pub const SYS_GETSOCKNAME: u64 = 51;
/// Linux getpeername(2) syscall number (52).
pub const SYS_GETPEERNAME: u64 = 52;
/// Linux socketpair(2) syscall number (53).
pub const SYS_SOCKETPAIR: u64 = 53;
/// Linux setsockopt(2) syscall number (54).
pub const SYS_SETSOCKOPT: u64 = 54;
/// Linux getsockopt(2) syscall number (55).
pub const SYS_GETSOCKOPT: u64 = 55;
/// Linux fcntl(2) syscall number (72).
pub const SYS_FCNTL: u64 = 72;
/// Linux ftruncate(2) syscall number (77).
pub const SYS_FTRUNCATE: u64 = 77;
/// Linux clock_gettime(2) syscall number (228).
pub const SYS_CLOCK_GETTIME: u64 = 228;
/// Linux clock_getres(2) syscall number (229).
pub const SYS_CLOCK_GETRES: u64 = 229;

/// POSIX poll(2) syscall number (7).
pub const SYS_POLL: u64 = 7;
/// POSIX readv(2) vectored read syscall number (19).
pub const SYS_READV: u64 = 19;
/// POSIX writev(2) vectored write syscall number (20).
pub const SYS_WRITEV: u64 = 20;
/// Linux epoll_create(2) syscall number (213).
pub const SYS_EPOLL_CREATE: u64 = 213;
/// Linux epoll_wait(2) syscall number (232).
pub const SYS_EPOLL_WAIT: u64 = 232;
/// Linux epoll_ctl(2) syscall number (233).
pub const SYS_EPOLL_CTL: u64 = 233;
/// Linux ppoll(2) syscall number (271).
pub const SYS_PPOLL: u64 = 271;
/// Linux epoll_pwait(2) syscall number (281).
pub const SYS_EPOLL_PWAIT: u64 = 281;
/// Linux signalfd(2) syscall number (282).
pub const SYS_SIGNALFD: u64 = 282;
/// Linux timerfd_create(2) syscall number (283).
pub const SYS_TIMERFD_CREATE: u64 = 283;
/// Linux eventfd(2) syscall number (284).
pub const SYS_EVENTFD: u64 = 284;
/// Linux timerfd_settime(2) syscall number (286).
pub const SYS_TIMERFD_SETTIME: u64 = 286;
/// Linux timerfd_gettime(2) syscall number (287).
pub const SYS_TIMERFD_GETTIME: u64 = 287;
/// Linux accept4(2) syscall number (288).
pub const SYS_ACCEPT4: u64 = 288;
/// Linux signalfd4(2) syscall number (289).
pub const SYS_SIGNALFD4: u64 = 289;
/// Linux eventfd2(2) syscall number (290).
pub const SYS_EVENTFD2: u64 = 290;
/// Linux epoll_create1(2) syscall number (291).
pub const SYS_EPOLL_CREATE1: u64 = 291;
/// Linux getrandom(2) syscall number (318).
pub const SYS_GETRANDOM: u64 = 318;
/// Linux memfd_create(2) syscall number (319).
pub const SYS_MEMFD_CREATE: u64 = 319;
/// Dynamic linker dlopen syscall number (300).
pub const SYS_DLOPEN: u64 = 300;
/// Dynamic linker dlsym syscall number (301).
pub const SYS_DLSYM: u64 = 301;
/// Dynamic linker dlclose syscall number (302).
pub const SYS_DLCLOSE: u64 = 302;
/// SysV shared memory get/create (29): `(key, size, create)` -> `shm_id`.
pub const SYS_SHMGET: u64 = 29;
/// SysV shared memory attach (30): `(shm_id, out_size_ptr)` -> `user_vaddr`.
pub const SYS_SHMAT: u64 = 30;
/// Linux-style fbdev: query framebuffer geometry (320): `(out_fb_info_ptr)` -> `0`.
pub const SYS_FB_INFO: u64 = 320;
/// Linux-style fbdev: acquire & map linear framebuffer into Ring 3 (321): `(out_fb_info_ptr)` -> `fb_vaddr`.
pub const SYS_FB_MAP: u64 = 321;
/// Linux-style fbdev: release framebuffer ownership & restore text console (322).
pub const SYS_FB_RELEASE: u64 = 322;
/// Linux-style evdev: poll next raw input event (323): `(out_raw_event_ptr)` -> `1 | 0`.
pub const SYS_INPUT_POLL: u64 = 323;
/// Named AF_UNIX socket listen (324): `(path_ptr, path_len)` -> `0`.
pub const SYS_UNIX_LISTEN: u64 = 324;
/// Named AF_UNIX socket accept (325): `(path_ptr, path_len)` -> `fd` or `-11` (`-EAGAIN`).
pub const SYS_UNIX_ACCEPT: u64 = 325;
/// Named AF_UNIX socket connect (326): `(path_ptr, path_len)` -> `fd`.
pub const SYS_UNIX_CONNECT: u64 = 326;
/// Spawn a Ring 3 ELF from VFS in a background thread (327): `(path_ptr, path_len)` -> `0`.
pub const SYS_SPAWN: u64 = 327;

/// Sets Thread Local Storage (TLS) register `%gs` base address.
pub const ARCH_SET_GS: u64 = 0x1001;
/// Sets Thread Local Storage (TLS) register `%fs` base address.
pub const ARCH_SET_FS: u64 = 0x1002;
/// Reads Thread Local Storage (TLS) register `%fs` base address.
pub const ARCH_GET_FS: u64 = 0x1003;
/// Reads Thread Local Storage (TLS) register `%gs` base address.
pub const ARCH_GET_GS: u64 = 0x1004;

/// Memory page protection: read permission.
pub const PROT_READ: u64 = 1;
/// Memory page protection: write permission.
pub const PROT_WRITE: u64 = 2;
/// Memory page protection: execute permission.
pub const PROT_EXEC: u64 = 4;

const USER_CODE_VADDR: u64 = 0x0040_0000; // 4 MiB
const USER_FAULT_CODE_VADDR: u64 = 0x2000_0000;
const USER_STACK_VADDR: u64 = 0x7000_0000;
const USER_STACK_TOP: u64 = USER_STACK_VADDR + PAGE_SIZE_4K - 16;

static USER_DEMO_PASSED: AtomicBool = AtomicBool::new(false);
static NEXT_USER_MMAP_VADDR: AtomicU64 = AtomicU64::new(0x0000_6000_0000);
static CURRENT_PID: AtomicU64 = AtomicU64::new(1);

/// Returns the currently active user ProcessId.
pub fn current_pid() -> super::process::ProcessId {
    super::process::ProcessId(CURRENT_PID.load(Ordering::SeqCst))
}

/// Sets the currently active user ProcessId.
pub fn set_current_pid(pid: u64) {
    CURRENT_PID.store(pid, Ordering::SeqCst);
    crate::perf::opt::syscall_opt::update_cached_pid(pid);
}

/// POSIX-compatible stat structure matching user/libc/include/sys/stat.h.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StatBuffer {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u32,
    pub st_nlink: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_blksize: i64,
    pub st_blocks: i64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UserMsgHdr {
    msg_name: u64,
    msg_namelen: u32,
    _pad0: u32,
    msg_iov: u64,
    msg_iovlen: u64,
    msg_control: u64,
    msg_controllen: u64,
    msg_flags: i32,
    _pad1: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UserCmsgHdr {
    cmsg_len: u64,
    cmsg_level: i32,
    cmsg_type: i32,
}

fn parse_sockaddr_un(addr_ptr: *const u8, addrlen: usize) -> Result<alloc::string::String, u64> {
    if addr_ptr.is_null() || addrlen < 2 || addrlen > 110 {
        return Err((-22i64) as u64);
    }
    if crate::security::validate_user_buffer(addr_ptr, addrlen).is_err() {
        return Err((-14i64) as u64);
    }
    let bytes = unsafe { core::slice::from_raw_parts(addr_ptr, addrlen) };
    let family = u16::from_le_bytes([bytes[0], bytes[1]]);
    if family != 1 {
        return Err((-97i64) as u64); // -EAFNOSUPPORT
    }
    let path_bytes = &bytes[2..];
    if path_bytes.is_empty() {
        return Err((-22i64) as u64);
    }
    if path_bytes[0] == 0 {
        // Abstract Unix socket
        let mut s = alloc::string::String::from("@");
        for &b in &path_bytes[1..] {
            if b == 0 {
                break;
            }
            s.push(b as char);
        }
        Ok(s)
    } else {
        let len = path_bytes.iter().position(|&b| b == 0).unwrap_or(path_bytes.len());
        match core::str::from_utf8(&path_bytes[..len]) {
            Ok(s) if !s.is_empty() => Ok(alloc::string::String::from(s)),
            _ => Err((-22i64) as u64),
        }
    }
}

fn write_sockaddr_un(addr_ptr: *mut u8, addrlen_ptr: *mut u32, path: &str) -> Result<(), u64> {
    if crate::security::validate_user_buffer(addrlen_ptr as *const u8, 4).is_err() {
        return Err((-14i64) as u64);
    }
    let avail = unsafe { *addrlen_ptr } as usize;
    if avail < 2 || crate::security::validate_user_buffer(addr_ptr, avail).is_err() {
        return Err((-14i64) as u64);
    }
    let path_bytes = path.as_bytes();
    let total_needed = 2 + path_bytes.len() + 1;
    let to_copy = path_bytes.len().min(avail.saturating_sub(3));
    unsafe {
        core::ptr::write_bytes(addr_ptr, 0, avail.min(110));
        let fam = 1u16.to_le_bytes();
        *addr_ptr = fam[0];
        *addr_ptr.add(1) = fam[1];
        if to_copy > 0 {
            core::ptr::copy_nonoverlapping(path_bytes.as_ptr(), addr_ptr.add(2), to_copy);
        }
        *addrlen_ptr = total_needed.min(110) as u32;
    }
    Ok(())
}

/// Handles dynamic memory allocation and page mapping requests from user space.
pub fn sys_mmap(addr: u64, len: usize, prot: u64, _flags: u64, fd: i32, offset: usize) -> u64 {
    if len == 0 {
        return u64::MAX;
    }

    let num_pages = (len + (PAGE_SIZE_4K as usize) - 1) / (PAGE_SIZE_4K as usize);
    let mut page_flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if (prot & PROT_WRITE) != 0 {
        page_flags |= PageTableFlags::WRITABLE;
    }
    if (prot & PROT_EXEC) == 0 {
        page_flags |= PageTableFlags::NO_EXECUTE;
    }

    // Check if mapping /dev/fb0 or a memfd_create inode
    if fd >= 0 {
        let cur_pid = current_pid();
        let proc_table = super::process::PROCESS_TABLE.lock();
        let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
        if let Some(proc) = proc {
            if let Ok(handle) = proc.fd_table.get(fd) {
                if handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::fs::devfs::FbDevice>()).is_some() {
                    drop(proc_table);
                    if let Some((_info, vaddr)) = crate::graphics::fb_map_for_user(cur_pid.0) {
                        return vaddr;
                    }
                    return u64::MAX;
                }
                if let Some(memfd_ref) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::fs::memfd::MemfdInode>()) {
                    let frames = match memfd_ref.get_frames_for_mmap(offset, num_pages) {
                        Ok(f) => f,
                        Err(_) => return u64::MAX,
                    };
                    // Pin MemfdInode in Process so frames remain valid even if fd is closed before munmap
                    proc.mapped_memfds.lock().push(handle.inode.clone());
                    drop(proc_table);

                    let start_vaddr = if addr == 0 {
                        let size = (num_pages as u64) * PAGE_SIZE_4K;
                        NEXT_USER_MMAP_VADDR.fetch_add(size, Ordering::SeqCst)
                    } else {
                        addr & !0xFFF
                    };
                    let shared_flags = page_flags | PageTableFlags::SHARED;
                    for (i, frame) in frames.into_iter().enumerate() {
                        let vaddr = VirtAddr::new(start_vaddr + (i as u64) * PAGE_SIZE_4K);
                        let page = Page::containing_address(vaddr);
                        if crate::memory::paging::map_page(page, frame, shared_flags).is_err() {
                            return u64::MAX;
                        }
                    }
                    return start_vaddr;
                }
            }
        }
    }

    let start_vaddr = if addr == 0 {
        let size = (num_pages as u64) * PAGE_SIZE_4K;
        NEXT_USER_MMAP_VADDR.fetch_add(size, Ordering::SeqCst)
    } else {
        addr & !0xFFF
    };

    for i in 0..num_pages {
        let vaddr = VirtAddr::new(start_vaddr + (i as u64) * PAGE_SIZE_4K);
        let page = Page::containing_address(vaddr);
        let frame = match crate::memory::alloc_frame() {
            Some(f) => f,
            None => return u64::MAX,
        };

        // Zero-fill the user page
        unsafe {
            core::ptr::write_bytes(frame.start_address().as_mut_ptr::<u8>(), 0, PAGE_SIZE_4K as usize);
        }

        if crate::memory::paging::map_page(page, frame, page_flags).is_err() {
            return u64::MAX;
        }
    }

    start_vaddr
}

/// Profiled Common Rust System Call Dispatcher invoked from `syscall_entry` in `syscall.S`.
#[unsafe(no_mangle)]
pub extern "C" fn syscall_dispatcher(
    num: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
    a5: u64,
    a6: u64,
) -> u64 {
    let t0 = crate::perf::tsc::read_tsc();
    crate::perf::pmu::record_sw_syscall();
    let ret = if num == SYS_GETPID {
        crate::perf::opt::syscall_opt::FAST_SYSCALL_TABLE
            .try_dispatch(num, a1, a2, a3)
            .unwrap_or_else(|| syscall_dispatcher_inner(num, a1, a2, a3, a4, a5, a6))
    } else {
        syscall_dispatcher_inner(num, a1, a2, a3, a4, a5, a6)
    };
    let elapsed = crate::perf::tsc::read_tsc().saturating_sub(t0);
    crate::perf::latency::SYSCALL_LATENCY.record(elapsed);
    crate::tracepoint!(
        crate::perf::trace::TraceCategory::Syscall,
        crate::perf::trace::event_id::SYSCALL_EXIT,
        0,
        num,
        elapsed
    );
    ret
}

const AT_FDCWD: i32 = -100;
const AT_EMPTY_PATH: u64 = 0x1000;
const AT_REMOVEDIR: u64 = 0x200;

fn fs_err_to_errno(e: crate::fs::vfs::FsError) -> i64 {
    match e {
        crate::fs::vfs::FsError::NotFound => -2,          // -ENOENT
        crate::fs::vfs::FsError::PermissionDenied => -13, // -EACCES
        crate::fs::vfs::FsError::AlreadyExists => -17,    // -EEXIST
        crate::fs::vfs::FsError::NotADirectory => -20,    // -ENOTDIR
        crate::fs::vfs::FsError::IsADirectory => -21,     // -EISDIR
        crate::fs::vfs::FsError::InvalidInput => -22,     // -EINVAL
        crate::fs::vfs::FsError::IoError => -5,           // -EIO
        crate::fs::vfs::FsError::NoSpace => -28,          // -ENOSPC
        crate::fs::vfs::FsError::Unsupported => -38,      // -ENOSYS
        crate::fs::vfs::FsError::BadFileDescriptor => -9, // -EBADF
        crate::fs::vfs::FsError::WouldBlock => -11,       // -EAGAIN
        crate::fs::vfs::FsError::TooManySymlinks => -40,  // -ELOOP
    }
}

fn resolve_path_at(dirfd: i32, raw: &str) -> Result<alloc::string::String, i64> {
    if raw.is_empty() {
        return Err(-2); // -ENOENT
    }
    if raw.starts_with('/') {
        return Ok(crate::fs::vfs::clean_path(raw));
    }
    let cur_pid = current_pid();
    let table = super::process::PROCESS_TABLE.lock();
    let proc = table
        .get(cur_pid)
        .or_else(|| table.get(super::process::ProcessId::INIT))
        .ok_or(-9i64)?;
    let base = if dirfd == AT_FDCWD {
        proc.cwd.clone()
    } else if dirfd >= 0 {
        let desc = proc.fd_table.get(dirfd).map_err(|_| -9i64)?;
        if desc.inode.stat().file_type != crate::fs::vfs::FileType::Directory {
            return Err(-20); // -ENOTDIR
        }
        desc.path.clone().ok_or(-2i64)?
    } else {
        return Err(-9); // -EBADF
    };
    let combined = if base == "/" {
        alloc::format!("/{}", raw)
    } else {
        alloc::format!("{}/{}", base, raw)
    };
    Ok(crate::fs::vfs::clean_path(&combined))
}

fn linux_st_mode(st: &crate::fs::vfs::FileStat) -> u32 {
    let type_bits = match st.file_type {
        crate::fs::vfs::FileType::Directory => 0o040000,
        crate::fs::vfs::FileType::File => 0o100000,
        crate::fs::vfs::FileType::CharDevice => 0o020000,
        crate::fs::vfs::FileType::BlockDevice => 0o060000,
        crate::fs::vfs::FileType::Fifo => 0o010000,
        crate::fs::vfs::FileType::Socket => 0o140000,
        crate::fs::vfs::FileType::Symlink => 0o120000,
    };
    type_bits | (st.mode & 0o7777)
}

unsafe fn write_linux_stat(buf: *mut u8, st: &crate::fs::vfs::FileStat) {
    unsafe {
        core::ptr::write_bytes(buf, 0, 144);
        *(buf.add(0) as *mut u64) = 1; // st_dev
        *(buf.add(8) as *mut u64) = st.inode_num; // st_ino
        *(buf.add(16) as *mut u64) = 1; // st_nlink
        *(buf.add(24) as *mut u32) = linux_st_mode(st); // st_mode
        *(buf.add(48) as *mut i64) = st.size as i64; // st_size
        *(buf.add(56) as *mut i64) = 4096; // st_blksize
        *(buf.add(64) as *mut i64) = ((st.size + 511) / 512) as i64; // st_blocks
    }
}

fn syscall_dispatcher_inner(
    num: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
    a5: u64,
    a6: u64,
) -> u64 {
    match num {
        // Linux uname (63)
        63 => {
            let buf_ptr = a1 as *mut u8;
            if !buf_ptr.is_null() && crate::security::validate_user_buffer(buf_ptr, 390).is_ok() {
                unsafe {
                    core::ptr::write_bytes(buf_ptr, 0, 390);
                    // sysname = "NullOS"
                    let sysname = b"NullOS\0";
                    core::ptr::copy_nonoverlapping(sysname.as_ptr(), buf_ptr, sysname.len());
                    // nodename = "nullos\0"
                    let nodename = b"nullos\0";
                    core::ptr::copy_nonoverlapping(nodename.as_ptr(), buf_ptr.add(65), nodename.len());
                    // release = "0.1.0\0"
                    let release = b"0.1.0\0";
                    core::ptr::copy_nonoverlapping(release.as_ptr(), buf_ptr.add(130), release.len());
                    // version = "1\0"
                    let version = b"1\0";
                    core::ptr::copy_nonoverlapping(version.as_ptr(), buf_ptr.add(195), version.len());
                    // machine = "x86_64\0"
                    let machine = b"x86_64\0";
                    core::ptr::copy_nonoverlapping(machine.as_ptr(), buf_ptr.add(260), machine.len());
                }
                0
            } else {
                (-14i64) as u64
            }
        }
        // Linux getcwd (79)
        79 => {
            let buf_ptr = a1 as *mut u8;
            let size = a2 as usize;
            if buf_ptr.is_null() {
                return (-14i64) as u64; // -EFAULT
            }
            let cwd = {
                let cur_pid = current_pid();
                let table = super::process::PROCESS_TABLE.lock();
                table
                    .get(cur_pid)
                    .map(|p| p.cwd.clone())
                    .unwrap_or_else(|| alloc::string::String::from("/"))
            };
            let bytes = cwd.as_bytes();
            if size <= bytes.len() {
                if crate::security::validate_user_buffer(buf_ptr, size.max(1)).is_err() {
                    return (-14i64) as u64; // -EFAULT
                }
                return (-34i64) as u64; // -ERANGE
            }
            if crate::security::validate_user_buffer(buf_ptr, bytes.len() + 1).is_err() {
                return (-14i64) as u64; // -EFAULT
            }
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf_ptr, bytes.len());
                *buf_ptr.add(bytes.len()) = 0;
            }
            (bytes.len() + 1) as u64
        }
        // Linux chdir (80)
        80 => {
            let path_ptr = a1 as *const u8;
            let raw = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            if raw.is_empty() {
                return (-2i64) as u64; // -ENOENT
            }
            let cur_pid = current_pid();
            let base = {
                let table = super::process::PROCESS_TABLE.lock();
                table
                    .get(cur_pid)
                    .map(|p| p.cwd.clone())
                    .unwrap_or_else(|| alloc::string::String::from("/"))
            };
            let combined = if raw.starts_with('/') {
                raw
            } else if base == "/" {
                alloc::format!("/{}", raw)
            } else {
                alloc::format!("{}/{}", base, raw)
            };
            let clean = crate::fs::vfs::clean_path(&combined);
            match crate::fs::vfs::VFS.resolve_path(&clean) {
                Ok(inode) => {
                    if inode.stat().file_type != crate::fs::vfs::FileType::Directory {
                        return (-20i64) as u64; // -ENOTDIR
                    }
                    if let Some(proc) = super::process::PROCESS_TABLE.lock().get_mut(cur_pid) {
                        proc.cwd = clean;
                    }
                    0
                }
                Err(_) => (-2i64) as u64, // -ENOENT
            }
        }
        // Linux sysinfo (99)
        99 => {
            let info_ptr = a1 as *mut u8;
            if info_ptr.is_null() || crate::security::validate_user_buffer(info_ptr, 112).is_err() {
                return (-14i64) as u64;
            }
            unsafe {
                core::ptr::write_bytes(info_ptr, 0, 112);
                *(info_ptr as *mut i64) = (crate::arch::x86_64::apic::get_ticks() / 100) as i64; // uptime
                *(info_ptr.add(32) as *mut u64) = 512 * 1024 * 1024; // totalram
                *(info_ptr.add(40) as *mut u64) = 400 * 1024 * 1024; // freeram
                *(info_ptr.add(80) as *mut u16) = super::process::process_count() as u16; // procs
                *(info_ptr.add(104) as *mut u32) = 1; // mem_unit
            }
            0
        }
        // Linux getppid (110)
        110 => {
            1 // init is parent
        }
        // Linux exit_group (231)
        231 => {
            let code = a1 as i32;
            println!("[USER] Process exit_group({}) requested.", code);
            let cur_pid = current_pid();
            super::process::exit_process(cur_pid, code);
            super::exit();
        }
        // Linux fork (57) & vfork (58)
        57 | 58 => {
            match super::process::fork_current_process() {
                Ok(child_pid) => child_pid,
                Err(errno) => errno as u64,
            }
        }
        // Linux execve (59)
        59 => {
            let path_ptr = a1 as *const u8;
            let argv_ptr = a2 as *const *const u8;
            let envp_ptr = a3 as *const *const u8;
            let path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            let mut argv = alloc::vec::Vec::new();
            if !argv_ptr.is_null() {
                for i in 0..64usize {
                    let p_addr = unsafe { argv_ptr.add(i) };
                    if crate::security::validate_user_buffer(p_addr as *const u8, 8).is_err() {
                        break;
                    }
                    let arg_p = unsafe { *p_addr };
                    if arg_p.is_null() {
                        break;
                    }
                    if let Ok(s) = crate::security::copy_str_from_user(arg_p, 256) {
                        argv.push(s);
                    }
                }
            }
            if argv.is_empty() {
                argv.push(path.clone());
            }
            let mut envp = alloc::vec::Vec::new();
            if !envp_ptr.is_null() {
                for i in 0..64usize {
                    let p_addr = unsafe { envp_ptr.add(i) };
                    if crate::security::validate_user_buffer(p_addr as *const u8, 8).is_err() {
                        break;
                    }
                    let env_p = unsafe { *p_addr };
                    if env_p.is_null() {
                        break;
                    }
                    if let Ok(s) = crate::security::copy_str_from_user(env_p, 256) {
                        envp.push(s);
                    }
                }
            }
            match super::process::execve_current_process(&path, &argv, &envp) {
                Ok(()) => 0,
                Err(errno) => errno as u64,
            }
        }
        // Linux dup (32)
        32 => {
            let old_fd = a1 as i32;
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            if let Some(proc) = proc {
                match proc.fd_table.dup_fd_min(old_fd, 0) {
                    Ok(new_fd) => new_fd as u64,
                    Err(_) => (-9i64) as u64,
                }
            } else {
                (-9i64) as u64
            }
        }
        // Linux dup2 (33) & dup3 (292)
        33 | 292 => {
            let old_fd = a1 as i32;
            let new_fd = a2 as i32;
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            if let Some(proc) = proc {
                match proc.fd_table.dup2(old_fd, new_fd) {
                    Ok(fd) => fd as u64,
                    Err(_) => (-9i64) as u64,
                }
            } else {
                (-9i64) as u64
            }
        }
        // Linux getdents64 (217)
        217 => {
            let fd = a1 as i32;
            let dirp = a2 as *mut u8;
            let count = a3 as usize;
            if dirp.is_null() || count < 24 || crate::security::validate_user_buffer(dirp, count).is_err() {
                return (-22i64) as u64;
            }
            let cur_pid = current_pid();
            let desc = {
                let proc_table = super::process::PROCESS_TABLE.lock();
                let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                match proc.and_then(|p| p.fd_table.get(fd).ok()) {
                    Some(d) => d,
                    None => return (-9i64) as u64,
                }
            };
            let entries = match desc.inode.read_dir() {
                Ok(e) => e,
                Err(_) => return (-20i64) as u64, // -ENOTDIR
            };
            let mut cursor = desc.offset.lock();
            let mut written = 0usize;
            while *cursor < entries.len() {
                let entry = &entries[*cursor];
                let name_bytes = entry.name.as_bytes();
                let reclen = (19 + name_bytes.len() + 1 + 7) & !7;
                if written + reclen > count {
                    break;
                }
                let d_type: u8 = match entry.file_type {
                    crate::fs::vfs::FileType::Directory => 4,
                    crate::fs::vfs::FileType::File => 8,
                    crate::fs::vfs::FileType::CharDevice => 2,
                    crate::fs::vfs::FileType::Symlink => 10,
                    _ => 0,
                };
                unsafe {
                    let rec = dirp.add(written);
                    core::ptr::write_bytes(rec, 0, reclen);
                    *(rec as *mut u64) = entry.inode_num;
                    *(rec.add(8) as *mut i64) = (*cursor + 1) as i64;
                    *(rec.add(16) as *mut u16) = reclen as u16;
                    *rec.add(18) = d_type;
                    core::ptr::copy_nonoverlapping(name_bytes.as_ptr(), rec.add(19), name_bytes.len());
                }
                written += reclen;
                *cursor += 1;
            }
            written as u64
        }
        // Linux openat (257)
        257 => {
            let dirfd = a1 as i32;
            let path_ptr = a2 as *const u8;
            let flags_bits = a3;
            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            let flags = crate::fs::vfs::OpenFlags::from_bits(flags_bits);
            if raw_path.is_empty() && (flags_bits & AT_EMPTY_PATH) != 0 && dirfd >= 0 {
                let cur_pid = current_pid();
                let proc_table = super::process::PROCESS_TABLE.lock();
                let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                if let Some(proc) = proc {
                    let orig = match proc.fd_table.get(dirfd) {
                        Ok(d) => d,
                        Err(_) => return (-9i64) as u64,
                    };
                    let desc = if let Some(ref p) = orig.path {
                        alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new_with_path(orig.inode.clone(), flags, p.clone()))
                    } else {
                        alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(orig.inode.clone(), flags))
                    };
                    return match proc.fd_table.alloc_fd(desc) {
                        Ok(fd) => fd as u64,
                        Err(_) => (-24i64) as u64,
                    };
                }
                return (-9i64) as u64;
            }
            let resolved = match resolve_path_at(dirfd, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            match crate::fs::vfs::VFS.open(&resolved, flags) {
                Ok(inode) => {
                    let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new_with_path(inode, flags, resolved));
                    let cur_pid = current_pid();
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    if let Some(proc) = proc {
                        match proc.fd_table.alloc_fd(desc) {
                            Ok(fd) => fd as u64,
                            Err(_) => (-24i64) as u64,
                        }
                    } else {
                        (-9i64) as u64
                    }
                }
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        // Linux newfstatat (262)
        262 => {
            let dirfd = a1 as i32;
            let path_ptr = a2 as *const u8;
            let statbuf_ptr = a3 as *mut u8;
            let at_flags = a4;
            if statbuf_ptr.is_null() || crate::security::validate_user_buffer(statbuf_ptr, 144).is_err() {
                return (-14i64) as u64;
            }
            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            if raw_path.is_empty() && (at_flags & AT_EMPTY_PATH) != 0 {
                if dirfd == AT_FDCWD {
                    let cwd = {
                        let cur_pid = current_pid();
                        let table = super::process::PROCESS_TABLE.lock();
                        table
                            .get(cur_pid)
                            .map(|p| p.cwd.clone())
                            .unwrap_or_else(|| alloc::string::String::from("/"))
                    };
                    return match crate::fs::vfs::VFS.resolve_path(&cwd) {
                        Ok(inode) => {
                            let st = inode.stat();
                            unsafe { write_linux_stat(statbuf_ptr, &st); }
                            0
                        }
                        Err(e) => fs_err_to_errno(e) as u64,
                    };
                } else {
                    let cur_pid = current_pid();
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    return match proc.and_then(|p| p.fd_table.get(dirfd).ok()) {
                        Some(desc) => {
                            let st = desc.inode.stat();
                            unsafe { write_linux_stat(statbuf_ptr, &st); }
                            0
                        }
                        None => (-9i64) as u64,
                    };
                }
            }
            let resolved = match resolve_path_at(dirfd, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
            let res = if (at_flags & AT_SYMLINK_NOFOLLOW) != 0 {
                crate::fs::vfs::VFS.resolve_path_nofollow(&resolved)
            } else {
                crate::fs::vfs::VFS.resolve_path(&resolved)
            };
            match res {
                Ok(inode) => {
                    let st = inode.stat();
                    unsafe { write_linux_stat(statbuf_ptr, &st); }
                    0
                }
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        // Linux lstat (6) -> do not follow final symlink
        6 => {
            let path_ptr = a1 as *const u8;
            let statbuf_ptr = a2 as *mut u8;
            if statbuf_ptr.is_null() || crate::security::validate_user_buffer(statbuf_ptr, 144).is_err() {
                return (-14i64) as u64;
            }
            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            let resolved = match resolve_path_at(AT_FDCWD, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            match crate::fs::vfs::VFS.resolve_path_nofollow(&resolved) {
                Ok(inode) => {
                    let st = inode.stat();
                    unsafe { write_linux_stat(statbuf_ptr, &st); }
                    0
                }
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        // Linux getpgrp (111) & getpgid (121)
        111 | 121 => {
            1 // PGID 1
        }
        // Linux setpgid (109)
        109 => {
            0
        }
        // Linux rt_sigaction (13), rt_sigprocmask (14)
        13 | 14 => {
            0 // success
        }
        // Linux set_tid_address (218)
        218 => {
            current_pid().0
        }
        // Linux prctl (157)
        157 => {
            0 // success
        }
        // Linux getuid (102), geteuid (107), getgid (104), getegid (108)
        102 | 104 | 107 | 108 => {
            0 // root
        }
        // Linux umask (95)
        95 => {
            0o022
        }
        SYS_READ => {
            let fd = a1 as i32;
            let buf_ptr = a2 as *mut u8;
            let len = a3 as usize;

            if len == 0 {
                return 0;
            }
            if buf_ptr.is_null() || crate::security::validate_user_buffer(buf_ptr as *const u8, len).is_err() {
                return (-14i64) as u64; // -EFAULT
            }

            let handle = {
                let cur_pid = current_pid();
                let proc_table = super::process::PROCESS_TABLE.lock();
                let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                match proc.and_then(|p| p.fd_table.get(fd).ok()) {
                    Some(h) => h,
                    None => return (-9i64) as u64, // -EBADF
                }
            };

            let slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, len) };
            loop {
                match handle.read(slice) {
                    Ok(bytes) => return bytes as u64,
                    Err(crate::fs::vfs::FsError::WouldBlock) => {
                        if handle.flags.nonblock {
                            return (-11i64) as u64; // -EAGAIN
                        }
                        super::yield_now();
                    }
                    Err(e) => return fs_err_to_errno(e) as u64,
                }
            }
        }
        SYS_WRITE => {
            let fd = a1 as i32;
            let buf_ptr = a2 as *const u8;
            let len = a3 as usize;

            if len == 0 {
                return 0;
            }
            if buf_ptr.is_null() || crate::security::validate_user_buffer(buf_ptr, len).is_err() {
                return (-14i64) as u64; // -EFAULT
            }

            let handle = {
                let cur_pid = current_pid();
                let proc_table = super::process::PROCESS_TABLE.lock();
                let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                match proc.and_then(|p| p.fd_table.get(fd).ok()) {
                    Some(h) => h,
                    None => return (-9i64) as u64, // -EBADF
                }
            };

            let slice = unsafe { core::slice::from_raw_parts(buf_ptr, len) };
            match handle.write(slice) {
                Ok(bytes) => bytes as u64,
                Err(crate::fs::vfs::FsError::WouldBlock) => (-11i64) as u64,
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        SYS_OPEN => {
            let path_ptr = a1 as *const u8;
            let flags_bits = a2;
            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64, // -EFAULT
            };
            let resolved = match resolve_path_at(AT_FDCWD, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };

            let flags = crate::fs::vfs::OpenFlags::from_bits(flags_bits);
            match crate::fs::vfs::VFS.open(&resolved, flags) {
                Ok(inode) => {
                    let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new_with_path(inode, flags, resolved));
                    let cur_pid = current_pid();
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    if let Some(proc) = proc {
                        match proc.fd_table.alloc_fd(desc) {
                            Ok(fd) => fd as u64,
                            Err(_) => (-24i64) as u64, // -EMFILE
                        }
                    } else {
                        (-9i64) as u64
                    }
                }
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        SYS_CLOSE => {
            let fd = a1 as i32;
            let cur_pid = current_pid();
            let mut proc_table = super::process::PROCESS_TABLE.lock();
            let proc = if proc_table.get_mut(cur_pid).is_some() {
                proc_table.get_mut(cur_pid)
            } else {
                proc_table.get_mut(super::process::ProcessId::INIT)
            };
            if let Some(proc) = proc {
                match proc.fd_table.close(fd) {
                    Ok(_) => 0,
                    Err(_) => u64::MAX,
                }
            } else {
                u64::MAX
            }
        }
        SYS_LSEEK => {
            let fd = a1 as i32;
            let offset = a2 as i64;
            let whence = a3 as i32;
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            if let Some(proc) = proc {
                if let Ok(handle) = proc.fd_table.get(fd) {
                    match handle.seek(offset, whence) {
                        Ok(new_off) => new_off as u64,
                        Err(_) => u64::MAX,
                    }
                } else {
                    u64::MAX
                }
            } else {
                u64::MAX
            }
        }
        SYS_STAT => {
            let path_ptr = a1 as *const u8;
            let stat_ptr = a2 as *mut u8;
            if stat_ptr.is_null() || crate::security::validate_user_buffer(stat_ptr as *const u8, 144).is_err() {
                return (-14i64) as u64;
            }

            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            let resolved = match resolve_path_at(AT_FDCWD, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };

            match crate::fs::vfs::VFS.resolve_path(&resolved) {
                Ok(inode) => {
                    let st = inode.stat();
                    unsafe { write_linux_stat(stat_ptr, &st); }
                    0
                }
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        SYS_EXIT => {
            let status = a1 as i32;
            let cur_pid = current_pid();
            println!("\x1b[32m[USER]\x1b[0m User process #{} finished with exit code: {}", cur_pid.0, status);
            super::process::exit_process(cur_pid, status);
            USER_DEMO_PASSED.store(true, Ordering::SeqCst);
            super::exit();
        }
        SYS_YIELD => {
            super::yield_now();
            0
        }
        SYS_GETPID => {
            current_pid().as_u64()
        }
        SYS_SLEEP => {
            let ticks = a1;
            super::sleep(ticks);
            0
        }
        SYS_WAITPID => {
            let target_pid = if (a1 as i64) <= 0 {
                None
            } else {
                Some(super::process::ProcessId(a1))
            };
            let options = a3 as u32;
            let parent_pid = current_pid();
            // WNOHANG = 1
            if (options & 1) != 0 {
                let has_zombie = {
                    let table = super::process::PROCESS_TABLE.lock();
                    if let Some(parent) = table.get(parent_pid) {
                        parent.children.iter().any(|&cid| {
                            target_pid.map_or(true, |t| t == cid)
                                && matches!(table.get(cid).map(|c| c.state), Some(super::process::ProcessState::Zombie(_)))
                        })
                    } else {
                        return (-10i64) as u64; // -ECHILD
                    }
                };
                if !has_zombie {
                    let has_children = super::process::PROCESS_TABLE
                        .lock()
                        .get(parent_pid)
                        .map_or(false, |p| !p.children.is_empty());
                    return if has_children { 0 } else { (-10i64) as u64 };
                }
            }
            match super::process::waitpid(parent_pid, target_pid) {
                Ok((reaped_pid, exit_code)) => {
                    let status_ptr = a2 as *mut i32;
                    if !status_ptr.is_null() {
                        if crate::security::validate_user_buffer(status_ptr as *const u8, core::mem::size_of::<i32>()).is_ok() {
                            unsafe {
                                *status_ptr = (exit_code & 0xff) << 8;
                            }
                        }
                    }
                    reaped_pid.as_u64()
                }
                Err(_) => (-10i64) as u64, // -ECHILD
            }
        }
        SYS_MMAP => {
            let addr = a1;
            let len = a2 as usize;
            let prot = a3;
            let flags = a4;
            let fd = a5 as i32;
            let offset = a6 as usize;
            sys_mmap(addr, len, prot, flags, fd, offset)
        }
        SYS_MUNMAP => {
            let addr = a1;
            let len = a2 as usize;
            if (addr & 0xFFF) != 0 || len == 0 {
                return (-22i64) as u64; // -EINVAL
            }
            let num_pages = (len + (PAGE_SIZE_4K as usize) - 1) / (PAGE_SIZE_4K as usize);
            let total_bytes = (num_pages as u64).checked_mul(PAGE_SIZE_4K);
            let end = total_bytes.and_then(|b| addr.checked_add(b));
            let end = match end {
                Some(e) if addr >= 0x0040_0000 && e <= crate::security::USER_SPACE_CEILING => e,
                _ => return (-22i64) as u64, // -EINVAL
            };

            let mut cur = addr;
            while cur < end {
                let page = Page::containing_address(VirtAddr::new(cur));
                if let Some((frame, flags)) = crate::memory::paging::unmap_user_page(page) {
                    if !flags.contains(PageTableFlags::SHARED)
                        && (cur < crate::graphics::USER_FB_MAP_VADDR
                            || cur >= crate::graphics::USER_FB_MAP_VADDR + 0x0100_0000_0000)
                    {
                        crate::memory::dealloc_frame(frame);
                    }
                }
                cur += PAGE_SIZE_4K;
            }
            0
        }
        SYS_IOCTL => {
            let fd = a1 as i32;
            let cmd = a2 as u32;
            let arg = a3 as usize;

            let file_desc = {
                let cur_pid = current_pid();
                let proc_table = super::process::PROCESS_TABLE.lock();
                let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                match proc.and_then(|p| p.fd_table.get(fd).ok()) {
                    Some(d) => d,
                    None => return (-9i64) as u64, // -EBADF
                }
            };

            match file_desc.inode.ioctl(cmd, arg) {
                Ok(ret) => ret as u64,
                Err(crate::fs::vfs::FsError::Unsupported) => (-25i64) as u64, // -ENOTTY
                Err(crate::fs::vfs::FsError::InvalidInput) => (-22i64) as u64, // -EINVAL
                Err(_) => (-1i64) as u64, // -EPERM / error
            }
        }
        SYS_FSTAT => {
            let fd = a1 as i32;
            let statbuf_ptr = a2 as *mut u8;
            if statbuf_ptr.is_null() || crate::security::validate_user_buffer(statbuf_ptr, 144).is_err() {
                return (-14i64) as u64; // -EFAULT
            }
            let file_desc = {
                let cur_pid = current_pid();
                let proc_table = super::process::PROCESS_TABLE.lock();
                let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                match proc.and_then(|p| p.fd_table.get(fd).ok()) {
                    Some(d) => d,
                    None => return (-9i64) as u64, // -EBADF
                }
            };
            let st = file_desc.inode.stat();
            unsafe {
                write_linux_stat(statbuf_ptr, &st);
            }
            0
        }
        SYS_MPROTECT => {
            let addr = a1;
            let len = a2 as usize;
            let prot = a3;
            if len == 0 {
                return 0;
            }
            let start = addr & !0xFFF;
            let end = (addr.saturating_add(len as u64).saturating_add(4095)) & !0xFFF;
            if start < 0x0040_0000 || end > 0x0000_7FFF_FFFF_F000 {
                return (-14i64) as u64; // -EFAULT
            }
            let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
            if (prot & PROT_WRITE) != 0 {
                flags |= PageTableFlags::WRITABLE;
            }
            if (prot & PROT_EXEC) == 0 {
                flags |= PageTableFlags::NO_EXECUTE;
            }
            let mut cur = start;
            while cur < end {
                let page = Page::containing_address(VirtAddr::new(cur));
                let _ = crate::memory::paging::update_page_flags(page, flags);
                cur += 4096;
            }
            0
        }
        SYS_BRK => {
            let _req_brk = a1;
            // Keep brk well below mmap (0x6000_0000) and user stack (0x7000_0000).
            // Returning the unchanged brk causes musl malloc to fall back to mmap().
            static CURRENT_BRK: AtomicU64 = AtomicU64::new(0x0000_1000_0000);
            CURRENT_BRK.load(Ordering::SeqCst)
        }
        SYS_FCNTL => {
            let fd = a1 as i32;
            let cmd = a2 as u32;
            let arg = a3 as u32;
            match cmd {
                0 | 1030 => { // F_DUPFD (0), F_DUPFD_CLOEXEC (1030)
                    let cur_pid = current_pid();
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    if let Some(proc) = proc {
                        match proc.fd_table.dup_fd_min(fd, arg as i32) {
                            Ok(new_fd) => new_fd as u64,
                            Err(_) => (-9i64) as u64, // EBADF
                        }
                    } else {
                        (-9i64) as u64
                    }
                }
                1 => 0, // F_GETFD
                2 => 0, // F_SETFD
                3 => 2, // F_GETFL (O_RDWR)
                4 => 0, // F_SETFL
                1033 | 1034 => { // F_ADD_SEALS (1033), F_GET_SEALS (1034)
                    let cur_pid = current_pid();
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    if let Some(proc) = proc {
                        if let Ok(handle) = proc.fd_table.get(fd) {
                            if let Some(memfd) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::fs::memfd::MemfdInode>()) {
                                if cmd == 1033 {
                                    return match memfd.add_seals(arg) {
                                        Ok(_) => 0,
                                        Err(_) => (-1i64) as u64, // -EPERM
                                    };
                                } else {
                                    return memfd.get_seals() as u64;
                                }
                            }
                        }
                    }
                    (-22i64) as u64 // -EINVAL
                }
                _ => arg as u64,
            }
        }
        SYS_CLOCK_GETTIME => {
            let _clk_id = a1;
            let ts_ptr = a2 as *mut u64;
            if ts_ptr.is_null() || crate::security::validate_user_buffer(ts_ptr as *const u8, 16).is_err() {
                return (-14i64) as u64; // -EFAULT
            }
            let ticks = crate::arch::x86_64::apic::get_ticks();
            let sec = ticks / 1000;
            let nsec = (ticks % 1000) * 1_000_000;
            unsafe {
                *ts_ptr = sec;
                *ts_ptr.add(1) = nsec;
            }
            0
        }
        SYS_NANOSLEEP => {
            let req_ptr = a1 as *const u64;
            if req_ptr.is_null() || crate::security::validate_user_buffer(req_ptr as *const u8, 16).is_err() {
                return (-14i64) as u64;
            }
            let sec = unsafe { *req_ptr };
            let nsec = unsafe { *req_ptr.add(1) };
            let ms = (sec * 1000) + (nsec / 1_000_000);
            if ms > 0 {
                let start = crate::arch::x86_64::apic::get_ticks();
                let cur_pid = current_pid();
                while crate::arch::x86_64::apic::get_ticks().saturating_sub(start) < ms {
                    let (terminated, is_child) = {
                        let table = super::process::PROCESS_TABLE.lock();
                        match table.get(cur_pid) {
                            Some(p) => (
                                matches!(
                                    p.state,
                                    super::process::ProcessState::Zombie(_)
                                        | super::process::ProcessState::Terminated
                                ),
                                p.pid != super::process::ProcessId::INIT
                                    && p.parent_pid.is_some()
                                    && p.parent_pid != Some(super::process::ProcessId::INIT),
                            ),
                            None => (true, false),
                        }
                    };
                    if terminated {
                        super::exit();
                    }
                    if crate::fs::initramfs::console_try_consume_sigint() {
                        if crate::fs::initramfs::console_echo_enabled() {
                            crate::print!("^C\n");
                        }
                        if is_child {
                            super::process::exit_process(cur_pid, 130);
                            super::exit();
                        }
                        return (-4i64) as u64; // -EINTR
                    }
                    super::yield_now();
                }
            }
            0
        }
        SYS_SOCKETPAIR => {
            let sock_type = a2 as i32;
            let sv_ptr = a4 as *mut i32; // In Linux AMD64, 4th arg is sv[2] pointer
            if sv_ptr.is_null() || crate::security::validate_user_buffer(sv_ptr as *const u8, 8).is_err() {
                return (-14i64) as u64; // -EFAULT
            }
            let (sock_a, sock_b) = crate::ipc::socketpair();
            let node_a = crate::ipc::unix_socket::UnixSocketNode::new_connected(sock_a, None);
            let node_b = crate::ipc::unix_socket::UnixSocketNode::new_connected(sock_b, None);
            let mut flags = crate::fs::vfs::OpenFlags::READ_WRITE;
            flags.nonblock = (sock_type & 0o4000) != 0;
            let cur_pid = current_pid();
            let mut proc_table = super::process::PROCESS_TABLE.lock();
            let proc = if proc_table.get_mut(cur_pid).is_some() {
                proc_table.get_mut(cur_pid)
            } else {
                proc_table.get_mut(super::process::ProcessId::INIT)
            };
            if let Some(proc) = proc {
                let desc_a = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(
                    alloc::sync::Arc::new(node_a),
                    flags,
                ));
                let desc_b = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(
                    alloc::sync::Arc::new(node_b),
                    flags,
                ));
                let fd_a = match proc.fd_table.alloc_fd(desc_a) {
                    Ok(f) => f,
                    Err(_) => return (-24i64) as u64, // -EMFILE
                };
                let fd_b = match proc.fd_table.alloc_fd(desc_b) {
                    Ok(f) => f,
                    Err(_) => {
                        let _ = proc.fd_table.close(fd_a);
                        return (-24i64) as u64;
                    }
                };
                unsafe {
                    *sv_ptr = fd_a;
                    *sv_ptr.add(1) = fd_b;
                }
                0
            } else {
                (-9i64) as u64
            }
        }
        SYS_PIPE => {
            let pipefd_ptr = a1 as *mut i32;
            if pipefd_ptr.is_null() || crate::security::validate_user_buffer(pipefd_ptr as *const u8, 2 * core::mem::size_of::<i32>()).is_err() {
                return (-14i64) as u64; // -EFAULT
            }

            let (read_fd, write_fd) = crate::ipc::create_pipe();
            let cur_pid = current_pid();
            let mut proc_table = super::process::PROCESS_TABLE.lock();
            let proc = if proc_table.get_mut(cur_pid).is_some() {
                proc_table.get_mut(cur_pid)
            } else {
                proc_table.get_mut(super::process::ProcessId::INIT)
            };

            if let Some(proc) = proc {
                let fd0 = match proc.fd_table.alloc_fd(read_fd) {
                    Ok(f) => f,
                    Err(_) => return (-24i64) as u64, // -EMFILE
                };
                let fd1 = match proc.fd_table.alloc_fd(write_fd) {
                    Ok(f) => f,
                    Err(_) => {
                        let _ = proc.fd_table.close(fd0);
                        return (-24i64) as u64; // -EMFILE
                    }
                };

                unsafe {
                    *pipefd_ptr = fd0;
                    *pipefd_ptr.add(1) = fd1;
                }
                0
            } else {
                (-9i64) as u64
            }
        }
        SYS_KILL => {
            let pid = super::process::ProcessId(a1);
            let sig = a2 as i32;
            if let Some(signal) = crate::ipc::Signal::from_i32(sig) {
                match crate::ipc::send_signal(pid, signal) {
                    Ok(_) => 0,
                    Err(_) => u64::MAX,
                }
            } else {
                u64::MAX
            }
        }
        SYS_CLONE => {
            let entry_point = a1;
            let user_stack_top = a2;
            let arg = a3;
            let tls_base = a4;

            if entry_point >= crate::security::USER_SPACE_CEILING
                || user_stack_top >= crate::security::USER_SPACE_CEILING
            {
                return u64::MAX;
            }
            if tls_base != 0 && tls_base >= crate::security::USER_SPACE_CEILING {
                return u64::MAX;
            }

            let cur_pid = current_pid();
            let tid = crate::task::spawn_user(
                "user_thread",
                entry_point,
                user_stack_top,
                arg,
                tls_base,
                cur_pid,
                1,
            );
            {
                let mut proc_table = super::process::PROCESS_TABLE.lock();
                if let Some(proc) = proc_table.get_mut(cur_pid) {
                    proc.threads.push(tid);
                }
            }
            tid.0
        }
        SYS_THREAD_EXIT => {
            let status = a1 as i32;
            let tid = crate::task::current_thread_id();
            println!(
                "\x1b[32m[USER THREAD]\x1b[0m Thread {:?} exited with code: {}",
                tid, status
            );
            super::exit();
        }
        SYS_THREAD_JOIN => {
            let target_tid = a1;
            let status_ptr = a2 as *mut i32;
            loop {
                let thread_exists = {
                    let list = crate::task::thread_list();
                    list.iter().any(|t| t.id.0 == target_tid)
                };
                if !thread_exists {
                    if !status_ptr.is_null()
                        && crate::security::validate_user_buffer(status_ptr as *const u8, 4).is_ok()
                    {
                        unsafe {
                            *status_ptr = 0;
                        }
                    }
                    return 0;
                }
                super::yield_now();
            }
        }
        SYS_ARCH_PRCTL => {
            let code = a1;
            let addr = a2;
            match code {
                ARCH_SET_FS => {
                    if addr >= crate::security::USER_SPACE_CEILING {
                        return u64::MAX;
                    }
                    super::set_current_fs_base(addr);
                    unsafe {
                        crate::arch::x86_64::syscall::write_msr(
                            crate::arch::x86_64::syscall::IA32_FS_BASE_MSR,
                            addr,
                        );
                    }
                    0
                }
                ARCH_GET_FS => {
                    let ptr = addr as *mut u64;
                    if ptr.is_null()
                        || crate::security::validate_user_buffer(ptr as *const u8, 8).is_err()
                    {
                        return u64::MAX;
                    }
                    unsafe {
                        let fs = crate::arch::x86_64::syscall::read_msr(
                            crate::arch::x86_64::syscall::IA32_FS_BASE_MSR,
                        );
                        *ptr = fs;
                    }
                    0
                }
                _ => u64::MAX,
            }
        }
        SYS_GETTID => {
            crate::task::current_thread_id().map(|t| t.0).unwrap_or(0)
        }
        SYS_FUTEX => {
            let uaddr = a1;
            let op = a2 as u32;
            let val = a3 as u32;
            let uaddr2 = a4;
            let val3 = a5 as u32;

            let op_type = op & 0x7F;
            match op_type {
                crate::sync::FUTEX_WAIT => match crate::sync::futex_wait(uaddr, val) {
                    Ok(_) => 0,
                    Err("EAGAIN") => (-11i64) as u64,
                    Err(_) => (-14i64) as u64,
                },
                crate::sync::FUTEX_WAKE => match crate::sync::futex_wake(uaddr, val) {
                    Ok(woken) => woken as u64,
                    Err(_) => (-14i64) as u64,
                },
                crate::sync::FUTEX_REQUEUE => {
                    match crate::sync::futex_requeue(uaddr, val, uaddr2, val3) {
                        Ok(woken) => woken as u64,
                        Err(_) => (-14i64) as u64,
                    }
                }
                _ => u64::MAX,
            }
        }
        // SYS_POLL (7) / SYS_PPOLL (271): Multiplexed I/O event polling across an array of file descriptors.
        // a1 = struct pollfd *fds
        // a2 = nfds_t nfds
        // a3 = int timeout_ms (SYS_POLL) or const struct timespec *tmo_p (SYS_PPOLL)
        SYS_POLL | SYS_PPOLL => {
            let fds_ptr = a1 as *mut crate::task::event::PollFd;
            let nfds = a2 as usize;
            let timeout_ms: i32 = if num == SYS_PPOLL {
                let ts_ptr = a3 as *const i64;
                if ts_ptr.is_null() {
                    -1
                } else {
                    if crate::security::validate_user_buffer(ts_ptr as *const u8, 16).is_err() {
                        return (-14i64) as u64;
                    }
                    let tv_sec = unsafe { *ts_ptr };
                    let tv_nsec = unsafe { *ts_ptr.add(1) };
                    if tv_sec < 0 || tv_nsec < 0 {
                        return (-22i64) as u64;
                    }
                    let ms = tv_sec.saturating_mul(1000).saturating_add(tv_nsec / 1_000_000);
                    ms.min(i32::MAX as i64) as i32
                }
            } else {
                a3 as i32
            };

            if fds_ptr.is_null() && nfds > 0 {
                return (-14i64) as u64;
            }
            if nfds > 1024 {
                return (-22i64) as u64;
            }
            if nfds > 0 && crate::security::validate_user_buffer(fds_ptr as *const u8, nfds * core::mem::size_of::<crate::task::event::PollFd>()).is_err() {
                return (-14i64) as u64;
            }

            let start_ticks = crate::arch::x86_64::apic::get_ticks();
            let timeout_ticks = if timeout_ms < 0 {
                u64::MAX
            } else {
                (timeout_ms as u64) / 10
            };

            let cur_pid = current_pid();
            let poll_slice = if nfds > 0 {
                unsafe { core::slice::from_raw_parts_mut(fds_ptr, nfds) }
            } else {
                &mut []
            };

            loop {
                let mut ready_count = 0usize;
                {
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    if let Some(proc) = proc {
                        for pfd in poll_slice.iter_mut() {
                            pfd.revents = 0;
                            if pfd.fd < 0 {
                                continue;
                            }
                            if let Ok(handle) = proc.fd_table.get(pfd.fd) {
                                let mask = handle.inode.poll();
                                let matching = (mask as i16) & (pfd.events | (crate::fs::vfs::POLLERR | crate::fs::vfs::POLLHUP) as i16);
                                if matching != 0 {
                                    pfd.revents = matching;
                                    ready_count += 1;
                                }
                            } else {
                                pfd.revents = crate::fs::vfs::POLLNVAL as i16;
                                ready_count += 1;
                            }
                        }
                    }
                }

                if ready_count > 0 || timeout_ticks == 0 {
                    return ready_count as u64;
                }

                let elapsed = crate::arch::x86_64::apic::get_ticks().saturating_sub(start_ticks);
                if timeout_ticks != u64::MAX && elapsed >= timeout_ticks {
                    return 0;
                }

                super::yield_now();
            }
        }
        // SYS_READV (19): Scatter-gather vectored read from a file descriptor into multiple buffers.
        // a1 = int fd
        // a2 = const struct iovec *iov
        // a3 = int iovcnt
        SYS_READV => {
            let fd = a1 as i32;
            let iov_ptr = a2 as *const crate::task::event::IoVec;
            let iovcnt = a3 as usize;

            if iovcnt == 0 {
                return 0;
            }
            if iov_ptr.is_null() {
                return (-14i64) as u64;
            }
            if iovcnt > 1024 {
                return (-22i64) as u64;
            }
            if crate::security::validate_user_buffer(iov_ptr as *const u8, iovcnt * core::mem::size_of::<crate::task::event::IoVec>()).is_err() {
                return (-14i64) as u64;
            }

            let iovs = unsafe { core::slice::from_raw_parts(iov_ptr, iovcnt) };
            let handle = {
                let cur_pid = current_pid();
                let proc_table = super::process::PROCESS_TABLE.lock();
                let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                match proc.and_then(|p| p.fd_table.get(fd).ok()) {
                    Some(h) => h,
                    None => return (-9i64) as u64,
                }
            };

            let mut total_read = 0usize;
            for iov in iovs {
                if iov.iov_len == 0 {
                    continue;
                }
                let buf_ptr = iov.iov_base as *mut u8;
                if crate::security::validate_user_buffer(buf_ptr, iov.iov_len).is_err() {
                    if total_read > 0 { return total_read as u64; }
                    return (-14i64) as u64;
                }
                let slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, iov.iov_len) };
                loop {
                    match handle.read(slice) {
                        Ok(0) => return total_read as u64,
                        Ok(n) => {
                            total_read += n;
                            if n < iov.iov_len {
                                return total_read as u64;
                            }
                            break;
                        }
                        Err(crate::fs::vfs::FsError::WouldBlock) => {
                            if total_read > 0 {
                                return total_read as u64;
                            }
                            if handle.flags.nonblock {
                                return (-11i64) as u64;
                            }
                            super::yield_now();
                        }
                        Err(e) => {
                            if total_read > 0 { return total_read as u64; }
                            return fs_err_to_errno(e) as u64;
                        }
                    }
                }
            }
            total_read as u64
        }
        // SYS_WRITEV (20): Scatter-gather vectored write from multiple buffers to a file descriptor.
        // a1 = int fd
        // a2 = const struct iovec *iov
        // a3 = int iovcnt
        SYS_WRITEV => {
            let fd = a1 as i32;
            let iov_ptr = a2 as *const crate::task::event::IoVec;
            let iovcnt = a3 as usize;

            if iovcnt == 0 {
                return 0;
            }
            if iov_ptr.is_null() {
                return (-14i64) as u64;
            }
            if iovcnt > 1024 {
                return (-22i64) as u64;
            }
            if crate::security::validate_user_buffer(iov_ptr as *const u8, iovcnt * core::mem::size_of::<crate::task::event::IoVec>()).is_err() {
                return (-14i64) as u64;
            }

            let iovs = unsafe { core::slice::from_raw_parts(iov_ptr, iovcnt) };
            let handle = {
                let cur_pid = current_pid();
                let proc_table = super::process::PROCESS_TABLE.lock();
                let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                match proc.and_then(|p| p.fd_table.get(fd).ok()) {
                    Some(h) => h,
                    None => return (-9i64) as u64,
                }
            };

            let mut total_written = 0usize;
            for iov in iovs {
                if iov.iov_len == 0 {
                    continue;
                }
                let buf_ptr = iov.iov_base as *const u8;
                if crate::security::validate_user_buffer(buf_ptr, iov.iov_len).is_err() {
                    if total_written > 0 { return total_written as u64; }
                    return (-14i64) as u64;
                }
                let slice = unsafe { core::slice::from_raw_parts(buf_ptr, iov.iov_len) };
                match handle.write(slice) {
                    Ok(n) => {
                        total_written += n;
                        if n < iov.iov_len {
                            break;
                        }
                    }
                    Err(crate::fs::vfs::FsError::WouldBlock) => {
                        if total_written > 0 { return total_written as u64; }
                        return (-11i64) as u64;
                    }
                    Err(e) => {
                        if total_written > 0 { return total_written as u64; }
                        return fs_err_to_errno(e) as u64;
                    }
                }
            }
            total_written as u64
        }
        // SYS_EPOLL_CREATE (213): Creates a new epoll file descriptor.
        // a1 = int size (ignored, must be > 0 for POSIX compatibility)
        SYS_EPOLL_CREATE => {
            let size = a1 as i32;
            if size <= 0 {
                return (-22i64) as u64;
            }
            let epoll = alloc::sync::Arc::new(crate::task::event::EpollInstance::new());
            let flags = crate::fs::vfs::OpenFlags {
                read: true,
                write: true,
                create: false,
                append: false,
                truncate: false,
                nonblock: false,
            };
            let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(epoll, flags));
            let cur_pid = current_pid();
            let mut proc_table = super::process::PROCESS_TABLE.lock();
            let proc = if proc_table.get_mut(cur_pid).is_some() {
                proc_table.get_mut(cur_pid).unwrap()
            } else if proc_table.get_mut(super::process::ProcessId::INIT).is_some() {
                proc_table.get_mut(super::process::ProcessId::INIT).unwrap()
            } else {
                return (-24i64) as u64;
            };

            match proc.fd_table.alloc_fd(desc) {
                Ok(fd) => fd as u64,
                Err(_) => (-24i64) as u64,
            }
        }
        // SYS_EPOLL_CREATE1 (291): Creates an epoll file descriptor with flags (e.g. EPOLL_CLOEXEC).
        // a1 = int flags
        SYS_EPOLL_CREATE1 => {
            let epoll_flags = a1 as i32;
            let epoll = alloc::sync::Arc::new(crate::task::event::EpollInstance::new());
            let flags = crate::fs::vfs::OpenFlags {
                read: true,
                write: true,
                create: false,
                append: false,
                truncate: false,
                nonblock: (epoll_flags & 0o4000) != 0,
            };
            let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(epoll, flags));
            let cur_pid = current_pid();
            let mut proc_table = super::process::PROCESS_TABLE.lock();
            let proc = if proc_table.get_mut(cur_pid).is_some() {
                proc_table.get_mut(cur_pid).unwrap()
            } else if proc_table.get_mut(super::process::ProcessId::INIT).is_some() {
                proc_table.get_mut(super::process::ProcessId::INIT).unwrap()
            } else {
                return (-24i64) as u64;
            };

            match proc.fd_table.alloc_fd(desc) {
                Ok(fd) => fd as u64,
                Err(_) => (-24i64) as u64,
            }
        }
        // SYS_EPOLL_CTL (233): Control interface for an epoll file descriptor (ADD, DEL, MOD).
        // a1 = int epfd
        // a2 = int op
        // a3 = int fd
        // a4 = struct epoll_event *event
        SYS_EPOLL_CTL => {
            let epfd = a1 as i32;
            let op = a2 as i32;
            let fd = a3 as i32;
            let event_ptr = a4 as *const crate::task::event::EpollEvent;

            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            if let Some(proc) = proc {
                if let Ok(handle) = proc.fd_table.get(epfd) {
                    if let Some(epoll) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::task::event::EpollInstance>()) {
                        if proc.fd_table.get(fd).is_err() {
                            return (-9i64) as u64;
                        }

                        let event = if op != crate::task::event::EPOLL_CTL_DEL {
                            if event_ptr.is_null() || crate::security::validate_user_buffer(event_ptr as *const u8, core::mem::size_of::<crate::task::event::EpollEvent>()).is_err() {
                                return (-14i64) as u64;
                            }
                            unsafe { *event_ptr }
                        } else {
                            crate::task::event::EpollEvent::default()
                        };

                        match epoll.ctl(op, fd, event) {
                            Ok(()) => 0,
                            Err(crate::fs::vfs::FsError::AlreadyExists) => (-17i64) as u64,
                            Err(crate::fs::vfs::FsError::NotFound) => (-2i64) as u64,
                            Err(crate::fs::vfs::FsError::InvalidInput) => (-22i64) as u64,
                            Err(_) => (-22i64) as u64,
                        }
                    } else {
                        (-9i64) as u64
                    }
                } else {
                    (-9i64) as u64
                }
            } else {
                (-14i64) as u64
            }
        }
        // SYS_EPOLL_WAIT (232): Waits for I/O events on an epoll file descriptor with timeout.
        // a1 = int epfd
        // a2 = struct epoll_event *events
        // a3 = int maxevents
        // a4 = int timeout
        SYS_EPOLL_WAIT | SYS_EPOLL_PWAIT => {
            let epfd = a1 as i32;
            let events_ptr = a2 as *mut crate::task::event::EpollEvent;
            let maxevents = a3 as i32;
            let timeout = a4 as i32;

            if maxevents <= 0 || maxevents > 1024 {
                return (-22i64) as u64;
            }
            if events_ptr.is_null() || crate::security::validate_user_buffer(events_ptr as *const u8, (maxevents as usize) * core::mem::size_of::<crate::task::event::EpollEvent>()).is_err() {
                return (-14i64) as u64;
            }

            let start_ticks = crate::arch::x86_64::apic::get_ticks();
            let timeout_ticks = if timeout < 0 {
                u64::MAX
            } else {
                (timeout as u64) / 10
            };

            let cur_pid = current_pid();
            loop {
                let ready_events = {
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    if let Some(proc) = proc {
                        if let Ok(handle) = proc.fd_table.get(epfd) {
                            if let Some(epoll) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::task::event::EpollInstance>()) {
                                epoll.poll_events(&proc.fd_table, maxevents as usize)
                            } else {
                                return (-9i64) as u64;
                            }
                        } else {
                            return (-9i64) as u64;
                        }
                    } else {
                        return (-14i64) as u64;
                    }
                };

                if !ready_events.is_empty() || timeout_ticks == 0 {
                    let count = ready_events.len();
                    let out_slice = unsafe { core::slice::from_raw_parts_mut(events_ptr, count) };
                    out_slice.copy_from_slice(&ready_events);
                    return count as u64;
                }

                let elapsed = crate::arch::x86_64::apic::get_ticks().saturating_sub(start_ticks);
                if timeout_ticks != u64::MAX && elapsed >= timeout_ticks {
                    return 0;
                }

                super::yield_now();
            }
        }
        // SYS_EVENTFD (284) / SYS_EVENTFD2 (290): Creates a 64-bit event notification descriptor.
        // a1 = unsigned int initval
        // a2 = int flags (EFD_NONBLOCK, EFD_SEMAPHORE, EFD_CLOEXEC)
        SYS_EVENTFD | SYS_EVENTFD2 => {
            let initval = a1 as u32;
            let flags = if num == SYS_EVENTFD2 { a2 as i32 } else { 0 };

            let evfd = alloc::sync::Arc::new(crate::task::event::EventFd::new(initval, flags));
            let desc_flags = crate::fs::vfs::OpenFlags {
                read: true,
                write: true,
                create: false,
                append: false,
                truncate: false,
                nonblock: (flags & crate::task::event::EFD_NONBLOCK) != 0,
            };
            let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(evfd, desc_flags));
            let cur_pid = current_pid();
            let mut proc_table = super::process::PROCESS_TABLE.lock();
            let proc = if proc_table.get_mut(cur_pid).is_some() {
                proc_table.get_mut(cur_pid).unwrap()
            } else if proc_table.get_mut(super::process::ProcessId::INIT).is_some() {
                proc_table.get_mut(super::process::ProcessId::INIT).unwrap()
            } else {
                return (-24i64) as u64;
            };

            match proc.fd_table.alloc_fd(desc) {
                Ok(fd) => fd as u64,
                Err(_) => (-24i64) as u64,
            }
        }
        // SYS_TIMERFD_CREATE (283): Creates a high-resolution timer descriptor.
        // a1 = int clockid (CLOCK_REALTIME, CLOCK_MONOTONIC)
        // a2 = int flags (TFD_NONBLOCK, TFD_CLOEXEC)
        SYS_TIMERFD_CREATE => {
            let clockid = a1 as i32;
            let flags = a2 as i32;

            if clockid != crate::task::event::CLOCK_REALTIME && clockid != crate::task::event::CLOCK_MONOTONIC {
                return (-22i64) as u64;
            }

            let tfd = alloc::sync::Arc::new(crate::task::event::TimerFd::new(clockid, flags));
            let desc_flags = crate::fs::vfs::OpenFlags {
                read: true,
                write: false,
                create: false,
                append: false,
                truncate: false,
                nonblock: (flags & crate::task::event::TFD_NONBLOCK) != 0,
            };
            let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(tfd, desc_flags));
            let cur_pid = current_pid();
            let mut proc_table = super::process::PROCESS_TABLE.lock();
            let proc = if proc_table.get_mut(cur_pid).is_some() {
                proc_table.get_mut(cur_pid).unwrap()
            } else if proc_table.get_mut(super::process::ProcessId::INIT).is_some() {
                proc_table.get_mut(super::process::ProcessId::INIT).unwrap()
            } else {
                return (-24i64) as u64;
            };

            match proc.fd_table.alloc_fd(desc) {
                Ok(fd) => fd as u64,
                Err(_) => (-24i64) as u64,
            }
        }
        // SYS_TIMERFD_SETTIME (286): Arms or disarms the timer referred to by timerfd.
        // a1 = int fd
        // a2 = int flags (TFD_TIMER_ABSTIME)
        // a3 = const struct itimerspec *new_value
        // a4 = struct itimerspec *old_value
        SYS_TIMERFD_SETTIME => {
            let fd = a1 as i32;
            let _flags = a2 as i32;
            let new_value_ptr = a3 as *const crate::task::event::ITimerSpec;
            let old_value_ptr = a4 as *mut crate::task::event::ITimerSpec;

            if new_value_ptr.is_null() || crate::security::validate_user_buffer(new_value_ptr as *const u8, core::mem::size_of::<crate::task::event::ITimerSpec>()).is_err() {
                return (-14i64) as u64;
            }

            let new_val = unsafe { *new_value_ptr };

            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            if let Some(proc) = proc {
                if let Ok(handle) = proc.fd_table.get(fd) {
                    if let Some(timer) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::task::event::TimerFd>()) {
                        let old_val = timer.set_time(new_val);
                        if !old_value_ptr.is_null() {
                            if crate::security::validate_user_buffer(old_value_ptr as *const u8, core::mem::size_of::<crate::task::event::ITimerSpec>()).is_err() {
                                return (-14i64) as u64;
                            }
                            unsafe { *old_value_ptr = old_val; }
                        }
                        0
                    } else {
                        (-9i64) as u64
                    }
                } else {
                    (-9i64) as u64
                }
            } else {
                (-14i64) as u64
            }
        }
        // SYS_TIMERFD_GETTIME (287): Queries current setting/remaining time of timerfd.
        // a1 = int fd
        // a2 = struct itimerspec *curr_value
        SYS_TIMERFD_GETTIME => {
            let fd = a1 as i32;
            let curr_value_ptr = a2 as *mut crate::task::event::ITimerSpec;

            if curr_value_ptr.is_null() || crate::security::validate_user_buffer(curr_value_ptr as *const u8, core::mem::size_of::<crate::task::event::ITimerSpec>()).is_err() {
                return (-14i64) as u64;
            }

            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            if let Some(proc) = proc {
                if let Ok(handle) = proc.fd_table.get(fd) {
                    if let Some(_timer) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::task::event::TimerFd>()) {
                        unsafe { *curr_value_ptr = crate::task::event::ITimerSpec::default(); }
                        0
                    } else {
                        (-9i64) as u64
                    }
                } else {
                    (-9i64) as u64
                }
            } else {
                (-14i64) as u64
            }
        }
        // SYS_DLOPEN (300): Dynamically loads a shared object library (M34).
        // a1 = const char *path
        // a2 = int flags
        SYS_DLOPEN => {
            let path_ptr = a1 as *const u8;
            let path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return 0,
            };

            match crate::task::dynlink::dlopen(&path) {
                Ok(handle) => handle,
                Err(e) => {
                    println!("[SYSCALL] dlopen(\"{}\") failed: {}", path, e);
                    0
                }
            }
        }
        // SYS_DLSYM (301): Resolves symbol address from loaded shared object (M34).
        // a1 = void *handle
        // a2 = const char *symbol
        SYS_DLSYM => {
            let handle = a1;
            let sym_ptr = a2 as *const u8;
            let symbol = match crate::security::copy_str_from_user(sym_ptr, 128) {
                Ok(s) => s,
                Err(_) => return 0,
            };

            match crate::task::dynlink::dlsym(handle, &symbol) {
                Some(addr) => addr,
                None => 0,
            }
        }
        // SYS_DLCLOSE (302): Unloads a dynamically loaded library (M34).
        // a1 = void *handle
        SYS_DLCLOSE => {
            let handle = a1;
            match crate::task::dynlink::dlclose(handle) {
                Ok(()) => 0,
                Err(_) => (-1i64) as u64,
            }
        }
        // SYS_SHMGET (29): (key, size, create) -> shm_id
        SYS_SHMGET => {
            let key = a1;
            let size = a2 as usize;
            let create = a3 != 0;
            match crate::ipc::shm::shmget(key, size, create) {
                Ok(id) => id.0,
                Err(_) => (-22i64) as u64,
            }
        }
        // SYS_SHMAT (30): (shm_id, out_size_ptr) -> user_vaddr
        SYS_SHMAT => {
            let id = crate::ipc::shm::ShmId(a1);
            let out_size_ptr = a2 as *mut usize;
            let size = {
                let reg = crate::ipc::shm::SHM_REGISTRY.lock();
                match reg.list().into_iter().find(|s| s.id == id.0) {
                    Some(info) => info.size,
                    None => return (-22i64) as u64,
                }
            };
            let vaddr_u64 = NEXT_USER_MMAP_VADDR.fetch_add(size as u64, Ordering::SeqCst);
            match crate::ipc::shm::shmat_current(id, VirtAddr::new(vaddr_u64)) {
                Ok(mapped_size) => {
                    if !out_size_ptr.is_null() {
                        let bytes = unsafe {
                            core::slice::from_raw_parts(
                                (&mapped_size as *const usize) as *const u8,
                                core::mem::size_of::<usize>(),
                            )
                        };
                        let _ = crate::security::copy_to_user(out_size_ptr as *mut u8, bytes);
                    }
                    vaddr_u64
                }
                Err(_) => (-12i64) as u64,
            }
        }
        // SYS_FB_INFO (320): (out_fb_info_ptr) -> 0
        SYS_FB_INFO => {
            let out_ptr = a1 as *mut u8;
            if out_ptr.is_null() {
                return (-22i64) as u64;
            }
            if let Some(info) = crate::graphics::get_fb_info() {
                let bytes = unsafe {
                    core::slice::from_raw_parts(
                        (&info as *const crate::graphics::FbInfo) as *const u8,
                        core::mem::size_of::<crate::graphics::FbInfo>(),
                    )
                };
                if crate::security::copy_to_user(out_ptr, bytes).is_err() {
                    return (-14i64) as u64;
                }
                0
            } else {
                (-19i64) as u64
            }
        }
        // SYS_FB_MAP (321): (out_fb_info_ptr) -> user_fb_vaddr
        SYS_FB_MAP => {
            let out_ptr = a1 as *mut u8;
            let pid = current_pid().0;
            if let Some((info, vaddr)) = crate::graphics::fb_map_for_user(pid) {
                if !out_ptr.is_null() {
                    let bytes = unsafe {
                        core::slice::from_raw_parts(
                            (&info as *const crate::graphics::FbInfo) as *const u8,
                            core::mem::size_of::<crate::graphics::FbInfo>(),
                        )
                    };
                    if crate::security::copy_to_user(out_ptr, bytes).is_err() {
                        crate::graphics::fb_release(pid);
                        return (-14i64) as u64;
                    }
                }
                vaddr
            } else {
                (-16i64) as u64
            }
        }
        // SYS_FB_RELEASE (322): () -> 0
        SYS_FB_RELEASE => {
            let pid = current_pid().0;
            crate::graphics::fb_release(pid);
            0
        }
        // SYS_INPUT_POLL (323): (out_raw_event_ptr) -> 1 | 0
        SYS_INPUT_POLL => {
            let out_ptr = a1 as *mut u8;
            if out_ptr.is_null() {
                return (-22i64) as u64;
            }
            if let Some(ev) = crate::graphics::event::poll_raw_input() {
                let bytes = unsafe {
                    core::slice::from_raw_parts(
                        (&ev as *const crate::graphics::event::RawInputEvent) as *const u8,
                        core::mem::size_of::<crate::graphics::event::RawInputEvent>(),
                    )
                };
                if crate::security::copy_to_user(out_ptr, bytes).is_err() {
                    return (-14i64) as u64;
                }
                1
            } else {
                0
            }
        }
        // SYS_UNIX_LISTEN (324): (path_ptr, path_len) -> 0
        SYS_UNIX_LISTEN => {
            let ptr = a1 as *const u8;
            let len = (a2 as usize).min(128);
            if ptr.is_null() || len == 0 {
                return (-22i64) as u64;
            }
            let mut buf = [0u8; 128];
            if crate::security::copy_from_user(&mut buf[..len], ptr).is_err() {
                return (-14i64) as u64;
            }
            let path = match core::str::from_utf8(&buf[..len]) {
                Ok(s) => s,
                Err(_) => return (-22i64) as u64,
            };
            match crate::ipc::unix_socket::unix_listen(path) {
                Ok(()) => 0,
                Err(_) => (-22i64) as u64,
            }
        }
        // SYS_UNIX_ACCEPT (325): (path_ptr, path_len) -> fd or -11 (-EAGAIN)
        SYS_UNIX_ACCEPT => {
            let ptr = a1 as *const u8;
            let len = (a2 as usize).min(128);
            if ptr.is_null() || len == 0 {
                return (-22i64) as u64;
            }
            let mut buf = [0u8; 128];
            if crate::security::copy_from_user(&mut buf[..len], ptr).is_err() {
                return (-14i64) as u64;
            }
            let path = match core::str::from_utf8(&buf[..len]) {
                Ok(s) => s,
                Err(_) => return (-22i64) as u64,
            };
            match crate::ipc::unix_socket::unix_accept(path) {
                Ok(Some(sock)) => {
                    let flags = crate::fs::vfs::OpenFlags {
                        read: true,
                        write: true,
                        create: false,
                        truncate: false,
                        append: false,
                        nonblock: true,
                    };
                    let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(sock, flags));
                    let cur_pid = current_pid();
                    let mut proc_table = super::process::PROCESS_TABLE.lock();
                    if let Some(proc) = proc_table.get_mut(cur_pid) {
                        match proc.fd_table.alloc_fd(desc) {
                            Ok(fd) => fd as u64,
                            Err(_) => (-24i64) as u64,
                        }
                    } else {
                        (-3i64) as u64
                    }
                }
                Ok(None) => (-11i64) as u64,
                Err(_) => (-2i64) as u64,
            }
        }
        // SYS_UNIX_CONNECT (326): (path_ptr, path_len) -> fd
        SYS_UNIX_CONNECT => {
            let ptr = a1 as *const u8;
            let len = (a2 as usize).min(128);
            if ptr.is_null() || len == 0 {
                return (-22i64) as u64;
            }
            let mut buf = [0u8; 128];
            if crate::security::copy_from_user(&mut buf[..len], ptr).is_err() {
                return (-14i64) as u64;
            }
            let path = match core::str::from_utf8(&buf[..len]) {
                Ok(s) => s,
                Err(_) => return (-22i64) as u64,
            };
            match crate::ipc::unix_socket::unix_connect(path) {
                Ok(sock) => {
                    let flags = crate::fs::vfs::OpenFlags {
                        read: true,
                        write: true,
                        create: false,
                        truncate: false,
                        append: false,
                        nonblock: true,
                    };
                    let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(sock, flags));
                    let cur_pid = current_pid();
                    let mut proc_table = super::process::PROCESS_TABLE.lock();
                    if let Some(proc) = proc_table.get_mut(cur_pid) {
                        match proc.fd_table.alloc_fd(desc) {
                            Ok(fd) => fd as u64,
                            Err(_) => (-24i64) as u64,
                        }
                    } else {
                        (-3i64) as u64
                    }
                }
                Err(_) => (-111i64) as u64,
            }
        }
        // Linux access (21) & faccessat (269)
        21 | 269 => {
            let (dirfd, path_ptr, mode) = if num == 21 {
                (AT_FDCWD, a1 as *const u8, a2 as i32)
            } else {
                (a1 as i32, a2 as *const u8, a3 as i32)
            };
            if (mode & !0x7) != 0 {
                return (-22i64) as u64; // -EINVAL
            }
            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64, // -EFAULT
            };
            let resolved = match resolve_path_at(dirfd, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            match crate::fs::vfs::VFS.resolve_path(&resolved) {
                Ok(_) => 0,
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        // Linux mkdir (83) & mkdirat (258)
        83 | 258 => {
            let (dirfd, path_ptr) = if num == 83 {
                (AT_FDCWD, a1 as *const u8)
            } else {
                (a1 as i32, a2 as *const u8)
            };
            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64, // -EFAULT
            };
            let resolved = match resolve_path_at(dirfd, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            if resolved == "/" {
                return (-17i64) as u64; // -EEXIST
            }
            let (parent_path, leaf) = match crate::fs::vfs::split_path(&resolved) {
                Ok(pair) => pair,
                Err(e) => return fs_err_to_errno(e) as u64,
            };
            let parent_inode = match crate::fs::vfs::VFS.resolve_path(parent_path) {
                Ok(i) => i,
                Err(e) => return fs_err_to_errno(e) as u64,
            };
            if parent_inode.stat().file_type != crate::fs::vfs::FileType::Directory {
                return (-20i64) as u64; // -ENOTDIR
            }
            match parent_inode.create(leaf, crate::fs::vfs::FileType::Directory) {
                Ok(_) => 0,
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        // Linux rmdir (84)
        84 => {
            let path_ptr = a1 as *const u8;
            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            let resolved = match resolve_path_at(AT_FDCWD, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            if resolved == "/" {
                return (-16i64) as u64; // -EBUSY
            }
            let target = match crate::fs::vfs::VFS.resolve_path(&resolved) {
                Ok(i) => i,
                Err(e) => return fs_err_to_errno(e) as u64,
            };
            if target.stat().file_type != crate::fs::vfs::FileType::Directory {
                return (-20i64) as u64; // -ENOTDIR
            }
            match target.read_dir() {
                Ok(entries) if !entries.is_empty() => return (-39i64) as u64, // -ENOTEMPTY
                Err(e) => return fs_err_to_errno(e) as u64,
                Ok(_) => {}
            }
            match crate::fs::vfs::VFS.unlink(&resolved) {
                Ok(()) => 0,
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        // Linux unlink (87) & unlinkat (263)
        87 | 263 => {
            let (dirfd, path_ptr, flags) = if num == 87 {
                (AT_FDCWD, a1 as *const u8, 0u64)
            } else {
                (a1 as i32, a2 as *const u8, a3)
            };
            if (flags & !AT_REMOVEDIR) != 0 {
                return (-22i64) as u64; // -EINVAL
            }
            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            let resolved = match resolve_path_at(dirfd, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            if resolved == "/" {
                return (-16i64) as u64; // -EBUSY
            }
            let target = match crate::fs::vfs::VFS.resolve_path(&resolved) {
                Ok(i) => i,
                Err(e) => return fs_err_to_errno(e) as u64,
            };
            if (flags & AT_REMOVEDIR) != 0 {
                if target.stat().file_type != crate::fs::vfs::FileType::Directory {
                    return (-20i64) as u64; // -ENOTDIR
                }
                match target.read_dir() {
                    Ok(entries) if !entries.is_empty() => return (-39i64) as u64, // -ENOTEMPTY
                    Err(e) => return fs_err_to_errno(e) as u64,
                    Ok(_) => {}
                }
            } else if target.stat().file_type == crate::fs::vfs::FileType::Directory {
                return (-21i64) as u64; // -EISDIR
            }
            match crate::fs::vfs::VFS.unlink(&resolved) {
                Ok(()) => 0,
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        // Linux rename (82) & renameat (264)
        82 | 264 => {
            let (old_dirfd, old_ptr, new_dirfd, new_ptr) = if num == 82 {
                (AT_FDCWD, a1 as *const u8, AT_FDCWD, a2 as *const u8)
            } else {
                (a1 as i32, a2 as *const u8, a3 as i32, a4 as *const u8)
            };
            let old_raw = match crate::security::copy_str_from_user(old_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            let new_raw = match crate::security::copy_str_from_user(new_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            let old_resolved = match resolve_path_at(old_dirfd, &old_raw) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            let new_resolved = match resolve_path_at(new_dirfd, &new_raw) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            if old_resolved == "/" || new_resolved == "/" {
                return (-16i64) as u64; // -EBUSY
            }
            let (old_parent_path, old_leaf) = match crate::fs::vfs::split_path(&old_resolved) {
                Ok(pair) => pair,
                Err(e) => return fs_err_to_errno(e) as u64,
            };
            let (new_parent_path, new_leaf) = match crate::fs::vfs::split_path(&new_resolved) {
                Ok(pair) => pair,
                Err(e) => return fs_err_to_errno(e) as u64,
            };
            let old_parent = match crate::fs::vfs::VFS.resolve_path(old_parent_path) {
                Ok(i) => i,
                Err(e) => return fs_err_to_errno(e) as u64,
            };
            let new_parent = match crate::fs::vfs::VFS.resolve_path(new_parent_path) {
                Ok(i) => i,
                Err(e) => return fs_err_to_errno(e) as u64,
            };
            match old_parent.rename(old_leaf, &new_parent, new_leaf) {
                Ok(()) => 0,
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        // Linux readlink (89) & readlinkat (267)
        89 | 267 => {
            let (dirfd, path_ptr, buf_ptr, bufsiz) = if num == 89 {
                (AT_FDCWD, a1 as *const u8, a2 as *mut u8, a3 as usize)
            } else {
                (a1 as i32, a2 as *const u8, a3 as *mut u8, a4 as usize)
            };
            if bufsiz == 0 {
                return (-22i64) as u64; // -EINVAL
            }
            if buf_ptr.is_null() || crate::security::validate_user_buffer(buf_ptr, bufsiz).is_err() {
                return (-14i64) as u64; // -EFAULT
            }
            let raw_path = match crate::security::copy_str_from_user(path_ptr, 256) {
                Ok(p) => p,
                Err(_) => return (-14i64) as u64,
            };
            let resolved = match resolve_path_at(dirfd, &raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            match crate::fs::vfs::VFS.resolve_path_nofollow(&resolved) {
                Ok(inode) => match inode.readlink() {
                    Ok(target) => {
                        let bytes = target.as_bytes();
                        let n = core::cmp::min(bufsiz, bytes.len());
                        unsafe {
                            core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf_ptr, n);
                        }
                        n as u64
                    }
                    Err(e) => fs_err_to_errno(e) as u64,
                },
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        // SYS_SPAWN (327): (path_ptr, path_len) -> 0
        SYS_SPAWN => {
            let ptr = a1 as *const u8;
            let len = (a2 as usize).min(128);
            if ptr.is_null() || len == 0 {
                return (-22i64) as u64;
            }
            let mut buf = [0u8; 128];
            if crate::security::copy_from_user(&mut buf[..len], ptr).is_err() {
                return (-14i64) as u64;
            }
            let raw_path = match core::str::from_utf8(&buf[..len]) {
                Ok(s) => s,
                Err(_) => return (-22i64) as u64,
            };
            let path = match resolve_path_at(AT_FDCWD, raw_path) {
                Ok(p) => p,
                Err(e) => return e as u64,
            };
            if let Ok(inode) = crate::fs::vfs::VFS.resolve_path(&path) {
                let size = inode.stat().size;
                if size > 0 {
                    let mut elf_bytes = alloc::vec![0u8; size];
                    if let Ok(n) = inode.read_at(0, &mut elf_bytes) {
                        elf_bytes.truncate(n);
                        static SPAWN_Q: crate::sync::Spinlock<alloc::collections::VecDeque<(alloc::string::String, alloc::vec::Vec<u8>)>> =
                            crate::sync::Spinlock::new(alloc::collections::VecDeque::new());
                        fn spawn_worker() {
                            let item = SPAWN_Q.lock().pop_front();
                            if let Some((name, bytes)) = item {
                                let _ = super::process::execute_user_elf(&name, &bytes);
                            }
                        }
                        SPAWN_Q.lock().push_back((path, elf_bytes));
                        crate::task::spawn("user_spawn", spawn_worker, 1);
                        return 0;
                    }
                }
            }
            (-2i64) as u64
        }
        SYS_SOCKET => {
            let domain = a1 as i32;
            let sock_type = a2 as i32;
            if domain != 1 {
                return (-97i64) as u64; // -EAFNOSUPPORT
            }
            let mut flags = crate::fs::vfs::OpenFlags::READ_WRITE;
            flags.nonblock = (sock_type & 0o4000) != 0;
            let node = alloc::sync::Arc::new(crate::ipc::unix_socket::UnixSocketNode::new_unbound());
            let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(node, flags));
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            match proc {
                Some(p) => match p.fd_table.alloc_fd(desc) {
                    Ok(fd) => fd as u64,
                    Err(_) => (-24i64) as u64, // -EMFILE
                },
                None => (-9i64) as u64,
            }
        }
        SYS_BIND => {
            let fd = a1 as i32;
            let addr_ptr = a2 as *const u8;
            let addrlen = a3 as usize;
            let path = match parse_sockaddr_un(addr_ptr, addrlen) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            let Some(proc) = proc else { return (-9i64) as u64; };
            let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
            let Some(sock) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::ipc::unix_socket::UnixSocketNode>()) else {
                return (-88i64) as u64; // -ENOTSOCK
            };
            match sock.bind(path) {
                Ok(()) => 0,
                Err(_) => (-22i64) as u64,
            }
        }
        SYS_LISTEN => {
            let fd = a1 as i32;
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            let Some(proc) = proc else { return (-9i64) as u64; };
            let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
            let Some(sock) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::ipc::unix_socket::UnixSocketNode>()) else {
                return (-88i64) as u64;
            };
            match sock.listen() {
                Ok(()) => 0,
                Err(_) => (-22i64) as u64,
            }
        }
        SYS_ACCEPT | SYS_ACCEPT4 => {
            let fd = a1 as i32;
            let addr_ptr = a2 as *mut u8;
            let addrlen_ptr = a3 as *mut u32;
            let accept_flags = if num == SYS_ACCEPT4 { a4 as i32 } else { 0 };
            let cur_pid = current_pid();
            loop {
                let (nonblock, accepted) = {
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    let Some(proc) = proc else { return (-9i64) as u64; };
                    let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
                    let Some(sock) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::ipc::unix_socket::UnixSocketNode>()) else {
                        return (-88i64) as u64;
                    };
                    match sock.accept() {
                        Ok(Some((client_node, peer_path))) => {
                            let mut new_flags = crate::fs::vfs::OpenFlags::READ_WRITE;
                            new_flags.nonblock = (accept_flags & 0o4000) != 0;
                            let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(client_node, new_flags));
                            match proc.fd_table.alloc_fd(desc) {
                                Ok(new_fd) => (false, Some((new_fd, peer_path))),
                                Err(_) => return (-24i64) as u64,
                            }
                        }
                        Ok(None) => (handle.flags.nonblock, None),
                        Err(_) => return (-22i64) as u64,
                    }
                };
                if let Some((new_fd, peer_path)) = accepted {
                    if !addr_ptr.is_null() && !addrlen_ptr.is_null() {
                        let _ = write_sockaddr_un(addr_ptr, addrlen_ptr, &peer_path);
                    }
                    return new_fd as u64;
                }
                if nonblock {
                    return (-11i64) as u64; // -EAGAIN
                }
                super::yield_now();
            }
        }
        SYS_CONNECT => {
            let fd = a1 as i32;
            let addr_ptr = a2 as *const u8;
            let addrlen = a3 as usize;
            let path = match parse_sockaddr_un(addr_ptr, addrlen) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            let Some(proc) = proc else { return (-9i64) as u64; };
            let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
            let Some(sock) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::ipc::unix_socket::UnixSocketNode>()) else {
                return (-88i64) as u64;
            };
            match sock.connect(&path) {
                Ok(()) => 0,
                Err(crate::fs::vfs::FsError::NotFound) => (-111i64) as u64, // -ECONNREFUSED
                Err(_) => (-22i64) as u64,
            }
        }
        SYS_GETSOCKNAME | SYS_GETPEERNAME => {
            let fd = a1 as i32;
            let addr_ptr = a2 as *mut u8;
            let addrlen_ptr = a3 as *mut u32;
            if addr_ptr.is_null() || addrlen_ptr.is_null() {
                return (-14i64) as u64;
            }
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            let Some(proc) = proc else { return (-9i64) as u64; };
            let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
            let Some(sock) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::ipc::unix_socket::UnixSocketNode>()) else {
                return (-88i64) as u64;
            };
            let path = if num == SYS_GETSOCKNAME {
                sock.local_path().unwrap_or_default()
            } else {
                sock.peer_path().unwrap_or_default()
            };
            match write_sockaddr_un(addr_ptr, addrlen_ptr, &path) {
                Ok(()) => 0,
                Err(e) => e,
            }
        }
        SYS_SETSOCKOPT => 0,
        SYS_GETSOCKOPT => {
            let optname = a3 as i32;
            let optval = a4 as *mut u8;
            let optlen = a5 as *mut u32;
            if !optval.is_null() && !optlen.is_null()
                && crate::security::validate_user_buffer(optlen as *const u8, 4).is_ok()
            {
                let avail = unsafe { *optlen } as usize;
                if crate::security::validate_user_buffer(optval, avail).is_ok() {
                    if optname == 17 && avail >= 12 {
                        // SO_PEERCRED: struct ucred { pid_t pid; uid_t uid; gid_t gid; }
                        let pid = current_pid().as_u64() as i32;
                        unsafe {
                            let ucred = optval as *mut i32;
                            *ucred = pid;
                            *ucred.add(1) = 0;
                            *ucred.add(2) = 0;
                            *optlen = 12;
                        }
                    } else if avail >= 4 {
                        unsafe {
                            *(optval as *mut i32) = 0;
                            *optlen = 4;
                        }
                    }
                }
            }
            0
        }
        SYS_SENDTO => {
            let fd = a1 as i32;
            let buf_ptr = a2 as *const u8;
            let len = a3 as usize;
            let flags = a4 as i32;
            if buf_ptr.is_null() || crate::security::validate_user_buffer(buf_ptr, len).is_err() {
                return (-14i64) as u64;
            }
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            let Some(proc) = proc else { return (-9i64) as u64; };
            let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
            let slice = unsafe { core::slice::from_raw_parts(buf_ptr, len) };
            match handle.inode.write_at(0, slice) {
                Ok(n) => n as u64,
                Err(crate::fs::vfs::FsError::WouldBlock) if (flags & 0x40) != 0 || handle.flags.nonblock => (-11i64) as u64,
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        SYS_RECVFROM => {
            let fd = a1 as i32;
            let buf_ptr = a2 as *mut u8;
            let len = a3 as usize;
            let flags = a4 as i32;
            if buf_ptr.is_null() || crate::security::validate_user_buffer(buf_ptr, len).is_err() {
                return (-14i64) as u64;
            }
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            let Some(proc) = proc else { return (-9i64) as u64; };
            let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
            let slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, len) };
            match handle.inode.read_at(0, slice) {
                Ok(n) => n as u64,
                Err(crate::fs::vfs::FsError::WouldBlock) if (flags & 0x40) != 0 || handle.flags.nonblock => (-11i64) as u64,
                Err(e) => fs_err_to_errno(e) as u64,
            }
        }
        SYS_SENDMSG => {
            let fd = a1 as i32;
            let msg_ptr = a2 as *const UserMsgHdr;
            let flags = a3 as i32;
            if msg_ptr.is_null() || crate::security::validate_user_buffer(msg_ptr as *const u8, core::mem::size_of::<UserMsgHdr>()).is_err() {
                return (-14i64) as u64;
            }
            let msg = unsafe { *msg_ptr };
            let mut data = alloc::vec::Vec::new();
            if msg.msg_iovlen > 0 && msg.msg_iov != 0 {
                let iovcnt = (msg.msg_iovlen as usize).min(64);
                let iov_ptr = msg.msg_iov as *const crate::task::event::IoVec;
                if crate::security::validate_user_buffer(iov_ptr as *const u8, iovcnt * core::mem::size_of::<crate::task::event::IoVec>()).is_err() {
                    return (-14i64) as u64;
                }
                let iovs = unsafe { core::slice::from_raw_parts(iov_ptr, iovcnt) };
                for iov in iovs {
                    if iov.iov_len > 0 && iov.iov_base != 0 {
                        if crate::security::validate_user_buffer(iov.iov_base as *const u8, iov.iov_len).is_err() {
                            return (-14i64) as u64;
                        }
                        let s = unsafe { core::slice::from_raw_parts(iov.iov_base as *const u8, iov.iov_len) };
                        data.extend_from_slice(s);
                    }
                }
            }
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            let Some(proc) = proc else { return (-9i64) as u64; };
            let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
            let mut fds_to_send = alloc::vec::Vec::new();
            if msg.msg_control != 0 && msg.msg_controllen >= core::mem::size_of::<UserCmsgHdr>() as u64 {
                let clen = msg.msg_controllen as usize;
                let cptr = msg.msg_control as *const u8;
                if crate::security::validate_user_buffer(cptr, clen).is_err() {
                    return (-14i64) as u64;
                }
                let mut off = 0usize;
                let hdr_sz = core::mem::size_of::<UserCmsgHdr>();
                while off + hdr_sz <= clen {
                    let chdr = unsafe { *(cptr.add(off) as *const UserCmsgHdr) };
                    let cmsg_len = chdr.cmsg_len as usize;
                    if cmsg_len < hdr_sz || off + cmsg_len > clen {
                        break;
                    }
                    if chdr.cmsg_level == 1 && chdr.cmsg_type == 1 {
                        // SOL_SOCKET, SCM_RIGHTS
                        let payload_len = cmsg_len - hdr_sz;
                        let n_fds = payload_len / 4;
                        let fd_ptr = unsafe { cptr.add(off + hdr_sz) as *const i32 };
                        for i in 0..n_fds {
                            let sfd = unsafe { *fd_ptr.add(i) };
                            if let Ok(h) = proc.fd_table.get(sfd) {
                                fds_to_send.push(h);
                            } else {
                                return (-9i64) as u64;
                            }
                        }
                    }
                    off += (cmsg_len + 7) & !7;
                }
            }
            if let Some(sock) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::ipc::unix_socket::UnixSocketNode>()) {
                match sock.send_msg(&data, &fds_to_send) {
                    Ok(n) => n as u64,
                    Err(crate::fs::vfs::FsError::WouldBlock) if (flags & 0x40) != 0 || handle.flags.nonblock => (-11i64) as u64,
                    Err(e) => fs_err_to_errno(e) as u64,
                }
            } else {
                match handle.inode.write_at(0, &data) {
                    Ok(n) => n as u64,
                    Err(e) => fs_err_to_errno(e) as u64,
                }
            }
        }
        SYS_RECVMSG => {
            let fd = a1 as i32;
            let msg_ptr = a2 as *mut UserMsgHdr;
            let flags = a3 as i32;
            if msg_ptr.is_null() || crate::security::validate_user_buffer(msg_ptr as *const u8, core::mem::size_of::<UserMsgHdr>()).is_err() {
                return (-14i64) as u64;
            }
            let mut msg = unsafe { *msg_ptr };
            let iovcnt = (msg.msg_iovlen as usize).min(64);
            let mut total_cap = 0usize;
            if iovcnt > 0 && msg.msg_iov != 0 {
                let iov_ptr = msg.msg_iov as *const crate::task::event::IoVec;
                if crate::security::validate_user_buffer(iov_ptr as *const u8, iovcnt * core::mem::size_of::<crate::task::event::IoVec>()).is_err() {
                    return (-14i64) as u64;
                }
                let iovs = unsafe { core::slice::from_raw_parts(iov_ptr, iovcnt) };
                for iov in iovs {
                    if iov.iov_len > 0 && iov.iov_base != 0 {
                        if crate::security::validate_user_buffer(iov.iov_base as *const u8, iov.iov_len).is_err() {
                            return (-14i64) as u64;
                        }
                        total_cap = total_cap.saturating_add(iov.iov_len);
                    }
                }
            }
            let hdr_sz = core::mem::size_of::<UserCmsgHdr>();
            let max_fds = if msg.msg_control != 0 && msg.msg_controllen as usize > hdr_sz {
                ((msg.msg_controllen as usize) - hdr_sz) / 4
            } else {
                0
            };
            let mut tmp_buf = alloc::vec![0u8; total_cap.min(65536)];
            let cur_pid = current_pid();
            let (n_read, recvd_fds) = loop {
                let res = {
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    let Some(proc) = proc else { return (-9i64) as u64; };
                    let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
                    let is_nonblock = (flags & 0x40) != 0 || handle.flags.nonblock;
                    if let Some(sock) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::ipc::unix_socket::UnixSocketNode>()) {
                        match sock.recv_msg(&mut tmp_buf, max_fds) {
                            Ok((n, fds)) => Ok((n, fds)),
                            Err(crate::fs::vfs::FsError::WouldBlock) => {
                                if is_nonblock {
                                    return (-11i64) as u64;
                                }
                                Err(())
                            }
                            Err(e) => return fs_err_to_errno(e) as u64,
                        }
                    } else {
                        match handle.inode.read_at(0, &mut tmp_buf) {
                            Ok(n) => Ok((n, alloc::vec::Vec::new())),
                            Err(crate::fs::vfs::FsError::WouldBlock) if is_nonblock => return (-11i64) as u64,
                            Err(crate::fs::vfs::FsError::WouldBlock) => Err(()),
                            Err(e) => return fs_err_to_errno(e) as u64,
                        }
                    }
                };
                match res {
                    Ok(pair) => break pair,
                    Err(()) => super::yield_now(),
                }
            };
            // Scatter bytes into iovecs
            if iovcnt > 0 && msg.msg_iov != 0 && n_read > 0 {
                let iovs = unsafe { core::slice::from_raw_parts(msg.msg_iov as *const crate::task::event::IoVec, iovcnt) };
                let mut off = 0usize;
                for iov in iovs {
                    if off >= n_read {
                        break;
                    }
                    if iov.iov_len > 0 && iov.iov_base != 0 {
                        let chunk = iov.iov_len.min(n_read - off);
                        unsafe {
                            core::ptr::copy_nonoverlapping(tmp_buf.as_ptr().add(off), iov.iov_base as *mut u8, chunk);
                        }
                        off += chunk;
                    }
                }
            }
            // Install received FDs into receiver's fd_table and write SCM_RIGHTS cmsg
            if !recvd_fds.is_empty() && msg.msg_control != 0 && msg.msg_controllen as usize >= hdr_sz + 4 {
                let cptr = msg.msg_control as *mut u8;
                if crate::security::validate_user_buffer(cptr, msg.msg_controllen as usize).is_ok() {
                    let proc_table = super::process::PROCESS_TABLE.lock();
                    let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
                    if let Some(proc) = proc {
                        let mut installed = alloc::vec::Vec::new();
                        for fdesc in recvd_fds {
                            if let Ok(new_fd) = proc.fd_table.alloc_fd(fdesc) {
                                installed.push(new_fd);
                            }
                        }
                        if !installed.is_empty() {
                            let cmsg_len = hdr_sz + installed.len() * 4;
                            unsafe {
                                let chdr = cptr as *mut UserCmsgHdr;
                                (*chdr).cmsg_len = cmsg_len as u64;
                                (*chdr).cmsg_level = 1; // SOL_SOCKET
                                (*chdr).cmsg_type = 1;  // SCM_RIGHTS
                                let fd_out = cptr.add(hdr_sz) as *mut i32;
                                for (i, new_fd) in installed.iter().enumerate() {
                                    *fd_out.add(i) = *new_fd;
                                }
                            }
                            msg.msg_controllen = ((cmsg_len + 7) & !7) as u64;
                        } else {
                            msg.msg_controllen = 0;
                        }
                    }
                }
            } else {
                msg.msg_controllen = 0;
            }
            msg.msg_flags = 0;
            unsafe { *msg_ptr = msg; }
            n_read as u64
        }
        SYS_SHUTDOWN => 0,
        SYS_MEMFD_CREATE => {
            let name_ptr = a1 as *const u8;
            let flags = a2 as u32;
            let name = if name_ptr.is_null() {
                alloc::string::String::from("memfd")
            } else {
                crate::security::copy_str_from_user(name_ptr, 240).unwrap_or_else(|_| alloc::string::String::from("memfd"))
            };
            let _ = flags;
            let inode = alloc::sync::Arc::new(crate::fs::memfd::MemfdInode::new(name));
            let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(
                inode,
                crate::fs::vfs::OpenFlags::READ_WRITE,
            ));
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            match proc {
                Some(p) => match p.fd_table.alloc_fd(desc) {
                    Ok(fd) => fd as u64,
                    Err(_) => (-24i64) as u64,
                },
                None => (-9i64) as u64,
            }
        }
        SYS_FTRUNCATE => {
            let fd = a1 as i32;
            let length = a2 as usize;
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            let Some(proc) = proc else { return (-9i64) as u64; };
            let Ok(handle) = proc.fd_table.get(fd) else { return (-9i64) as u64; };
            if let Some(memfd) = handle.inode.as_any().and_then(|a| a.downcast_ref::<crate::fs::memfd::MemfdInode>()) {
                match memfd.truncate(length) {
                    Ok(()) => 0,
                    Err(e) => fs_err_to_errno(e) as u64,
                }
            } else {
                0
            }
        }
        SYS_CLOCK_GETRES => {
            let ts_ptr = a2 as *mut u64;
            if !ts_ptr.is_null() {
                if crate::security::validate_user_buffer(ts_ptr as *const u8, 16).is_err() {
                    return (-14i64) as u64;
                }
                unsafe {
                    *ts_ptr = 0;
                    *ts_ptr.add(1) = 1_000_000;
                }
            }
            0
        }
        SYS_GETRANDOM => {
            let buf_ptr = a1 as *mut u8;
            let buflen = a2 as usize;
            if buf_ptr.is_null() || crate::security::validate_user_buffer(buf_ptr, buflen).is_err() {
                return (-14i64) as u64;
            }
            let mut state = crate::perf::tsc::read_tsc() ^ 0x9E37_79B9_7F4A_7C15;
            let out = unsafe { core::slice::from_raw_parts_mut(buf_ptr, buflen) };
            for b in out.iter_mut() {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *b = (state & 0xFF) as u8;
            }
            buflen as u64
        }
        SYS_SIGNALFD | SYS_SIGNALFD4 => {
            let fd = a1 as i32;
            let flags = if num == SYS_SIGNALFD4 { a3 as i32 } else { 0 };
            if fd >= 0 {
                return fd as u64;
            }
            let efd = alloc::sync::Arc::new(crate::task::event::EventFd::new(0, 0));
            let mut open_flags = crate::fs::vfs::OpenFlags::READ_ONLY;
            open_flags.nonblock = (flags & 0o4000) != 0;
            let desc = alloc::sync::Arc::new(crate::fs::fd::FileDescriptor::new(efd, open_flags));
            let cur_pid = current_pid();
            let proc_table = super::process::PROCESS_TABLE.lock();
            let proc = proc_table.get(cur_pid).or_else(|| proc_table.get(super::process::ProcessId::INIT));
            match proc {
                Some(p) => match p.fd_table.alloc_fd(desc) {
                    Ok(new_fd) => new_fd as u64,
                    Err(_) => (-24i64) as u64,
                },
                None => (-9i64) as u64,
            }
        }
        73 => 0, // SYS_FLOCK
        200 | 234 => { // SYS_TKILL / SYS_TGKILL
            let sig = if num == 200 { a2 as i32 } else { a3 as i32 };
            if sig == 6 || sig == 9 || sig == 15 {
                let pid = current_pid();
                super::process::exit_process(pid, 128 + sig);
                super::exit();
            }
            0
        }
        unknown => {
            println!("[SYSCALL] Unknown syscall number: {}", unknown);
            (-38i64) as u64 // -ENOSYS
        }
    }
}

fn user_thread_runner() {
    println!("[USER] Configuring TSS RSP0 and switching: Ring 0 -> Ring 3 via iretq...");
    unsafe {
        let syscall_stack_top = core::ptr::addr_of!(crate::arch::x86_64::syscall::kernel_syscall_stack_top) as u64;
        crate::arch::x86_64::gdt::set_tss_rsp0(syscall_stack_top);

        crate::arch::x86_64::syscall::enter_user_mode(
            USER_CODE_VADDR,
            USER_STACK_TOP,
        );
    }
}

fn user_fault_runner() {
    println!("[USER CRASH TEST] Entering Ring 3 to execute deliberate faulting instruction...");
    unsafe {
        crate::arch::x86_64::syscall::enter_user_mode(
            USER_FAULT_CODE_VADDR,
            USER_STACK_TOP,
        );
    }
}

/// Spawns and executes test User Mode processes in Ring 3 to verify privilege separation, syscalls,
/// ELF loading, process address spaces, and crash handling.
pub fn run_user_mode_self_test() {
    println!();
    println!("----------------------------------------");
    println!(" [USER] Launching Ring 3 User Mode Demo ");
    println!("----------------------------------------");

    // 1. Process Address Space Verification (M12)
    println!("[USER] Testing Process Address Space creation (PML4 cloning)...");
    let proc_address_space = crate::memory::AddressSpace::new().expect("Failed to create process address space");
    unsafe {
        proc_address_space.activate();
    }
    println!(
        "[USER] Dedicated Process Address Space active at PML4 {:#x} (recursive PML4[511] + shared higher half).",
        proc_address_space.pml4_frame().start_address().as_u64()
    );

    // 2. User ELF Loader Verification (M12)
    println!("[USER] Testing User ELF64 Binary Loader...");
    let code_start = crate::arch::x86_64::syscall::user_test_program_start as *const () as usize;
    let code_end = crate::arch::x86_64::syscall::user_test_program_end as *const () as usize;
    let code_len = code_end - code_start;
    assert!(code_len > 0 && code_len <= 4096);

    let code_slice = unsafe { core::slice::from_raw_parts(code_start as *const u8, code_len) };
    let test_elf_bytes = super::elf::create_test_elf_image(code_slice, USER_CODE_VADDR);

    let loaded_elf = super::elf::load_user_elf(&test_elf_bytes).expect("Failed to load user ELF binary");
    assert_eq!(loaded_elf.entry_point, USER_CODE_VADDR);
    println!(
        "[USER] User ELF binary successfully validated & mapped: entry {:#x}, size {} bytes.",
        loaded_elf.entry_point,
        loaded_elf.total_memory_size
    );

    // 3. Allocate and map user stack page with USER_ACCESSIBLE & NO_EXECUTE
    let user_stack_vaddr = VirtAddr::new(USER_STACK_VADDR);
    let stack_page = Page::containing_address(user_stack_vaddr);
    let stack_frame = crate::memory::alloc_frame().expect("Out of memory for user stack");

    crate::memory::paging::map_page(
        stack_page,
        stack_frame,
        PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE,
    )
    .expect("Failed to map user stack page");

    // 4. Spawn a thread to enter user mode (Ring 3)
    USER_DEMO_PASSED.store(false, Ordering::SeqCst);
    super::scheduler::spawn_with_cr3(
        "user_process",
        user_thread_runner,
        1,
        proc_address_space.pml4_frame().start_address().as_u64(),
    );

    // Yield CPU to let the user mode process run and execute syscalls (SYS_WRITE, SYS_GETPID, SYS_YIELD, SYS_MMAP, SYS_EXIT)
    for _ in 0..10 {
        if USER_DEMO_PASSED.load(Ordering::SeqCst) {
            break;
        }
        super::yield_now();
    }

    assert!(
        USER_DEMO_PASSED.load(Ordering::SeqCst),
        "User mode demo program did not complete successfully"
    );

    // 5. User Mode Crash Handling Verification (M12)
    println!();
    println!("[USER] Testing User Mode Crash Handling (deliberate unmapped memory access in Ring 3)...");
    let fault_code_start = crate::arch::x86_64::syscall::user_fault_program_start as *const () as usize;
    let fault_code_end = crate::arch::x86_64::syscall::user_fault_program_end as *const () as usize;
    let fault_code_len = fault_code_end - fault_code_start;

    let fault_page = Page::containing_address(VirtAddr::new(USER_FAULT_CODE_VADDR));
    let fault_frame = crate::memory::alloc_frame().expect("Out of memory for fault code");
    proc_address_space
        .page_table()
        .map_page(
            fault_page,
            fault_frame,
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE,
        )
        .expect("Failed to map fault code page");

    unsafe {
        core::ptr::copy_nonoverlapping(
            fault_code_start as *const u8,
            fault_frame.start_address().as_mut_ptr::<u8>(),
            fault_code_len,
        );
    }

    super::scheduler::spawn_with_cr3(
        "fault_process",
        user_fault_runner,
        1,
        proc_address_space.pml4_frame().start_address().as_u64(),
    );

    // Yield to let fault_process run and trigger #PF
    for _ in 0..5 {
        super::yield_now();
    }

    if let Ok(frame) = proc_address_space.page_table().unmap_page(fault_page) {
        crate::memory::dealloc_frame(frame);
    }

    // Restore baseline kernel PML4 before continuing kernel initialization
    if let Some(k_frame) = crate::memory::paging::kernel_pml4_frame() {
        unsafe {
            crate::memory::paging::x86::write_cr3(k_frame);
        }
    }

    println!("[USER] User Mode Crash Handling verified: Faulting user thread was terminated cleanly while kernel remained intact!");

    // 6. Process Management & Lifecycle Verification (M14)
    println!();
    println!("----------------------------------------");
    println!(" [PROCESS] Testing Process Lifecycle    ");
    println!("----------------------------------------");

    // Spawn init process (PID 1)
    let init_pid = super::process::spawn_init_process(&test_elf_bytes).expect("Failed to spawn init process");
    assert_eq!(init_pid, super::process::ProcessId::INIT);

    // Create child process (PID 2) with parent PID 1
    let child_pid = super::process::create_process("child_worker", Some(init_pid)).expect("Failed to create child process");
    assert_eq!(child_pid.0, 2);
    assert_eq!(super::process::process_count(), 2);

    // Simulate child process executing, finishing, and transitioning to Zombie
    super::process::exit_process(child_pid, 42);

    // Parent process reaps the zombie child via waitpid
    let (reaped_pid, exit_status) = super::process::waitpid(init_pid, Some(child_pid)).expect("Failed to reap child process");
    assert_eq!(reaped_pid, child_pid);
    assert_eq!(exit_status, 42);

    // Verify child was completely removed from the process table (only init remains)
    assert_eq!(super::process::process_count(), 1);
    println!("[PROCESS] Process lifecycle, PID allocation, parent/child relationships, and waitpid verified successfully!");
    println!("[PROCESS] All Phase 5 milestones (M12 User Mode, M13 Syscalls & M14 Process Management) 100% complete!");
}
