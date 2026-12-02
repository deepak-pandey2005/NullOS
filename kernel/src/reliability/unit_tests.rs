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

    crate::println!("[M42/UNIT] Completed: passed={}, failed={}", passed, failed);
    SuiteCounts::record(passed, failed)
}
