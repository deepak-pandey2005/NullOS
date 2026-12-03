//! Kernel Core Unit Tests (Phase 19 - M42).
//!
//! Exercises fundamental kernel algorithms and invariants directly:
//! - Physical Memory Manager frame allocation / deallocation conservation
//! - O(1) Priority Bitmap RunQueue scheduling order & work-stealing
//! - Segregated SlabPool size-class mapping & alloc/free roundtrip
//! - USTAR octal parser, VFS path canonicalizer (`clean_path`), & NPKG CRC-32 IEEE vector
//! - Spinlock exclusive state mutation

use super::SuiteCounts;
use crate::fs::tar::parse_octal;
use crate::fs::vfs::clean_path;
use crate::memory::{alloc_frame, dealloc_frame, stats as mem_stats, PAGE_SIZE_4K};
use crate::perf::opt::mem_opt::GLOBAL_SLAB_POOL;
use crate::perf::opt::sched_opt::{O1PriorityRunQueue, SchedTaskEntry};
use crate::sync::Spinlock;
// (Custom npkg tests removed in favor of standard USTAR initramfs)
use alloc::vec::Vec;

/// Executes core kernel data-structure & allocator unit tests.
pub fn run() -> SuiteCounts {
    crate::println!("[M42/UNIT] Running core kernel unit tests...");
    let mut passed = 0usize;
    let mut failed = 0usize;

    macro_rules! check {
        ($cond:expr, $label:expr) => {
            if $cond {
                passed += 1;
            } else {
                crate::println!("[M42/UNIT] FAIL: {}", $label);
                failed += 1;
            }
        };
    }

    // 1. PMM frame allocation + deallocation count conservation
    if let Some(before) = mem_stats() {
        let mut frames = Vec::with_capacity(8);
        let mut aligned_ok = true;
        for _ in 0..8 {
            if let Some(f) = alloc_frame() {
                if !f.start_address().is_aligned(PAGE_SIZE_4K) {
                    aligned_ok = false;
                }
                frames.push(f);
            }
        }
        check!(frames.len() == 8 && aligned_ok, "PMM 8-frame aligned allocation");
        for f in frames {
            dealloc_frame(f);
        }
        if let Some(after) = mem_stats() {
            check!(after.free_frames == before.free_frames, "PMM free frame conservation");
        } else {
            failed += 1;
        }
    } else {
        failed += 1;
    }

    // 2. O(1) Priority RunQueue priority extraction and work stealing
    let mut rq_src = O1PriorityRunQueue::new();
    let mut rq_dst = O1PriorityRunQueue::new();
    rq_src.push(SchedTaskEntry { tid: 101, priority: 30, vruntime_ns: 500, cpu_affinity: u16::MAX });
    rq_src.push(SchedTaskEntry { tid: 102, priority: 4, vruntime_ns: 100, cpu_affinity: u16::MAX });
    rq_src.push(SchedTaskEntry { tid: 103, priority: 15, vruntime_ns: 200, cpu_affinity: u16::MAX });

    let popped_top = rq_src.pop_highest();
    check!(popped_top.map(|t| t.tid) == Some(102), "O(1) runqueue picks highest priority (min numeric priority)");
    let stole = O1PriorityRunQueue::steal_for_idle_cpu(&mut rq_src, &mut rq_dst);
    check!(stole && rq_dst.len() == 1 && rq_src.len() == 1, "O(1) work-stealing migrates task cleanly");
    let _ = rq_src.pop_highest();
    let _ = rq_dst.pop_highest();
    check!(rq_src.is_empty() && rq_dst.is_empty(), "O(1) runqueues drained to empty");

    // 3. Segregated slab cache alloc/free roundtrip
    if let Some((cls_idx, slot, ptr)) = GLOBAL_SLAB_POOL.alloc(96) {
        check!(!ptr.is_null(), "SlabPool non-null allocation");
        unsafe { ptr.write_bytes(0x5A, 96); }
        GLOBAL_SLAB_POOL.free(cls_idx, slot);
        passed += 1;
    } else {
        check!(false, "SlabPool alloc(96) must succeed");
    }

    // 4. TAR octal parser boundary & error cases
    check!(parse_octal(b"0000755\0") == Some(0o755), "TAR parse_octal 0755");
    check!(parse_octal(b"   0012\0") == Some(0o12), "TAR parse_octal leading spaces");
    check!(parse_octal(b"0000000\0") == Some(0), "TAR parse_octal zero");
    check!(parse_octal(b"0999\0").is_none(), "TAR parse_octal rejects non-octal '9'");

    // 5. VFS path normalization (`clean_path`)
    check!(clean_path("/bin//./cat.elf") == "/bin/cat.elf", "clean_path double-slash & dot");
    check!(clean_path("/a/b/../c/./d/..") == "/a/c", "clean_path parent '..' traversal");
    check!(clean_path("/../../..") == "/", "clean_path clamps root '..'");

    // 6. IEEE CRC-32 standard test vector ("123456789" -> 0xCBF43926)
    fn crc32_ieee_local(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg() & 0xEDB8_8320;
                crc = (crc >> 1) ^ mask;
            }
        }
        !crc
    }
    check!(crc32_ieee_local(b"123456789") == 0xCBF4_3926, "CRC-32 IEEE standard vector");

    // 7. Spinlock atomic exclusivity invariant
    let lock = Spinlock::new(0u64);
    for _ in 0..100 {
        *lock.lock() += 3;
    }
    check!(*lock.lock() == 300, "Spinlock mutual exclusion arithmetic");

    // 8. AddressSpace::new / map_page / clone_user / Drop frame conservation & SHARED flag safety
    if let Some(before) = mem_stats() {
        let mut ok = true;
        {
            if let Ok(as1) = crate::memory::AddressSpace::new() {
                let mut kpt = as1.page_table();
                let flags = crate::memory::PageTableFlags::PRESENT
                    | crate::memory::PageTableFlags::WRITABLE
                    | crate::memory::PageTableFlags::USER_ACCESSIBLE;
                for vaddr in [0x0040_2000u64, 0x6000_0000u64, 0x7000_f000u64] {
                    if let Some(f) = alloc_frame() {
                        if kpt.map_page(
                            crate::memory::Page::containing_address(crate::memory::VirtAddr::new(vaddr)),
                            f,
                            flags,
                        ).is_err() {
                            dealloc_frame(f);
                            ok = false;
                        }
                    } else {
                        ok = false;
                    }
                }
                if let Ok(as2) = as1.clone_user() {
                    drop(as2);
                } else {
                    ok = false;
                }
            } else {
                ok = false;
            }
        }
        if let Some(after) = mem_stats() {
            check!(ok && after.free_frames == before.free_frames, "AddressSpace new/map/clone_user/Drop frame conservation");
        } else {
            failed += 1;
        }
    } else {
        failed += 1;
    }

    // 9. AddressSpace::drop must not free PageTableFlags::SHARED leaf frames (SHM)
    if let Some(before) = mem_stats() {
        if let Some(shared_frame) = alloc_frame() {
            let shared_flags = crate::memory::PageTableFlags::PRESENT
                | crate::memory::PageTableFlags::WRITABLE
                | crate::memory::PageTableFlags::USER_ACCESSIBLE
                | crate::memory::PageTableFlags::SHARED;
            let page = crate::memory::Page::containing_address(crate::memory::VirtAddr::new(0x6001_0000));
            let mut mapped_ok = true;
            if let Ok(as1) = crate::memory::AddressSpace::new() {
                if as1.page_table().map_page(page, shared_frame, shared_flags).is_err() {
                    mapped_ok = false;
                }
                if let Ok(as2) = as1.clone_user() {
                    drop(as2);
                } else {
                    mapped_ok = false;
                }
                drop(as1);
            } else {
                mapped_ok = false;
            }
            let mid = mem_stats().map(|s| s.free_frames).unwrap_or(0);
            let not_freed_by_drop = mid == before.free_frames - 1;
            dealloc_frame(shared_frame);
            let end = mem_stats().map(|s| s.free_frames).unwrap_or(0);
            check!(mapped_ok && not_freed_by_drop && end == before.free_frames, "AddressSpace::drop preserves SHARED frames");
        } else {
            failed += 1;
        }
    } else {
        failed += 1;
    }

    // 10. execve_current_process failure rollback preserves CR3 & frames
    {
        let (cr3_before, _) = crate::memory::paging::x86::read_cr3();
        let res_missing = crate::task::process::execve_current_process("/__no_such_elf__", &[], &[]);
        let (cr3_after, _) = crate::memory::paging::x86::read_cr3();
        check!(res_missing == Err(-2) && cr3_before == cr3_after, "execve ENOENT rollback preserves CR3");
    }

    // 11. exit_process reparents surviving children to INIT
    {
        let reparent_ok = if let Ok(p_pid) = crate::task::process::create_process("m42_parent", None) {
            if let Ok(c_pid) = crate::task::process::create_process("m42_child", Some(p_pid)) {
                crate::task::process::exit_process(p_pid, 0);
                let mut table = crate::task::process::PROCESS_TABLE.lock();
                let child_reparented = table
                    .get(c_pid)
                    .map(|c| c.parent_pid == Some(crate::task::process::ProcessId::INIT))
                    .unwrap_or(false);
                let parent_cleared = table
                    .get(p_pid)
                    .map(|p| p.children.is_empty())
                    .unwrap_or(false);
                if let Some(init) = table.get_mut(crate::task::process::ProcessId::INIT) {
                    init.children.retain(|&id| id != c_pid);
                }
                table.remove(c_pid);
                table.remove(p_pid);
                child_reparented && parent_cleared
            } else {
                crate::task::process::PROCESS_TABLE.lock().remove(p_pid);
                false
            }
        } else {
            false
        };
        check!(reparent_ok, "exit_process reparents surviving children to INIT");
    }

    // 12. PipeBuffer::read returns WouldBlock when empty with open writer, then Ok(0) on EOF
    {
        let (rfd, wfd) = crate::ipc::create_pipe();
        let mut buf = [0u8; 8];
        let would_block = matches!(rfd.read(&mut buf), Err(crate::fs::vfs::FsError::WouldBlock));
        drop(wfd);
        let eof = matches!(rfd.read(&mut buf), Ok(0));
        check!(would_block && eof, "PipeBuffer::read WouldBlock with writer, EOF on close");
    }

    // 13. RamDirectory::rename across directories
    {
        use crate::fs::vfs::{FileType, Inode};
        let d1: alloc::sync::Arc<dyn Inode> = alloc::sync::Arc::new(crate::fs::initramfs::RamDirectory::new(0o755));
        let d2: alloc::sync::Arc<dyn Inode> = alloc::sync::Arc::new(crate::fs::initramfs::RamDirectory::new(0o755));
        let created = d1.create("alpha.txt", FileType::File);
        let write_ok = created.as_ref().map(|f| f.write_at(0, b"hi").is_ok()).unwrap_or(false);
        let ren_ok = d1.rename("alpha.txt", &d2, "beta.txt").is_ok();
        let gone_src = matches!(d1.lookup("alpha.txt"), Err(crate::fs::vfs::FsError::NotFound));
        let mut rbuf = [0u8; 4];
        let read_dst = d2.lookup("beta.txt").map(|f| f.read_at(0, &mut rbuf) == Ok(2) && &rbuf[..2] == b"hi").unwrap_or(false);
        check!(write_ok && ren_ok && gone_src && read_dst, "RamDirectory::rename moves entry across directories");
    }

    // 14. unmap_user_page unmaps USER_ACCESSIBLE page and ignores kernel-only page
    {
        let as1 = crate::memory::AddressSpace::new().unwrap();
        let u_page = crate::memory::address::Page::containing_address(crate::memory::address::VirtAddr::new(0x0000_6001_0000));
        let u_frame = crate::memory::alloc_frame().unwrap();
        let u_flags = crate::memory::PageTableFlags::PRESENT
            | crate::memory::PageTableFlags::WRITABLE
            | crate::memory::PageTableFlags::USER_ACCESSIBLE;
        let mapped = as1.page_table().map_page(u_page, u_frame, u_flags).is_ok();
        let unmapped = as1.page_table().unmap_user_page(u_page);
        let ok_user = matches!(unmapped, Some((f, fl)) if f == u_frame && fl.contains(crate::memory::PageTableFlags::USER_ACCESSIBLE));
        let kernel_page = crate::memory::address::Page::containing_address(crate::memory::address::VirtAddr::new(0x0020_0000));
        let kernel_blocked = as1.page_table().unmap_user_page(kernel_page).is_none();
        crate::memory::dealloc_frame(u_frame);
        drop(as1);
        check!(mapped && ok_user && kernel_blocked, "unmap_user_page unmaps user pages only");
    }

    // 15. Syscall ABI checks: unknown -> -ENOSYS (-38), getcwd(NULL) -> -EFAULT (-14), munmap(unaligned) -> -EINVAL (-22), pipe(NULL) -> -EFAULT (-14), readv/writev(0) -> 0
    {
        let ret_enosys = crate::task::syscall::syscall_dispatcher(9999, 0, 0, 0, 0, 0, 0) as i64;
        let ret_getcwd_null = crate::task::syscall::syscall_dispatcher(79, 0, 64, 0, 0, 0, 0) as i64;
        let ret_munmap_bad = crate::task::syscall::syscall_dispatcher(crate::task::syscall::SYS_MUNMAP, 0x6000_0001, 4096, 0, 0, 0, 0) as i64;
        let ret_pipe_null = crate::task::syscall::syscall_dispatcher(crate::task::syscall::SYS_PIPE, 0, 0, 0, 0, 0, 0) as i64;
        let ret_readv_zero = crate::task::syscall::syscall_dispatcher(crate::task::syscall::SYS_READV, 0, 0, 0, 0, 0, 0) as i64;
        let ret_writev_zero = crate::task::syscall::syscall_dispatcher(crate::task::syscall::SYS_WRITEV, 1, 0, 0, 0, 0, 0) as i64;
        let ret_unlinkat_bad = crate::task::syscall::syscall_dispatcher(263, 0, 0, 0x1234, 0, 0, 0) as i64;
        check!(
            ret_enosys == -38
                && ret_getcwd_null == -14
                && ret_munmap_bad == -22
                && ret_pipe_null == -14
                && ret_readv_zero == 0
                && ret_writev_zero == 0
                && ret_unlinkat_bad == -22,
            "Syscall ABI returns -ENOSYS, -EFAULT, -EINVAL, and zero-iovec 0"
        );
    }

    // 16. RamDirectory::rename rejects dir-over-file and file-over-dir
    {
        use crate::fs::vfs::{FileType, FsError, Inode};
        let d: alloc::sync::Arc<dyn Inode> = alloc::sync::Arc::new(crate::fs::initramfs::RamDirectory::new(0o755));
        let ok_create = d.create("f", FileType::File).is_ok() && d.create("sub", FileType::Directory).is_ok();
        let dir_over_file = matches!(d.rename("sub", &d, "f"), Err(FsError::NotADirectory));
        let file_over_dir = matches!(d.rename("f", &d, "sub"), Err(FsError::IsADirectory));
        check!(ok_create && dir_over_file && file_over_dir, "RamDirectory::rename enforces file/dir type compatibility");
    }

    // 17. SYS_IOCTL returns -ENOTTY (-25) on non-tty (pipe) fd
    {
        let (rfd, wfd) = crate::ipc::create_pipe();
        let pid = crate::task::syscall::current_pid();
        let fd_num = {
            let table = crate::task::process::PROCESS_TABLE.lock();
            table.get(pid).and_then(|p| p.fd_table.alloc_fd(rfd).ok())
        };
        let ioctl_ret = if let Some(fd) = fd_num {
            let r = crate::task::syscall::syscall_dispatcher(crate::task::syscall::SYS_IOCTL, fd as u64, 0x5401, 0, 0, 0, 0) as i64;
            let _ = crate::task::syscall::syscall_dispatcher(crate::task::syscall::SYS_CLOSE, fd as u64, 0, 0, 0, 0, 0);
            r
        } else {
            0
        };
        drop(wfd);
        check!(ioctl_ret == -25, "SYS_IOCTL returns -ENOTTY (-25) on pipe fd");
    }

    // 18. SYS_MMAP + SYS_MUNMAP round-trip in active address space
    {
        let mapped_addr = crate::task::syscall::syscall_dispatcher(
            crate::task::syscall::SYS_MMAP,
            0,
            4096,
            crate::task::syscall::PROT_READ | crate::task::syscall::PROT_WRITE,
            0x22,
            (-1i64) as u64,
            0,
        );
        let mapped_ok = mapped_addr >= 0x6000_0000 && (mapped_addr & 0xFFF) == 0;
        let unmap_ret = if mapped_ok {
            crate::task::syscall::syscall_dispatcher(crate::task::syscall::SYS_MUNMAP, mapped_addr, 4096, 0, 0, 0, 0) as i64
        } else {
            -1
        };
        let page = crate::memory::address::Page::containing_address(crate::memory::address::VirtAddr::new(mapped_addr));
        let still_mapped = crate::memory::paging::unmap_user_page(page).is_some();
        check!(mapped_ok && unmap_ret == 0 && !still_mapped, "SYS_MMAP + SYS_MUNMAP unmaps and frees user page");
    }

    // 19. PT_INTERP validation & dynamic linker loading (AT_BASE / AT_ENTRY)
    {
        use crate::task::elf::{
            Elf64Header, Elf64ProgramHeader, ET_DYN, PT_INTERP, PT_LOAD, PF_R, PF_X,
            load_user_elf, validate_user_elf_headers,
        };
        let build_interp_elf = |interp: &[u8], filesz_override: Option<u64>| -> alloc::vec::Vec<u8> {
            let hdr_sz = core::mem::size_of::<Elf64Header>();
            let ph_sz = core::mem::size_of::<Elf64ProgramHeader>();
            let interp_off = hdr_sz + 2 * ph_sz;
            let code_off = (interp_off + interp.len() + 15) & !15;
            let total = code_off + 16;
            let mut buf = alloc::vec![0u8; total];

            let mut hdr = Elf64Header {
                e_ident: [0; 16],
                e_type: ET_DYN,
                e_machine: 0x3E,
                e_version: 1,
                e_entry: 0x1000,
                e_phoff: hdr_sz as u64,
                e_shoff: 0,
                e_flags: 0,
                e_ehsize: hdr_sz as u16,
                e_phentsize: ph_sz as u16,
                e_phnum: 2,
                e_shentsize: 0,
                e_shnum: 0,
                e_shstrndx: 0,
            };
            hdr.e_ident[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
            hdr.e_ident[4] = 2;
            hdr.e_ident[5] = 1;
            hdr.e_ident[6] = 1;

            let ph_interp = Elf64ProgramHeader {
                p_type: PT_INTERP,
                p_flags: PF_R,
                p_offset: interp_off as u64,
                p_vaddr: interp_off as u64,
                p_paddr: interp_off as u64,
                p_filesz: filesz_override.unwrap_or(interp.len() as u64),
                p_memsz: filesz_override.unwrap_or(interp.len() as u64),
                p_align: 1,
            };
            let ph_load = Elf64ProgramHeader {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_X,
                p_offset: 0,
                p_vaddr: 0,
                p_paddr: 0,
                p_filesz: total as u64,
                p_memsz: 0x2000,
                p_align: 0x1000,
            };

            unsafe {
                core::ptr::write_unaligned(buf.as_mut_ptr() as *mut Elf64Header, hdr);
                core::ptr::write_unaligned(buf.as_mut_ptr().add(hdr_sz) as *mut Elf64ProgramHeader, ph_interp);
                core::ptr::write_unaligned(buf.as_mut_ptr().add(hdr_sz + ph_sz) as *mut Elf64ProgramHeader, ph_load);
            }
            buf[interp_off..interp_off + interp.len()].copy_from_slice(interp);
            buf[code_off] = 0xC3; // ret
            buf
        };

        let bad_zero = build_interp_elf(b"/lib/ld-musl-x86_64.so.1\0", Some(0));
        let bad_huge = build_interp_elf(b"/lib/ld-musl-x86_64.so.1\0", Some(300));
        let missing_elf = build_interp_elf(b"/__missing_interp__.so\0", None);

        let val_rejects = validate_user_elf_headers(&bad_zero).is_err()
            && validate_user_elf_headers(&bad_huge).is_err();

        let (orig_cr3, _) = crate::memory::paging::x86::read_cr3();
        let missing_ok = if let Ok(tmp_as) = crate::memory::address_space::AddressSpace::new() {
            unsafe { tmp_as.activate(); }
            let res = load_user_elf(&missing_elf);
            unsafe { crate::memory::paging::x86::write_cr3(orig_cr3); }
            drop(tmp_as);
            res.is_err()
        } else {
            false
        };

        let musl_ok = if crate::fs::vfs::VFS.resolve_path("/lib/ld-musl-x86_64.so.1").is_ok() {
            let valid_elf = build_interp_elf(b"/lib/ld-musl-x86_64.so.1\0", None);
            if let Ok(tmp_as) = crate::memory::address_space::AddressSpace::new() {
                unsafe { tmp_as.activate(); }
                let res = load_user_elf(&valid_elf);
                unsafe { crate::memory::paging::x86::write_cr3(orig_cr3); }
                drop(tmp_as);
                match res {
                    Ok(loaded) => {
                        loaded.interp_base == 0x4000_0000
                            && loaded.main_entry == 0x40_1000
                            && loaded.entry_point > 0x4000_0000
                    }
                    Err(_) => false,
                }
            } else {
                false
            }
        } else {
            true
        };

        check!(val_rejects && missing_ok && musl_ok, "PT_INTERP validation, error path, and ld-musl AT_BASE loading");
    }

    crate::println!("[M42/UNIT] Completed: passed={}, failed={}", passed, failed);
    SuiteCounts::record(passed, failed)
}
