//! # ELF64 User Binary Loader
//!
//! ## Overview
//! The NullOS ELF loader reads Executable and Linkable Format (ELF) 64-bit binaries
//! compiled for x86_64, parsing program headers and establishing isolated process address
//! space mappings before transitioning the CPU to Ring 3 user mode.
//!
//! ## ELF Loading Pipeline:
//! 1. **Header Validation**:
//!    - Verifies 4-byte magic signature `[0x7F, 'E', 'L', 'F']`.
//!    - Ensures 64-bit class (`ELFCLASS64 = 2`) and little-endian data encoding (`ELFDATA2LSB = 1`).
//!    - Asserts AMD x86_64 machine architecture (`EM_X86_64 = 0x3E`).
//!    - Confirms executable or shared library object type (`ET_EXEC` or `ET_DYN`).
//! 2. **Segment Scanning (`PT_LOAD`)**:
//!    - Iterates over all program headers, selecting loadable segments (`p_type == PT_LOAD`).
//!    - Enforces user-space address boundary: `p_vaddr < 0x0000_8000_0000_0000` (128 TiB canonical user ceiling).
//! 3. **Page Frame Allocation & Virtual Mapping**:
//!    - For each 4 KiB page spanned by `[p_vaddr, p_vaddr + p_memsz)`:
//!      - Allocates a zeroed physical frame from the PMM.
//!      - Temporarily maps the page as writable.
//!      - Copies `p_filesz` bytes from the ELF file offset.
//!      - Zero-fills remaining `.bss` memory (`p_memsz - p_filesz`).
//!      - Remaps the page with strict final permissions (`PF_R`, `PF_W`, `PF_X` -> `WRITABLE`, `NO_EXECUTE`).
//! 4. **Entry Point Resolution**:
//!    - Returns `header.e_entry` for CPU execution.

use crate::memory::address::{Page, PhysFrame, VirtAddr, PAGE_SIZE_4K};
use crate::memory::PageTableFlags;
use alloc::vec::Vec;
use core::ptr;

/// ELF magic identifier bytes (`\x7fELF`).
pub const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
/// ELF 64-bit architecture class.
pub const ELFCLASS64: u8 = 2;
/// ELF 2's complement little-endian data encoding.
pub const ELFDATA2LSB: u8 = 1;
/// AMD x86_64 machine target architecture.
pub const EM_X86_64: u16 = 0x3E;
/// Executable ELF file type.
pub const ET_EXEC: u16 = 2;
/// Shared object / dynamic library ELF file type.
pub const ET_DYN: u16 = 3;

/// Loadable segment type identifier in program headers.
pub const PT_LOAD: u32 = 1;
/// Dynamic linker / interpreter path segment type in program headers.
pub const PT_INTERP: u32 = 3;
/// Segment execute permission flag.
pub const PF_X: u32 = 1;
/// Segment write permission flag.
pub const PF_W: u32 = 2;
/// Segment read permission flag.
pub const PF_R: u32 = 4;

/// Standard 64-bit ELF file header (64 bytes).
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct Elf64Header {
    /// ELF identification bytes (magic, class, endianness, version).
    pub e_ident: [u8; 16],
    /// Object file type (ET_EXEC, ET_DYN, etc.).
    pub e_type: u16,
    /// Target CPU architecture.
    pub e_machine: u16,
    /// Object file version.
    pub e_version: u32,
    /// Virtual memory entry point address where execution begins.
    pub e_entry: u64,
    /// File offset to the program header table in bytes.
    pub e_phoff: u64,
    /// File offset to the section header table in bytes.
    pub e_shoff: u64,
    /// Processor-specific flags.
    pub e_flags: u32,
    /// Size of this ELF header in bytes (64 bytes).
    pub e_ehsize: u16,
    /// Size of a program header table entry in bytes (56 bytes).
    pub e_phentsize: u16,
    /// Number of entries in the program header table.
    pub e_phnum: u16,
    /// Size of a section header table entry in bytes.
    pub e_shentsize: u16,
    /// Number of entries in the section header table.
    pub e_shnum: u16,
    /// Section header table index of the section name string table.
    pub e_shstrndx: u16,
}

/// Standard 64-bit ELF program header (56 bytes).
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct Elf64ProgramHeader {
    /// Segment type (PT_LOAD, PT_DYNAMIC, PT_INTERP, etc.).
    pub p_type: u32,
    /// Segment permission flags (PF_R, PF_W, PF_X).
    pub p_flags: u32,
    /// File offset where segment data resides.
    pub p_offset: u64,
    /// Target virtual address where the segment is to be loaded.
    pub p_vaddr: u64,
    /// Physical address (ignored on systems with paging).
    pub p_paddr: u64,
    /// Size of segment data in the file image.
    pub p_filesz: u64,
    /// Size of segment in memory (>= p_filesz; excess is zeroed .bss).
    pub p_memsz: u64,
    /// Required memory alignment boundary (e.g. 0x1000 for 4 KiB pages).
    pub p_align: u64,
}

/// Information returned upon successful loading of an ELF binary image.
#[derive(Debug, Clone, Copy)]
pub struct LoadedUserElf {
    /// Resolved virtual entry address where CPU execution starts
    /// (for dynamically linked binaries with `PT_INTERP`, this is the interpreter's entry point).
    pub entry_point: u64,
    /// Original main executable entry point (`AT_ENTRY`).
    pub main_entry: u64,
    /// Base virtual address where the `PT_INTERP` interpreter was loaded (`AT_BASE`), or 0 if none.
    pub interp_base: u64,
    /// Lowest virtual load address among all mapped segments.
    pub load_base: u64,
    /// Total virtual memory span consumed by mapped segments.
    pub total_memory_size: u64,
    /// Virtual address of the ELF program header table in memory (`AT_PHDR`).
    pub phdr_vaddr: u64,
    /// Size of a single program header entry in bytes (`AT_PHENT`).
    pub phent: u64,
    /// Number of program header entries (`AT_PHNUM`).
    pub phnum: u64,
}

/// Parses and validates ELF64 user executable headers and Program Header bounds without mapping pages.
///
/// Uses overflow-safe arithmetic (`checked_mul`/`checked_add`) so corrupted or fuzzed ELF files
/// are rejected cleanly with `Err(...)` instead of panicking or overflowing buffer bounds.
pub fn validate_user_elf_headers(elf_data: &[u8]) -> Result<Elf64Header, &'static str> {
    if elf_data.len() < core::mem::size_of::<Elf64Header>() {
        return Err("ELF file too small for 64-bit header");
    }

    let header_ptr = elf_data.as_ptr() as *const Elf64Header;
    let header = unsafe { ptr::read_unaligned(header_ptr) };

    if header.e_ident[0..4] != ELF_MAGIC {
        return Err("Invalid ELF magic identifier");
    }
    if header.e_ident[4] != ELFCLASS64 {
        return Err("Unsupported ELF class (must be 64-bit)");
    }
    if header.e_ident[5] != ELFDATA2LSB {
        return Err("Unsupported ELF endianness (must be little-endian)");
    }
    if header.e_machine != EM_X86_64 {
        return Err("Unsupported ELF target architecture (must be x86_64)");
    }
    if header.e_type != ET_EXEC && header.e_type != ET_DYN {
        return Err("Unsupported ELF object type (must be ET_EXEC or ET_DYN)");
    }

    let ph_offset = usize::try_from(header.e_phoff).map_err(|_| "ELF phoff overflow")?;
    let ph_count = header.e_phnum as usize;
    let ph_size = header.e_phentsize as usize;

    if ph_count > 0 && ph_size < core::mem::size_of::<Elf64ProgramHeader>() {
        return Err("Invalid ELF program header entry size");
    }
    let ph_table_bytes = ph_count
        .checked_mul(ph_size)
        .ok_or("ELF program header table size overflow")?;
    let ph_table_end = ph_offset
        .checked_add(ph_table_bytes)
        .ok_or("ELF program header table end overflow")?;
    if ph_table_end > elf_data.len() {
        return Err("ELF program header table exceeds file bounds");
    }

    for i in 0..ph_count {
        let entry_offset = ph_offset + i * ph_size;
        let ph_ptr = unsafe { elf_data.as_ptr().add(entry_offset) as *const Elf64ProgramHeader };
        let ph = unsafe { ptr::read_unaligned(ph_ptr) };
        if ph.p_type == PT_LOAD && ph.p_memsz > 0 {
            if ph.p_vaddr >= 0x0000_8000_0000_0000 {
                return Err("User ELF segment attempted mapping into kernel address space");
            }
            if ph.p_filesz > ph.p_memsz {
                return Err("ELF segment file size exceeds memory size");
            }
            let _ = ph
                .p_vaddr
                .checked_add(ph.p_memsz)
                .ok_or("ELF segment virtual span overflow")?;
            let seg_off = usize::try_from(ph.p_offset).map_err(|_| "ELF segment offset overflow")?;
            let seg_filesz = usize::try_from(ph.p_filesz).map_err(|_| "ELF segment filesz overflow")?;
            let seg_end = seg_off
                .checked_add(seg_filesz)
                .ok_or("ELF segment file span overflow")?;
            if seg_end > elf_data.len() {
                return Err("ELF segment payload exceeds file bounds");
            }
        } else if ph.p_type == PT_INTERP {
            if ph.p_filesz == 0 || ph.p_filesz > 256 {
                return Err("ELF PT_INTERP size out of bounds");
            }
            let seg_off = usize::try_from(ph.p_offset).map_err(|_| "ELF PT_INTERP offset overflow")?;
            let seg_filesz = usize::try_from(ph.p_filesz).map_err(|_| "ELF PT_INTERP filesz overflow")?;
            let seg_end = seg_off
                .checked_add(seg_filesz)
                .ok_or("ELF PT_INTERP span overflow")?;
            if seg_end > elf_data.len() {
                return Err("ELF PT_INTERP exceeds file bounds");
            }
        }
    }

    Ok(header)
}

/// Internal helper that maps all `PT_LOAD` segments of an ELF64 image into the active address space.
///
/// If `forced_base` is `Some(base)`, all `PT_LOAD` segments and `e_entry` are offset by `base`
/// (used for `PT_INTERP` dynamic linkers such as `/lib/ld-musl-x86_64.so.1`).
fn load_elf_image(
    elf_data: &[u8],
    forced_base: Option<u64>,
) -> Result<(u64, u64, u64, u64, u64, u64, Option<alloc::string::String>), &'static str> {
    let header = validate_user_elf_headers(elf_data)?;
    let ph_offset = header.e_phoff as usize;
    let ph_count = header.e_phnum as usize;
    let ph_size = header.e_phentsize as usize;

    // For Position-Independent Executables (ET_DYN), default load base if segments start at 0
    let is_pie = header.e_type == ET_DYN;
    if forced_base.is_some() && !is_pie {
        return Err("PT_INTERP dynamic linker must be ET_DYN");
    }
    let pie_base: u64 = forced_base.unwrap_or(0x0000_0000_0040_0000);

    let mut min_vaddr = u64::MAX;
    let mut max_vaddr = 0u64;
    let mut phdr_vaddr: Option<u64> = None;
    let mut interp_path: Option<alloc::string::String> = None;

    for i in 0..ph_count {
        let entry_offset = ph_offset + i * ph_size;
        let ph_ptr = unsafe { elf_data.as_ptr().add(entry_offset) as *const Elf64ProgramHeader };
        let ph = unsafe { ptr::read_unaligned(ph_ptr) };

        if ph.p_type == PT_INTERP && forced_base.is_none() && interp_path.is_none() {
            let off = ph.p_offset as usize;
            let sz = ph.p_filesz as usize;
            let raw = &elf_data[off..off + sz];
            let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let s = core::str::from_utf8(&raw[..nul])
                .map_err(|_| "Invalid UTF-8 in PT_INTERP path")?;
            if !s.is_empty() {
                interp_path = Some(alloc::string::String::from(s));
            }
        }

        if ph.p_type == PT_LOAD && ph.p_memsz > 0 {
            let seg_vaddr = if let Some(base) = forced_base {
                ph.p_vaddr.checked_add(base).ok_or("ELF interpreter vaddr overflow")?
            } else if is_pie && ph.p_vaddr < pie_base {
                ph.p_vaddr + pie_base
            } else {
                ph.p_vaddr
            };

            if phdr_vaddr.is_none()
                && header.e_phoff >= ph.p_offset
                && header.e_phoff < ph.p_offset.saturating_add(ph.p_filesz)
            {
                phdr_vaddr = Some(seg_vaddr + (header.e_phoff - ph.p_offset));
            }

            // Verify entire segment span is in canonical user space (< 128 TiB)
            let seg_end_vaddr = seg_vaddr
                .checked_add(ph.p_memsz)
                .ok_or("ELF segment virtual span overflow")?;
            if seg_vaddr == 0 || seg_end_vaddr > 0x0000_8000_0000_0000 {
                return Err("User ELF segment attempted mapping into NULL or kernel address space");
            }

            let start_vaddr = seg_vaddr & !0xFFF; // Page-align
            let end_vaddr = seg_end_vaddr
                .checked_add(PAGE_SIZE_4K - 1)
                .ok_or("ELF segment page-align overflow")?
                & !0xFFF;

            let mut page_flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
            if (ph.p_flags & PF_W) != 0 {
                page_flags |= PageTableFlags::WRITABLE;
            }
            if (ph.p_flags & PF_X) == 0 {
                page_flags |= PageTableFlags::NO_EXECUTE;
            }

            let mut mapped_pages: Vec<(Page, PhysFrame, PageTableFlags)> = Vec::new();

            // Map each virtual page for this segment (initially writable so kernel can copy file data)
            let mut curr = start_vaddr;
            while curr < end_vaddr {
                let page = Page::containing_address(VirtAddr::new(curr));
                let frame = crate::memory::alloc_frame().ok_or("Out of memory mapping ELF segment")?;

                // Zero out the frame initially
                unsafe {
                    core::ptr::write_bytes(frame.start_address().as_mut_ptr::<u8>(), 0, PAGE_SIZE_4K as usize);
                }

                // Map with writable so kernel can populate segment data
                crate::memory::paging::map_page(
                    page,
                    frame,
                    PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE,
                )?;
                mapped_pages.push((page, frame, page_flags));
                curr += PAGE_SIZE_4K;
            }

            // Copy file data into the mapped segment
            if ph.p_filesz > 0 {
                let file_offset = ph.p_offset as usize;
                let file_size = ph.p_filesz as usize;
                if file_offset + file_size > elf_data.len() {
                    return Err("ELF segment data exceeds file length");
                }

                unsafe {
                    core::ptr::copy_nonoverlapping(
                        elf_data.as_ptr().add(file_offset),
                        seg_vaddr as *mut u8,
                        file_size,
                    );
                }
            }

            // Zero any remaining .bss memory up to p_memsz
            if ph.p_memsz > ph.p_filesz {
                let bss_start = seg_vaddr + ph.p_filesz;
                let bss_size = (ph.p_memsz - ph.p_filesz) as usize;
                unsafe {
                    core::ptr::write_bytes(bss_start as *mut u8, 0, bss_size);
                }
            }

            // Apply final protection flags (e.g. read-only text / rodata)
            for (page, frame, final_flags) in mapped_pages {
                if !final_flags.contains(PageTableFlags::WRITABLE) {
                    crate::memory::paging::map_page(page, frame, final_flags)?;
                }
            }

            if seg_vaddr < min_vaddr {
                min_vaddr = seg_vaddr;
            }
            if seg_vaddr + ph.p_memsz > max_vaddr {
                max_vaddr = seg_vaddr + ph.p_memsz;
            }
        }
    }

    let resolved_entry = if let Some(base) = forced_base {
        header.e_entry.checked_add(base).ok_or("ELF interpreter entry overflow")?
    } else if is_pie && header.e_entry < pie_base {
        header.e_entry + pie_base
    } else {
        header.e_entry
    };

    let resolved_load_base = if min_vaddr != u64::MAX { min_vaddr } else { 0 };
    let total_memory_size = if max_vaddr > min_vaddr { max_vaddr - min_vaddr } else { 0 };
    let resolved_phdr_vaddr = phdr_vaddr.unwrap_or_else(|| resolved_load_base.saturating_add(header.e_phoff));

    Ok((
        resolved_entry,
        resolved_load_base,
        total_memory_size,
        resolved_phdr_vaddr,
        header.e_phentsize as u64,
        header.e_phnum as u64,
        interp_path,
    ))
}

/// Parses and loads a 64-bit ELF user binary into the active user address space.
///
/// If the binary contains a `PT_INTERP` segment (e.g. `/lib/ld-musl-x86_64.so.1`),
/// the interpreter is resolved via VFS, mapped at `0x4000_0000` (`AT_BASE`), and
/// `entry_point` is set to the interpreter's entry point while `main_entry` holds
/// the executable's original `e_entry` (`AT_ENTRY`).
///
/// # Parameters
/// - `elf_data`: Raw byte slice containing the complete ELF executable file image.
///
/// # Returns
/// - `Ok(LoadedUserElf)` containing entry point and boundary metadata.
/// - `Err(&'static str)` on format invalidation or mapping failure.
pub fn load_user_elf(elf_data: &[u8]) -> Result<LoadedUserElf, &'static str> {
    let (main_entry, load_base, total_memory_size, phdr_vaddr, phent, phnum, interp_path) =
        load_elf_image(elf_data, None)?;

    if let Some(ref path) = interp_path {
        const INTERP_BASE: u64 = 0x0000_0000_4000_0000;
        let main_end = load_base.saturating_add(total_memory_size);
        if total_memory_size > 0 && load_base < INTERP_BASE + 0x1000_0000 && main_end > INTERP_BASE {
            return Err("Main ELF image overlaps PT_INTERP base");
        }
        let inode = crate::fs::vfs::VFS
            .resolve_path(path)
            .map_err(|_| "Failed to resolve PT_INTERP dynamic linker in VFS")?;
        let size = inode.stat().size;
        if size == 0 {
            return Err("PT_INTERP dynamic linker file is empty");
        }
        let mut interp_bytes = alloc::vec![0u8; size];
        inode
            .read_at(0, &mut interp_bytes)
            .map_err(|_| "Failed to read PT_INTERP dynamic linker from VFS")?;

        let (interp_entry, _, _, _, _, _, _) = load_elf_image(&interp_bytes, Some(INTERP_BASE))?;
        Ok(LoadedUserElf {
            entry_point: interp_entry,
            main_entry,
            interp_base: INTERP_BASE,
            load_base,
            total_memory_size,
            phdr_vaddr,
            phent,
            phnum,
        })
    } else {
        Ok(LoadedUserElf {
            entry_point: main_entry,
            main_entry,
            interp_base: 0,
            load_base,
            total_memory_size,
            phdr_vaddr,
            phent,
            phnum,
        })
    }
}

/// Helper synthesizing a valid 64-bit ELF binary image in memory from code bytes for self-tests.
pub fn create_test_elf_image(code: &[u8], entry_vaddr: u64) -> Vec<u8> {
    let eh_size = core::mem::size_of::<Elf64Header>();
    let ph_size = core::mem::size_of::<Elf64ProgramHeader>();
    let header_total = eh_size + ph_size;
    let mut elf = Vec::with_capacity(header_total + code.len());

    let header = Elf64Header {
        e_ident: [0x7f, b'E', b'L', b'F', ELFCLASS64, ELFDATA2LSB, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        e_type: ET_EXEC,
        e_machine: EM_X86_64,
        e_version: 1,
        e_entry: entry_vaddr,
        e_phoff: eh_size as u64,
        e_shoff: 0,
        e_flags: 0,
        e_ehsize: eh_size as u16,
        e_phentsize: ph_size as u16,
        e_phnum: 1,
        e_shentsize: 0,
        e_shnum: 0,
        e_shstrndx: 0,
    };

    let pheader = Elf64ProgramHeader {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_W | PF_X,
        p_offset: header_total as u64,
        p_vaddr: entry_vaddr,
        p_paddr: entry_vaddr,
        p_filesz: code.len() as u64,
        p_memsz: code.len() as u64,
        p_align: 0x1000,
    };

    unsafe {
        let eh_bytes = core::slice::from_raw_parts(&header as *const _ as *const u8, eh_size);
        elf.extend_from_slice(eh_bytes);
        let ph_bytes = core::slice::from_raw_parts(&pheader as *const _ as *const u8, ph_size);
        elf.extend_from_slice(ph_bytes);
    }

    elf.extend_from_slice(code);
    elf
}
