//! # Process Management and Lifecycle
//!
//! ## Process Subsystem Architecture
//! A process encapsulates an isolated virtual memory address space ([`AddressSpace`]),
//! an independent file descriptor table ([`crate::fs::fd::FileDescriptorTable`]), and one
//! or more execution threads.
//!
//! ### Process Lifecycle & State Machine
//! ```text
//!    create_process()
//!          |
//!          v
//!      [Created] ----> [Ready] <---> [Running]
//!                         ^             |
//!                         |             v
//!                         +------- [Waiting]
//!                                       | (exit_process / kill)
//!                                       v
//!                                   [Zombie] ----> (reaped by waitpid) ----> [Terminated]
//! ```
//!
//! ### Subsystem Features:
//! - Thread-safe PID allocator ([`ProcessId`] starting from 1).
//! - Process Control Block (PCB): Process structure with PID, state, parent/child relationships,
//!   dedicated AddressSpace (PML4), thread collection, and exit codes.
//! - Global thread-safe ProcessTable ([`PROCESS_TABLE`]).
//! - Process creation ([`create_process`] / [`execute_user_elf`]) loading ELF executables.
//! - Process lifecycle management (`Created`, `Ready`, `Running`, `Waiting`, `Zombie`, `Terminated`).
//! - Parent/child waiting primitives ([`waitpid`]) and clean zombie harvesting.
//! - First user process ("init" / PID 1) launch ([`spawn_init_process`]).

use crate::memory::AddressSpace;
use crate::println;
use crate::sync::Spinlock;
use crate::task::thread::ThreadId;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// A unique 64-bit Process Identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProcessId(pub u64);

impl ProcessId {
    /// Canonical PID 1 assigned to the initial root user process ("init").
    pub const INIT: ProcessId = ProcessId(1);

    /// Returns the raw numeric PID value as `u64`.
    #[inline]
    pub const fn as_u64(&self) -> u64 {
        self.0
    }
}

static NEXT_PID: AtomicU64 = AtomicU64::new(1);

/// Allocates a new globally unique Process Identifier.
pub fn allocate_pid() -> ProcessId {
    ProcessId(NEXT_PID.fetch_add(1, Ordering::SeqCst))
}

/// The lifecycle state of a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    /// Newly allocated process; memory mapping in progress.
    Created,
    /// Ready for execution; threads enqueued in the scheduler.
    Ready,
    /// Actively executing in Ring 3 or kernel mode.
    Running,
    /// Blocked waiting for a child process to exit.
    Waiting(Option<ProcessId>), // Blocked waiting for a child process to exit
    /// Terminated, holding exit status until parent reaps it.
    Zombie(i32),                // Terminated, holding exit status until parent reaps it
    /// Fully reaped and deallocated.
    Terminated,                 // Fully reaped and deallocated
}

// TODO(process): Implement POSIX `sys_fork()` syscall:
// 1. Allocate a new unique PID and clone the parent Process Control Block (PCB).
// 2. Clone the parent's file descriptor table (duplicate open file descriptions / increment refcounts).
// 3. Clone the parent's AddressSpace using Copy-on-Write (CoW):
//    - Walk parent PML4/PDPT/PD/PT tables.
//    - For user-space pages, map them into the child page tables with WRITABLE cleared and COW bit set.
//    - Mark the parent's own PTEs with WRITABLE cleared and COW bit set, flushing TLB.
//    - Increment physical frame reference counts in the global frame tracker.
// 4. Duplicate the caller thread state (registers, RIP, RSP), configuring RAX=0 in child context
//    and RAX=child_pid in parent context.
// 5. Enqueue the child thread into the scheduler runqueue.
//
// TODO(process): Implement Process Credentials and Job Control:
// - Track real and effective UID/GID (euid, ruid, egid, rgid) for POSIX permissions and setuid binaries.
// - Implement Process Groups (PGID) and Sessions (SID) for terminal job control and signal routing (SIGINT, SIGTSTP).

/// Process Control Block (PCB) representing an isolated program with its own address space.
pub struct Process {
    /// Process identifier.
    pub pid: ProcessId,
    /// Process name / program invocation name.
    pub name: String,
    /// Current execution or lifecycle state.
    pub state: ProcessState,
    /// Parent process PID, if spawned by another process.
    pub parent_pid: Option<ProcessId>,
    /// List of active or zombie child process IDs.
    pub children: Vec<ProcessId>,
    /// List of thread IDs belonging to this process.
    pub threads: Vec<ThreadId>,
    /// Dedicated 4-level x86_64 virtual memory address space.
    pub address_space: AddressSpace,
    /// POSIX file descriptor table mapping integer FDs to VFS file descriptions.
    pub fd_table: crate::fs::fd::FileDescriptorTable,
    /// Current working directory.
    pub cwd: String,
    /// Exit status code recorded upon termination.
    pub exit_code: Option<i32>,
    /// Pinned `memfd_create` inodes mapped via `mmap(..., MAP_SHARED, fd, ...)` so their
    /// physical frames remain valid even after `close(fd)` until process teardown.
    pub mapped_memfds: Spinlock<Vec<Arc<dyn crate::fs::vfs::Inode>>>,
}

impl Process {
    /// Creates a new process with its own isolated address space.
    pub fn new(name: &str, parent_pid: Option<ProcessId>) -> Result<Self, &'static str> {
        let pid = allocate_pid();
        let address_space = AddressSpace::new()?;

        Ok(Self {
            pid,
            name: String::from(name),
            state: ProcessState::Created,
            parent_pid,
            children: Vec::new(),
            threads: Vec::new(),
            address_space,
            fd_table: crate::fs::fd::FileDescriptorTable::new(),
            cwd: String::from("/"),
            exit_code: None,
            mapped_memfds: Spinlock::new(Vec::new()),
        })
    }
}

/// Global Process Table storing all active and zombie processes in the operating system.
pub struct ProcessTable {
    processes: BTreeMap<ProcessId, Process>,
}

impl ProcessTable {
    pub const fn new() -> Self {
        Self {
            processes: BTreeMap::new(),
        }
    }

    /// Registers a new process into the table.
    pub fn insert(&mut self, proc: Process) {
        if let Some(parent_id) = proc.parent_pid {
            if let Some(parent) = self.processes.get_mut(&parent_id) {
                parent.children.push(proc.pid);
            }
        }
        self.processes.insert(proc.pid, proc);
    }

    /// Retrieves an immutable reference to a process by PID.
    pub fn get(&self, pid: ProcessId) -> Option<&Process> {
        self.processes.get(&pid)
    }

    /// Retrieves a mutable reference to a process by PID.
    pub fn get_mut(&mut self, pid: ProcessId) -> Option<&mut Process> {
        self.processes.get_mut(&pid)
    }

    /// Removes a terminated process from the table (reaping a zombie).
    pub fn remove(&mut self, pid: ProcessId) -> Option<Process> {
        self.processes.remove(&pid)
    }

    /// Returns an iterator over all processes in the table.
    pub fn iter(&self) -> impl Iterator<Item = (&ProcessId, &Process)> {
        self.processes.iter()
    }

    /// Returns the number of processes currently in the table.
    pub fn count(&self) -> usize {
        self.processes.len()
    }
}

/// Global thread-safe Process Table instance protected by Spinlock.
pub static PROCESS_TABLE: Spinlock<ProcessTable> = Spinlock::new(ProcessTable::new());

/// Creates and registers a new process in the global process table.
pub fn create_process(name: &str, parent_pid: Option<ProcessId>) -> Result<ProcessId, &'static str> {
    let proc = Process::new(name, parent_pid)?;
    let pid = proc.pid;
    println!("[PROCESS] Created process #{} \"{}\" with dedicated AddressSpace (PML4 {:#x})",
        pid.0,
        proc.name,
        proc.address_space.pml4_frame().start_address().as_u64()
    );

    PROCESS_TABLE.lock().insert(proc);
    Ok(pid)
}

fn reparent_children_to_init(table: &mut ProcessTable, pid: ProcessId) {
    if pid == ProcessId::INIT {
        return;
    }
    let orphans = match table.get_mut(pid) {
        Some(proc) => core::mem::take(&mut proc.children),
        None => return,
    };
    if orphans.is_empty() {
        return;
    }
    for &child_pid in &orphans {
        if let Some(child) = table.get_mut(child_pid) {
            child.parent_pid = Some(ProcessId::INIT);
        }
    }
    if let Some(init) = table.get_mut(ProcessId::INIT) {
        for child_pid in orphans {
            if !init.children.contains(&child_pid) {
                init.children.push(child_pid);
            }
        }
    }
}

/// Marks a process as exited (Zombie state) and stores its exit code.
pub fn exit_process(pid: ProcessId, exit_code: i32) {
    {
        let mut table = PROCESS_TABLE.lock();
        reparent_children_to_init(&mut table, pid);
        if let Some(proc) = table.get_mut(pid) {
            println!("[PROCESS] Process #{} \"{}\" exited with code: {}. Transitioning to Zombie state.",
                pid.0, proc.name, exit_code
            );
            proc.state = ProcessState::Zombie(exit_code);
            proc.exit_code = Some(exit_code);
        }
    }
    crate::graphics::fb_release(pid.0);
}

/// Terminates a process by PID with a given signal / exit code.
pub fn kill_process(pid: ProcessId, signal: i32) -> Result<(), &'static str> {
    if pid == ProcessId::INIT {
        return Err("Cannot kill init process (PID 1)");
    }
    let mut table = PROCESS_TABLE.lock();
    if table.get(pid).is_none() {
        return Err("Process not found");
    }
    reparent_children_to_init(&mut table, pid);
    if let Some(proc) = table.get_mut(pid) {
        println!("[PROCESS] Terminating process #{} \"{}\" with signal {}", pid.0, proc.name, signal);
        proc.state = ProcessState::Zombie(signal);
        proc.exit_code = Some(signal);
        Ok(())
    } else {
        Err("Process not found")
    }
}

/// Waits for a child process to terminate and reaps its exit status (reaping a zombie).
/// If `target` is `None`, waits for any child. If `Some(pid)`, waits specifically for that child.
pub fn waitpid(parent_pid: ProcessId, target: Option<ProcessId>) -> Result<(ProcessId, i32), &'static str> {
    loop {
        let (found_pid, exit_code) = {
            let mut table = PROCESS_TABLE.lock();
            let parent = table.get(parent_pid).ok_or("Parent process not found in table")?;
            let children: Vec<ProcessId> = parent.children.clone();

            let mut reaped: Option<(ProcessId, i32)> = None;

            for child_id in children {
                if let Some(target_id) = target {
                    if child_id != target_id {
                        continue;
                    }
                }

                if let Some(child) = table.get(child_id) {
                    if let ProcessState::Zombie(code) = child.state {
                        reaped = Some((child_id, code));
                        break;
                    }
                }
            }

            if let Some((child_id, code)) = reaped {
                if let Some(parent) = table.get_mut(parent_pid) {
                    parent.children.retain(|&id| id != child_id);
                }
                table.remove(child_id);
                (child_id, code)
            } else if table.get(parent_pid).map_or(true, |p| p.children.is_empty()) {
                return Err("No child processes to wait for (ECHILD)");
            } else {
                // Children exist, but none have exited yet. Check for Ctrl+C (SIGINT) on console
                // (never from init PID 1, which supervises the top-level shell).
                if parent_pid != ProcessId::INIT && crate::fs::initramfs::console_try_consume_sigint() {
                    let matching: Vec<ProcessId> = table
                        .get(parent_pid)
                        .map(|p| {
                            p.children
                                .iter()
                                .copied()
                                .filter(|&cid| target.map_or(true, |t| t == cid) && cid != ProcessId::INIT)
                                .collect()
                        })
                        .unwrap_or_default();
                    for &cid in &matching {
                        reparent_children_to_init(&mut table, cid);
                        if let Some(child) = table.get_mut(cid) {
                            if !matches!(child.state, ProcessState::Zombie(_) | ProcessState::Terminated) {
                                child.state = ProcessState::Zombie(130);
                                child.exit_code = Some(130);
                            }
                        }
                    }
                    drop(table);
                    if crate::fs::initramfs::console_echo_enabled() {
                        crate::print!("^C\n");
                    }
                    for cid in matching {
                        super::scheduler::terminate_process_threads(cid);
                    }
                    continue;
                }
                // Drop lock and yield CPU.
                drop(table);
                super::yield_now();
                continue;
            }
        };

        println!("[PROCESS] Parent #{} reaped zombie child #{}, exit status: {}", parent_pid.0, found_pid.0, exit_code);
        return Ok((found_pid, exit_code));
    }
}

/// Spawns the first user process ("init" / PID 1) from an ELF binary image.
pub fn spawn_init_process(elf_bytes: &[u8]) -> Result<ProcessId, &'static str> {
    println!();
    println!("----------------------------------------");
    println!(" [PROCESS] Spawning First User Process  ");
    println!("----------------------------------------");

    let pid = create_process("init", None)?;
    assert_eq!(pid, ProcessId::INIT, "First process must have PID 1");

    // Load ELF into the active process address space
    let mut table = PROCESS_TABLE.lock();
    let proc = table.get_mut(pid).ok_or("Failed to retrieve init process")?;

    unsafe {
        // Activate the init process's address space
        proc.address_space.activate();
    }

    let loaded_elf = super::elf::load_user_elf(elf_bytes)?;
    println!(
        "[PROCESS] Loaded init ELF binary: entry {:#x}, memory size {} bytes",
        loaded_elf.entry_point,
        loaded_elf.total_memory_size
    );

    // Map user stack pages (0x7000_0000 - 0x7001_0000, 64 KiB)
    for i in 0..16u64 {
        let user_stack_vaddr = crate::memory::VirtAddr::new(0x7000_0000 + i * 4096);
        let stack_page = crate::memory::Page::containing_address(user_stack_vaddr);
        let stack_frame = crate::memory::alloc_frame().ok_or("Out of memory for init user stack")?;

        crate::memory::paging::map_page(
            stack_page,
            stack_frame,
            crate::memory::PageTableFlags::PRESENT
                | crate::memory::PageTableFlags::WRITABLE
                | crate::memory::PageTableFlags::USER_ACCESSIBLE
                | crate::memory::PageTableFlags::NO_EXECUTE,
        )?;
    }

    // Restore kernel PML4 table to CR3 before returning
    if let Some(k_frame) = crate::memory::paging::kernel_pml4_frame() {
        unsafe {
            crate::memory::paging::x86::write_cr3(k_frame);
        }
    }

    proc.state = ProcessState::Ready;

    println!("[PROCESS] First user process \"init\" (PID 1) successfully prepared.");
    Ok(pid)
}

static PENDING_USER_ENTRY: AtomicU64 = AtomicU64::new(0);
static PENDING_USER_STACK: AtomicU64 = AtomicU64::new(0);
static PENDING_USER_PID: AtomicU64 = AtomicU64::new(0);
static PENDING_USER_CR3: AtomicU64 = AtomicU64::new(0);

fn user_exec_runner() {
    let entry_point = PENDING_USER_ENTRY.load(Ordering::SeqCst);
    let user_stack_top = PENDING_USER_STACK.load(Ordering::SeqCst);
    let pid_raw = PENDING_USER_PID.load(Ordering::SeqCst);
    let cr3 = PENDING_USER_CR3.load(Ordering::SeqCst);
    let pid = if pid_raw != 0 { ProcessId(pid_raw) } else { super::syscall::current_pid() };
    if cr3 != 0 {
        super::scheduler::set_current_process_context(pid, cr3);
        let frame = crate::memory::PhysFrame::containing_address(crate::memory::PhysAddr::new(cr3));
        unsafe {
            crate::memory::paging::x86::write_cr3(frame);
        }
    }
    println!("[EXEC] Process #{} transitioning to Ring 3 (RIP {:#x}, RSP {:#x})...",
        pid.0, entry_point, user_stack_top
    );
    unsafe {
        crate::arch::x86_64::syscall::enter_user_mode(entry_point, user_stack_top);
    }
}

/// Spawns and executes a user program from raw ELF bytes within an isolated process.
/// Runs in Ring 3 and blocks until the child process exits, returning its exit code.
pub fn execute_user_elf(name: &str, elf_bytes: &[u8]) -> Result<i32, &'static str> {
    println!();
    println!("--------------------------------------------------");
    println!(" [EXEC] Spawning User ELF Process: \"{}\"", name);
    println!("--------------------------------------------------");

    let pid = create_process(name, Some(ProcessId::INIT))?;
    let entry_point = {
        let mut table = PROCESS_TABLE.lock();
        let proc = table.get_mut(pid).ok_or("Failed to retrieve created process")?;

        unsafe {
            proc.address_space.activate();
        }

        let loaded_elf = super::elf::load_user_elf(elf_bytes)?;
        println!(
            "[EXEC] Process #{} \"{}\" ELF mapped: entry {:#x}, memory size {} bytes",
            pid.0, name, loaded_elf.entry_point, loaded_elf.total_memory_size
        );

        // Map user stack pages (0x7000_0000 - 0x7001_0000, 64 KiB)
        const USER_STACK_PAGES: u64 = 16;
        let mut top_frame_ptr: *mut u8 = core::ptr::null_mut();
        for i in 0..USER_STACK_PAGES {
            let user_stack_vaddr = crate::memory::VirtAddr::new(0x7000_0000 + i * 4096);
            let stack_page = crate::memory::Page::containing_address(user_stack_vaddr);
            let stack_frame = crate::memory::alloc_frame().ok_or("Out of memory for user stack")?;

            crate::memory::paging::map_page(
                stack_page,
                stack_frame,
                crate::memory::PageTableFlags::PRESENT
                    | crate::memory::PageTableFlags::WRITABLE
                    | crate::memory::PageTableFlags::USER_ACCESSIBLE
                    | crate::memory::PageTableFlags::NO_EXECUTE,
            )?;

            unsafe {
                core::ptr::write_bytes(stack_frame.start_address().as_mut_ptr::<u8>(), 0, 4096);
            }

            if i == USER_STACK_PAGES - 1 {
                top_frame_ptr = stack_frame.start_address().as_mut_ptr::<u8>();
            }
        }

        // Setup System V AMD64 initial stack frame:
        // [rsp + 0] = argc (1)
        // [rsp + 8] = argv[0] pointer
        // [rsp + 16] = NULL (end of argv)
        // [rsp + 24] = NULL (end of envp)
        // [rsp + 32] = AT_NULL (0, 0)
        // String data placed at the end of the top stack page
        if !top_frame_ptr.is_null() {
            unsafe {
                let sh_bytes = b"sh\0";
                let dash_i_bytes = b"-i\0";
                // Place "sh\0" at offset 4096 - 16
                let str_offset_sh = 4096 - 16;
                let str_phys_sh = top_frame_ptr.add(str_offset_sh);
                core::ptr::copy_nonoverlapping(sh_bytes.as_ptr(), str_phys_sh, sh_bytes.len());

                // Place "-i\0" at offset 4096 - 32
                let str_offset_i = 4096 - 32;
                let str_phys_i = top_frame_ptr.add(str_offset_i);
                core::ptr::copy_nonoverlapping(dash_i_bytes.as_ptr(), str_phys_i, dash_i_bytes.len());

                // Virtual addresses
                let sh_vaddr = (0x7000_0000 + 16 * 4096 - 16) as usize;
                let i_vaddr = (0x7000_0000 + 16 * 4096 - 32) as usize;

                // Setup System V AMD64 initial stack frame with Linux Auxiliary Vector:
                // [rsp + 0] = argc (2)
                // [rsp + 8] = argv[0] ("sh")
                // [rsp + 16] = argv[1] ("-i")
                // [rsp + 24] = NULL (end of argv)
                // [rsp + 32] = NULL (end of envp)
                // [rsp + 40..] = auxv pairs (AT_PHDR, AT_PHENT, AT_PHNUM, AT_PAGESZ, AT_ENTRY, AT_UID, AT_EUID, AT_GID, AT_EGID, AT_NULL)
                let stack_base_offset = 4096 - 512;
                let stack_u64 = top_frame_ptr.add(stack_base_offset) as *mut u64;
                let mut idx = 0;
                *stack_u64.add(idx) = 2; idx += 1; // argc = 2
                *stack_u64.add(idx) = sh_vaddr as u64; idx += 1; // argv[0] = "sh"
                *stack_u64.add(idx) = i_vaddr as u64; idx += 1;  // argv[1] = "-i"
                *stack_u64.add(idx) = 0; idx += 1; // argv end
                *stack_u64.add(idx) = 0; idx += 1; // envp end

                // AT_PHDR (3)
                *stack_u64.add(idx) = 3; idx += 1;
                *stack_u64.add(idx) = loaded_elf.phdr_vaddr; idx += 1;

                // AT_PHENT (4)
                *stack_u64.add(idx) = 4; idx += 1;
                *stack_u64.add(idx) = loaded_elf.phent; idx += 1;

                // AT_PHNUM (5)
                *stack_u64.add(idx) = 5; idx += 1;
                *stack_u64.add(idx) = loaded_elf.phnum; idx += 1;

                // AT_PAGESZ (6) = 4096
                *stack_u64.add(idx) = 6; idx += 1;
                *stack_u64.add(idx) = 4096; idx += 1;

                // AT_BASE (7) = interp_base
                *stack_u64.add(idx) = 7; idx += 1;
                *stack_u64.add(idx) = loaded_elf.interp_base; idx += 1;

                // AT_ENTRY (9) = main_entry
                *stack_u64.add(idx) = 9; idx += 1;
                *stack_u64.add(idx) = loaded_elf.main_entry; idx += 1;

                // AT_UID (11) = 0
                *stack_u64.add(idx) = 11; idx += 1;
                *stack_u64.add(idx) = 0; idx += 1;

                // AT_EUID (12) = 0
                *stack_u64.add(idx) = 12; idx += 1;
                *stack_u64.add(idx) = 0; idx += 1;

                // AT_GID (13) = 0
                *stack_u64.add(idx) = 13; idx += 1;
                *stack_u64.add(idx) = 0; idx += 1;

                // AT_EGID (14) = 0
                *stack_u64.add(idx) = 14; idx += 1;
                *stack_u64.add(idx) = 0; idx += 1;

                // AT_SECURE (23) = 0
                *stack_u64.add(idx) = 23; idx += 1;
                *stack_u64.add(idx) = 0; idx += 1;

                // AT_RANDOM (25) = pointer to 16 bytes of random data
                *stack_u64.add(idx) = 25; idx += 1;
                *stack_u64.add(idx) = (sh_vaddr - 32) as u64; idx += 1;

                // AT_NULL (0, 0)
                *stack_u64.add(idx) = 0; idx += 1;
                *stack_u64.add(idx) = 0;
            }
        }

        proc.state = ProcessState::Ready;
        loaded_elf.entry_point
    };

    let user_stack_top = 0x7000_0000 + 16 * 4096 - 512;
    let cr3 = {
        let table = PROCESS_TABLE.lock();
        table.get(pid).map(|p| p.address_space.pml4_frame().start_address().as_u64()).unwrap_or(0)
    };
    super::syscall::set_current_pid(pid.0);
    PENDING_USER_ENTRY.store(entry_point, Ordering::SeqCst);
    PENDING_USER_STACK.store(user_stack_top, Ordering::SeqCst);
    PENDING_USER_PID.store(pid.0, Ordering::SeqCst);
    PENDING_USER_CR3.store(cr3, Ordering::SeqCst);

    // Spawn execution thread to transition to Ring 3
    super::scheduler::spawn_with_cr3(name, user_exec_runner, 1, cr3);

    // Wait for the user process to exit and harvest its exit status
    let (reaped_pid, exit_status) = waitpid(ProcessId::INIT, Some(pid))?;
    assert_eq!(reaped_pid, pid);
    super::syscall::set_current_pid(ProcessId::INIT.0);

    // Restore baseline kernel PML4 table to CR3
    if let Some(k_frame) = crate::memory::paging::kernel_pml4_frame() {
        unsafe {
            crate::memory::paging::x86::write_cr3(k_frame);
        }
    }

    println!("[EXEC] User process #{} \"{}\" finished with exit status: {}", pid.0, name, exit_status);
    Ok(exit_status)
}

/// Returns the number of processes currently tracked in the process table.
pub fn process_count() -> usize {
    PROCESS_TABLE.lock().count()
}

/// Forks the currently running user process, deep-cloning its user address space,
/// file descriptor table, and syscall register context. Returns the child PID to the parent.
pub fn fork_current_process() -> Result<u64, i64> {
    let parent_pid = super::syscall::current_pid();
    let kernel_rsp = crate::arch::x86_64::syscall::get_kernel_rsp();
    if kernel_rsp == 0 {
        return Err(-1);
    }

    // Read the 15-register syscall frame pushed at [kernel_rsp - 120 .. kernel_rsp]
    let mut syscall_frame = [0u64; 15];
    unsafe {
        let frame_ptr = (kernel_rsp - 120) as *const u64;
        core::ptr::copy_nonoverlapping(frame_ptr, syscall_frame.as_mut_ptr(), 15);
    }
    let parent_fs_base = super::scheduler::current_fs_base();

    let (child_pid, child_cr3, child_name) = {
        let mut table = PROCESS_TABLE.lock();
        let (child_as, child_fds, child_name, child_cwd) = {
            let parent = table.get(parent_pid).ok_or(-3i64)?;
            let as_clone = parent.address_space.clone_user().map_err(|_| -12i64)?;
            let fds_clone = parent.fd_table.clone_table();
            (as_clone, fds_clone, parent.name.clone(), parent.cwd.clone())
        };

        let child_pid = allocate_pid();
        let child_cr3 = child_as.pml4_frame().start_address().as_u64();
        let mut child = Process {
            pid: child_pid,
            parent_pid: Some(parent_pid),
            name: child_name.clone(),
            state: ProcessState::Ready,
            address_space: child_as,
            threads: Vec::new(),
            children: Vec::new(),
            fd_table: child_fds,
            cwd: child_cwd,
            exit_code: None,
            mapped_memfds: Spinlock::new(Vec::new()),
        };
        child.state = ProcessState::Running;
        table.insert(child);
        if let Some(parent) = table.get_mut(parent_pid) {
            parent.children.push(child_pid);
        }
        (child_pid, child_cr3, child_name)
    };

    let tid = super::scheduler::spawn_forked(&child_name, child_pid, child_cr3, parent_fs_base, &syscall_frame);
    if let Some(child) = PROCESS_TABLE.lock().get_mut(child_pid) {
        child.threads.push(tid);
    }

    Ok(child_pid.0)
}

/// Replaces the current process image with the ELF executable at `path`,
/// passing `argv` and `envp` on a fresh user stack, then transfers control to Ring 3.
pub fn execve_current_process(
    path: &str,
    argv: &[String],
    envp: &[String],
) -> Result<(), i64> {
    let pid = super::syscall::current_pid();
    let resolved_path = if path.starts_with('/') {
        crate::fs::vfs::clean_path(path)
    } else {
        let base = {
            let table = PROCESS_TABLE.lock();
            table
                .get(pid)
                .or_else(|| table.get(ProcessId::INIT))
                .map(|p| p.cwd.clone())
                .unwrap_or_else(|| String::from("/"))
        };
        let combined = if base == "/" {
            alloc::format!("/{}", path)
        } else {
            alloc::format!("{}/{}", base, path)
        };
        crate::fs::vfs::clean_path(&combined)
    };

    // Resolve ELF bytes (fall back to /bin/busybox for /bin/<applet> symlinks)
    let inode = match crate::fs::vfs::VFS.resolve_path(&resolved_path) {
        Ok(i) => i,
        Err(_) if resolved_path.starts_with("/bin/") || resolved_path.starts_with("/sbin/") || resolved_path.starts_with("/usr/bin/") => {
            crate::fs::vfs::VFS.resolve_path("/bin/busybox").map_err(|_| -2i64)?
        }
        Err(_) => return Err(-2i64), // -ENOENT
    };
    let size = inode.stat().size;
    if size == 0 {
        return Err(-8i64); // -ENOEXEC
    }
    let mut elf_bytes = alloc::vec![0u8; size];
    if inode.read_at(0, &mut elf_bytes).is_err() {
        return Err(-5i64); // -EIO
    }
    if elf_bytes.len() < 4 || &elf_bytes[0..4] != b"\x7fELF" {
        return Err(-8i64); // -ENOEXEC
    }
    super::elf::validate_user_elf_headers(&elf_bytes).map_err(|_| -8i64)?;

    let (old_cr3_frame, _) = crate::memory::paging::x86::read_cr3();
    let new_as = AddressSpace::new().map_err(|_| -12i64)?;
    let new_cr3 = new_as.pml4_frame().start_address().as_u64();

    // Activate the new address space temporarily to load ELF and build the user stack.
    // Do NOT replace proc.address_space or scheduler CR3 until loading succeeds.
    unsafe {
        new_as.activate();
    }

    let load_result: Result<(u64, u64), i64> = (|| {
        let loaded_elf = super::elf::load_user_elf(&elf_bytes).map_err(|_| -8i64)?;

        // Map fresh 64 KiB user stack at 0x7000_0000 .. 0x7001_0000
        const USER_STACK_PAGES: u64 = 16;
        let mut top_frame_ptr: *mut u8 = core::ptr::null_mut();
        for i in 0..USER_STACK_PAGES {
            let user_stack_vaddr = crate::memory::VirtAddr::new(0x7000_0000 + i * 4096);
            let stack_page = crate::memory::Page::containing_address(user_stack_vaddr);
            let stack_frame = crate::memory::alloc_frame().ok_or(-12i64)?;
            crate::memory::paging::map_page(
                stack_page,
                stack_frame,
                crate::memory::PageTableFlags::PRESENT
                    | crate::memory::PageTableFlags::WRITABLE
                    | crate::memory::PageTableFlags::USER_ACCESSIBLE
                    | crate::memory::PageTableFlags::NO_EXECUTE,
            )
            .map_err(|_| {
                crate::memory::dealloc_frame(stack_frame);
                -12i64
            })?;
            unsafe {
                core::ptr::write_bytes(stack_frame.start_address().as_mut_ptr::<u8>(), 0, 4096);
            }
            if i == USER_STACK_PAGES - 1 {
                top_frame_ptr = stack_frame.start_address().as_mut_ptr::<u8>();
            }
        }

        // Build SysV AMD64 initial stack (strings at top of page, pointers/auxv below)
        let mut str_cursor: usize = 4096;
        let mut argv_vaddrs = Vec::with_capacity(argv.len());
        let mut envp_vaddrs = Vec::with_capacity(envp.len());
        let page_vaddr_base: usize = 0x7000_0000 + 15 * 4096;

        let user_stack_top = unsafe {
            // 16 bytes for AT_RANDOM
            str_cursor -= 16;
            let random_vaddr = page_vaddr_base + str_cursor;

            for a in argv.iter() {
                let bytes = a.as_bytes();
                let need = bytes.len() + 1;
                if str_cursor < need + 512 {
                    break;
                }
                str_cursor -= need;
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), top_frame_ptr.add(str_cursor), bytes.len());
                *top_frame_ptr.add(str_cursor + bytes.len()) = 0;
                argv_vaddrs.push((page_vaddr_base + str_cursor) as u64);
            }
            for e in envp.iter() {
                let bytes = e.as_bytes();
                let need = bytes.len() + 1;
                if str_cursor < need + 512 {
                    break;
                }
                str_cursor -= need;
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), top_frame_ptr.add(str_cursor), bytes.len());
                *top_frame_ptr.add(str_cursor + bytes.len()) = 0;
                envp_vaddrs.push((page_vaddr_base + str_cursor) as u64);
            }

            let u64_count = 1 + argv_vaddrs.len() + 1 + envp_vaddrs.len() + 1 + 26;
            let frame_bytes = ((u64_count * 8) + 15) & !15;
            let stack_offset = (str_cursor - frame_bytes) & !15;
            let stack_u64 = top_frame_ptr.add(stack_offset) as *mut u64;
            let mut idx = 0;

            *stack_u64.add(idx) = argv_vaddrs.len() as u64; idx += 1;
            for v in &argv_vaddrs {
                *stack_u64.add(idx) = *v; idx += 1;
            }
            *stack_u64.add(idx) = 0; idx += 1;
            for v in &envp_vaddrs {
                *stack_u64.add(idx) = *v; idx += 1;
            }
            *stack_u64.add(idx) = 0; idx += 1;

            // Auxv
            *stack_u64.add(idx) = 3; idx += 1; *stack_u64.add(idx) = loaded_elf.phdr_vaddr; idx += 1;
            *stack_u64.add(idx) = 4; idx += 1; *stack_u64.add(idx) = loaded_elf.phent; idx += 1;
            *stack_u64.add(idx) = 5; idx += 1; *stack_u64.add(idx) = loaded_elf.phnum; idx += 1;
            *stack_u64.add(idx) = 6; idx += 1; *stack_u64.add(idx) = 4096; idx += 1;
            *stack_u64.add(idx) = 7; idx += 1; *stack_u64.add(idx) = loaded_elf.interp_base; idx += 1;
            *stack_u64.add(idx) = 9; idx += 1; *stack_u64.add(idx) = loaded_elf.main_entry; idx += 1;
            *stack_u64.add(idx) = 11; idx += 1; *stack_u64.add(idx) = 0; idx += 1;
            *stack_u64.add(idx) = 12; idx += 1; *stack_u64.add(idx) = 0; idx += 1;
            *stack_u64.add(idx) = 13; idx += 1; *stack_u64.add(idx) = 0; idx += 1;
            *stack_u64.add(idx) = 14; idx += 1; *stack_u64.add(idx) = 0; idx += 1;
            *stack_u64.add(idx) = 23; idx += 1; *stack_u64.add(idx) = 0; idx += 1;
            *stack_u64.add(idx) = 25; idx += 1; *stack_u64.add(idx) = random_vaddr as u64; idx += 1;
            *stack_u64.add(idx) = 0; idx += 1; *stack_u64.add(idx) = 0;

            (page_vaddr_base + stack_offset) as u64
        };

        Ok((loaded_elf.entry_point, user_stack_top))
    })();

    let (entry_point, user_stack_top) = match load_result {
        Ok(vals) => vals,
        Err(err) => {
            unsafe {
                crate::memory::paging::x86::write_cr3(old_cr3_frame);
            }
            drop(new_as);
            return Err(err);
        }
    };

    super::scheduler::set_current_process_context(pid, new_cr3);
    super::scheduler::set_current_fs_base(0);
    unsafe {
        crate::arch::x86_64::syscall::write_msr(
            crate::arch::x86_64::syscall::IA32_FS_BASE_MSR,
            0,
        );
    }

    {
        let mut table = PROCESS_TABLE.lock();
        if let Some(proc) = table.get_mut(pid) {
            proc.address_space = new_as;
            if let Some(arg0) = argv.first() {
                proc.name = arg0.clone();
            }
        }
    }

    unsafe {
        crate::arch::x86_64::syscall::enter_user_mode(entry_point, user_stack_top);
    }
}

