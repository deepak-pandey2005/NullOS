//! # Preemptive Round-Robin Thread Scheduler
//!
//! ## Scheduler Architecture
//! The NullOS scheduler implements preemptive, priority-aware Round-Robin multitasking.
//! It coordinates execution between:
//! - **Ready Queue (`ready_queue`)**: FIFO queue of runnable threads awaiting CPU timeslices.
//! - **Sleeping Queue (`sleeping_queue`)**: Threads waiting for a specific APIC timer tick target.
//! - **Blocked Map (`blocked_threads`)**: Threads waiting on synchronization primitives (Mutex, Condvar, Semaphore, Futex, IPC pipe).
//! - **Reap Vector (`dead_threads`)**: Deceased threads whose 64 KiB stacks cannot be freed until
//!   the CPU is safely executing on a different thread's stack.
//!
//! ## Context Switch Workflow
//! Every context switch (whether triggered voluntarily by [`yield_now`] or preemptively by [`timer_tick`]):
//! 1. Acquires [`SCHEDULER`] spinlock.
//! 2. Reaps any previously terminated threads in `dead_threads`.
//! 3. Moves current thread to `Ready` or `Blocked` queue.
//! 4. Pops the next thread from `ready_queue` and marks it `Running`.
//! 5. Updates hardware CPU registers for Ring 3 privilege transitions:
//!    - TSS `rsp0`: Set to `next.stack.top()` so interrupts in user mode land on this thread's kernel stack.
//!    - Fast Syscall Kernel RSP: Set to `next.stack.top()` so `SYSCALL` switches to this stack.
//!    - `IA32_FS_BASE` MSR: Reloads Thread-Local Storage pointer (`next.fs_base`).
//! 6. Drops the spinlock and calls assembly [`switch_threads`] (`switch.S`).
//!
//! TODO(scheduler): Multi-Core SMP Scalability (Per-CPU Runqueues):
//! - Replace the single global `SCHEDULER` spinlock with per-CPU runqueues (e.g. `PerCpuScheduler`).
//! - A single global lock creates severe bus lock contention when all APs (Application Processors)
//!   field timer ticks and attempt to reschedule concurrently.
//! - Implement work-stealing: an idle core whose local ready queue is empty should probe and steal
//!   ready threads from busy neighbor cores' queues with minimal lock contention.
//!
//! TODO(scheduler): Fair Scheduling Algorithms (CFS or MLFQ):
//! - Replace simple FIFO round-robin scheduling with a Completely Fair Scheduler (CFS) or Multi-Level
//!   Feedback Queue (MLFQ).
//! - Maintain virtual runtime (`vruntime`) tracked via high-precision APIC/TSC timestamps, prioritizing
//!   I/O-bound interactive tasks while preventing CPU starvation for compute-intensive threads.

#![allow(dead_code)]

use super::thread::{switch_threads, Thread, ThreadId, ThreadState};
use crate::println;
use crate::sync::Spinlock;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

/// Core scheduling state holding queues and context tracking.
pub struct Scheduler {
    /// Currently executing thread on the CPU.
    current: Option<Box<Thread>>,
    /// FIFO queue of runnable threads ready for a timeslice.
    ready_queue: VecDeque<Box<Thread>>,
    /// List of threads sleeping until a future tick.
    sleeping_queue: Vec<Box<Thread>>,
    /// Map of blocked threads keyed by ThreadId.
    blocked_threads: BTreeMap<ThreadId, Box<Thread>>,
    /// Terminated threads queued for deferred deallocation.
    dead_threads: Vec<Box<Thread>>,
    /// Cumulative context switch count.
    total_switches: u64,
}

static SCHEDULER: Spinlock<Option<Scheduler>> = Spinlock::new(None);

impl Scheduler {
    /// Creates a new empty scheduler instance.
    pub const fn new() -> Self {
        Self {
            current: None,
            ready_queue: VecDeque::new(),
            sleeping_queue: Vec::new(),
            blocked_threads: BTreeMap::new(),
            dead_threads: Vec::new(),
            total_switches: 0,
        }
    }
}

/// Initializes the Preemptive Kernel Scheduler.
///
/// Encapsulates the running bootstrap execution stream into `Thread 0` ("kernel_main"),
/// sets TSS `rsp0` and syscall kernel stack pointers, and activates scheduling.
pub fn init() {
    let mut sched = Scheduler::new();
    // Establish main kernel execution context as Thread 0
    let main_thread = Box::new(Thread::new_main());
    crate::arch::x86_64::gdt::set_tss_rsp0(main_thread.stack.top());
    crate::arch::x86_64::syscall::set_kernel_rsp(main_thread.stack.top());
    sched.current = Some(main_thread);
    *SCHEDULER.lock() = Some(sched);

    println!("[TASK] Preemptive Thread Scheduler initialized (main thread active).");
}

/// Spawns a new concurrent kernel thread.
pub fn spawn(name: &str, entry: fn(), priority: u8) -> ThreadId {
    let thread = Box::new(Thread::new(name, entry, priority));
    let id = thread.id;

    if let Some(ref mut sched) = *SCHEDULER.lock() {
        println!("[TASK] Spawned thread #{} \"{}\" (stack: 64 KiB)", id.0, thread.name);
        sched.ready_queue.push_back(thread);
    }

    id
}

/// Voluntarily yields CPU execution to the next ready thread in the run queue.
/// Interrupt-state guard that disables interrupts for the duration of a context-switch
/// critical section (including lock release + `switch_threads` transition) and restores
/// the caller's original `RFLAGS.IF` on drop.
struct IrqRestoreGuard(bool);

impl IrqRestoreGuard {
    #[inline]
    fn disable() -> Self {
        let was_enabled = crate::sync::are_interrupts_enabled();
        crate::sync::disable_interrupts();
        Self(was_enabled)
    }
}

impl Drop for IrqRestoreGuard {
    #[inline]
    fn drop(&mut self) {
        if self.0 {
            crate::sync::enable_interrupts();
        }
    }
}

/// Programs per-thread hardware state (`TSS.rsp0`, syscall stack pointer, `IA32_FS_BASE`,
/// process ID, and `CR3` address space) for the incoming `next` thread before switching stacks.
#[inline]
fn activate_thread_hardware_state(next: &Thread) {
    crate::arch::x86_64::gdt::set_tss_rsp0(next.stack.top());
    crate::arch::x86_64::syscall::set_kernel_rsp(next.stack.top());
    if let Some(pid) = next.process_id {
        super::syscall::set_current_pid(pid.0);
    }
    let target_cr3 = if next.cr3 != 0 {
        next.cr3
    } else {
        crate::memory::paging::kernel_pml4_frame()
            .map(|f| f.start_address().as_u64())
            .unwrap_or(0)
    };
    if target_cr3 != 0 {
        let (cur_cr3, _) = crate::memory::paging::x86::read_cr3();
        if cur_cr3.start_address().as_u64() != target_cr3 {
            let frame = crate::memory::PhysFrame::containing_address(crate::memory::PhysAddr::new(target_cr3));
            unsafe {
                crate::memory::paging::x86::write_cr3(frame);
            }
        }
    }
    unsafe {
        crate::arch::x86_64::syscall::write_msr(
            crate::arch::x86_64::syscall::IA32_FS_BASE_MSR,
            next.fs_base,
        );
    }
}

/// Updates the current thread's `cr3` and `process_id`.
pub fn set_current_process_context(pid: super::process::ProcessId, cr3: u64) {
    if let Some(ref mut sched) = *SCHEDULER.lock() {
        if let Some(cur) = sched.current.as_mut() {
            cur.process_id = Some(pid);
            cur.cr3 = cr3;
        }
    }
}

/// Spawns a kernel/runner thread with an explicit initial `cr3` before enqueuing it.
pub fn spawn_with_cr3(name: &str, entry: fn(), priority: u8, cr3: u64) -> ThreadId {
    let mut thread = Box::new(Thread::new(name, entry, priority));
    thread.cr3 = cr3;
    let id = thread.id;

    if let Some(ref mut sched) = *SCHEDULER.lock() {
        println!("[TASK] Spawned thread #{} \"{}\" (stack: 64 KiB)", id.0, thread.name);
        sched.ready_queue.push_back(thread);
    }

    id
}

/// Sets `cr3` on a ready thread by `ThreadId` (used for spawned user-mode test/exec threads).
pub fn set_thread_cr3(id: ThreadId, cr3: u64) {
    if let Some(ref mut sched) = *SCHEDULER.lock() {
        for t in sched.ready_queue.iter_mut() {
            if t.id == id {
                t.cr3 = cr3;
                return;
            }
        }
    }
}

/// Returns the current thread's `fs_base`.
pub fn current_fs_base() -> u64 {
    if let Some(ref mut sched) = *SCHEDULER.lock() {
        if let Some(cur) = sched.current.as_ref() {
            return cur.fs_base;
        }
    }
    0
}

/// Spawns a forked child user thread with a cloned syscall frame and address space.
pub fn spawn_forked(
    name: &str,
    pid: super::process::ProcessId,
    cr3: u64,
    fs_base: u64,
    parent_syscall_frame: &[u64; 15],
) -> ThreadId {
    let mut t = Thread::new(name, || {}, 1);
    t.process_id = Some(pid);
    t.cr3 = cr3;
    t.fs_base = fs_base;
    t.is_user = true;

    let mut sp = t.stack.top();
    unsafe {
        // Place the 15-register syscall frame at the top of the child's kernel stack
        sp -= 15 * 8;
        let frame_ptr = sp as *mut u64;
        core::ptr::copy_nonoverlapping(parent_syscall_frame.as_ptr(), frame_ptr, 15);

        let push = |sp: &mut u64, val: u64| {
            *sp -= 8;
            let ptr = *sp as *mut u64;
            *ptr = val;
        };

        // switch_threads frame below the syscall frame (IF=0 until sysretq restores R11)
        push(&mut sp, crate::arch::x86_64::syscall::fork_child_return as *const () as usize as u64);
        push(&mut sp, 0x002); // RFLAGS with IF=0
        push(&mut sp, 0);     // %r15
        push(&mut sp, 0);     // %r14
        push(&mut sp, 0);     // %r13
        push(&mut sp, 0);     // %r12
        push(&mut sp, 0);     // %rbx
        push(&mut sp, 0);     // %rbp
    }
    t.rsp = sp;
    let id = t.id;
    if let Some(ref mut sched) = *SCHEDULER.lock() {
        sched.ready_queue.push_back(alloc::boxed::Box::new(t));
    }
    id
}

/// Updates the current thread's Thread-Local Storage (`fs_base`) address.
pub fn set_current_fs_base(fs_base: u64) {
    if let Some(ref mut sched) = *SCHEDULER.lock() {
        if let Some(cur) = sched.current.as_mut() {
            cur.fs_base = fs_base;
        }
    }
}

pub fn yield_now() {
    // Keep interrupts disabled across BOTH releasing `SCHEDULER` and `switch_threads` so a
    // timer IRQ cannot preempt after `sched.current` changed while still on `prev`'s stack.
    let _irq = IrqRestoreGuard::disable();

    let (prev_rsp_ptr, next_rsp) = {
        let mut guard = SCHEDULER.lock();
        let sched = match guard.as_mut() {
            Some(s) => s,
            None => return,
        };

        // Safely reap terminated threads now that we are on a valid running stack
        sched.dead_threads.clear();

        // If no other threads are ready, keep running
        if sched.ready_queue.is_empty() {
            return;
        }

        // Pop next thread from run queue
        let mut next = match sched.ready_queue.pop_front() {
            Some(t) => t,
            None => return,
        };

        let mut current = sched.current.take().expect("No current thread");
        if current.state == ThreadState::Running {
            current.state = ThreadState::Ready;
        }

        next.state = ThreadState::Running;
        sched.total_switches += 1;

        let next_rsp = next.rsp;
        let prev_rsp_ptr = if current.state == ThreadState::Ready {
            sched.ready_queue.push_back(current);
            &mut sched.ready_queue.back_mut().unwrap().rsp as *mut u64
        } else {
            core::ptr::null_mut()
        };

        activate_thread_hardware_state(&next);
        sched.current = Some(next);

        (prev_rsp_ptr, next_rsp)
    };

    crate::perf::pmu::record_sw_ctx_switch();
    // Perform context switch outside the spinlock to avoid holding locks across stack swap
    unsafe {
        switch_threads(prev_rsp_ptr, next_rsp);
    }
}

/// Called on every periodic APIC timer interrupt to service sleep queues and preempt threads.
pub fn timer_tick(current_tick: u64) {
    let tick_start = crate::perf::tsc::read_tsc();
    let (prev_rsp_ptr, next_rsp) = {
        let mut guard = SCHEDULER.lock();
        let sched = match guard.as_mut() {
            Some(s) => s,
            None => return,
        };

        // Safely reap terminated threads
        sched.dead_threads.clear();

        // 1. Wake up sleeping threads
        let mut i = 0;
        while i < sched.sleeping_queue.len() {
            if sched.sleeping_queue[i].sleep_until <= current_tick {
                let mut thread = sched.sleeping_queue.swap_remove(i);
                thread.state = ThreadState::Ready;
                sched.ready_queue.push_back(thread);
            } else {
                i += 1;
            }
        }

        // 2. Track tick on current thread
        if let Some(ref mut current) = sched.current {
            current.total_ticks += 1;
        }

        // 3. Preempt current thread if ready queue has candidates
        if sched.ready_queue.is_empty() {
            return;
        }

        let mut next = match sched.ready_queue.pop_front() {
            Some(t) => t,
            None => return,
        };

        let mut current = sched.current.take().expect("No current thread");
        if current.state == ThreadState::Running {
            current.state = ThreadState::Ready;
        }

        next.state = ThreadState::Running;
        sched.total_switches += 1;

        let next_rsp = next.rsp;
        let prev_rsp_ptr = if current.state == ThreadState::Ready {
            sched.ready_queue.push_back(current);
            &mut sched.ready_queue.back_mut().unwrap().rsp as *mut u64
        } else {
            core::ptr::null_mut()
        };

        activate_thread_hardware_state(&next);
        sched.current = Some(next);

        (prev_rsp_ptr, next_rsp)
    };

    let tick_elapsed = crate::perf::tsc::read_tsc().saturating_sub(tick_start);
    crate::perf::latency::SCHED_TICK_LATENCY.record(tick_elapsed);
    crate::perf::pmu::record_sw_ctx_switch();
    unsafe {
        switch_threads(prev_rsp_ptr, next_rsp);
    }
}

/// Puts the current thread to sleep for `ticks` timer intervals.
pub fn sleep(ticks: u64) {
    let current_tick = crate::arch::x86_64::apic::get_ticks();
    let wake_tick = current_tick + ticks;

    let _irq = IrqRestoreGuard::disable();

    let (prev_rsp_ptr, next_rsp) = {
        let mut guard = SCHEDULER.lock();
        let sched = match guard.as_mut() {
            Some(s) => s,
            None => return,
        };

        let mut next = match sched.ready_queue.pop_front() {
            Some(t) => t,
            None => {
                // No other threads ready to run; re-enable interrupts for APIC timer ticks.
                drop(guard);
                drop(_irq);
                crate::arch::x86_64::apic::sleep(ticks);
                return;
            }
        };

        let mut current = sched.current.take().expect("No current thread");
        current.state = ThreadState::Blocked;
        current.sleep_until = wake_tick;

        next.state = ThreadState::Running;
        sched.total_switches += 1;

        let next_rsp = next.rsp;
        sched.sleeping_queue.push(current);
        let prev_rsp_ptr = &mut sched.sleeping_queue.last_mut().unwrap().rsp as *mut u64;
        activate_thread_hardware_state(&next);
        sched.current = Some(next);

        (prev_rsp_ptr, next_rsp)
    };

    crate::perf::pmu::record_sw_ctx_switch();
    unsafe {
        switch_threads(prev_rsp_ptr, next_rsp);
    }
}

/// Blocks the current thread, transitioning it to ThreadState::Blocked,
/// and immediately context switches to the next ready thread.
pub fn block_current_thread() {
    let _irq = IrqRestoreGuard::disable();

    let (prev_rsp_ptr, next_rsp) = {
        let mut guard = SCHEDULER.lock();
        let sched = match guard.as_mut() {
            Some(s) => s,
            None => return,
        };

        sched.dead_threads.clear();

        let mut current = match sched.current.take() {
            Some(c) => c,
            None => return,
        };

        current.state = ThreadState::Blocked;
        let tid = current.id;
        sched.blocked_threads.insert(tid, current);
        let prev_rsp_ptr = &mut sched.blocked_threads.get_mut(&tid).unwrap().rsp as *mut u64;

        // Fetch next ready thread
        let mut next = match sched.ready_queue.pop_front() {
            Some(t) => t,
            None => {
                // If no threads ready, return and continue current thread
                let cur = sched.blocked_threads.remove(&tid).unwrap();
                sched.current = Some(cur);
                return;
            }
        };

        next.state = ThreadState::Running;
        sched.total_switches += 1;
        let next_rsp = next.rsp;

        activate_thread_hardware_state(&next);
        sched.current = Some(next);

        (prev_rsp_ptr, next_rsp)
    };

    crate::perf::pmu::record_sw_ctx_switch();
    unsafe {
        switch_threads(prev_rsp_ptr, next_rsp);
    }
}

/// Unblocks a previously blocked thread by moving it back to the ready queue.
pub fn wake_thread(id: ThreadId) -> bool {
    let mut guard = SCHEDULER.lock();
    if let Some(ref mut sched) = *guard {
        if let Some(mut thread) = sched.blocked_threads.remove(&id) {
            thread.state = ThreadState::Ready;
            sched.ready_queue.push_back(thread);
            return true;
        }
    }
    false
}

/// Returns the ThreadId of the currently executing thread.
pub fn current_thread_id() -> Option<ThreadId> {
    let guard = SCHEDULER.lock();
    guard.as_ref().and_then(|s| s.current.as_ref().map(|t| t.id))
}

/// Spawns a user thread in the specified process.
pub fn spawn_user(
    name: &str,
    entry: u64,
    user_stack: u64,
    arg: u64,
    tls_base: u64,
    pid: super::process::ProcessId,
    priority: u8,
) -> ThreadId {
    let thread = Box::new(Thread::new_user(name, entry, user_stack, arg, tls_base, pid, priority));
    let id = thread.id;

    if let Some(ref mut sched) = *SCHEDULER.lock() {
        println!("[TASK] Spawned user thread #{} \"{}\" in PID {} (entry {:#x}, stack {:#x})",
            id.0, thread.name, pid.0, entry, user_stack
        );
        sched.ready_queue.push_back(thread);
    }

    id
}

/// Terminates and deschedules all non-current threads belonging to `pid`.
///
/// Moves matching threads from `ready_queue`, `sleeping_queue`, and `blocked_threads`
/// into `dead_threads` so they cannot continue executing or reading console input
/// after their process is marked `Zombie` / reaped.
pub fn terminate_process_threads(pid: super::process::ProcessId) {
    let _irq = IrqRestoreGuard::disable();
    let mut guard = SCHEDULER.lock();
    let sched = match guard.as_mut() {
        Some(s) => s,
        None => return,
    };

    let mut i = 0;
    while i < sched.ready_queue.len() {
        if sched.ready_queue[i].process_id == Some(pid) {
            if let Some(mut t) = sched.ready_queue.remove(i) {
                t.state = ThreadState::Terminated;
                sched.dead_threads.push(t);
            }
        } else {
            i += 1;
        }
    }

    let mut i = 0;
    while i < sched.sleeping_queue.len() {
        if sched.sleeping_queue[i].process_id == Some(pid) {
            let mut t = sched.sleeping_queue.swap_remove(i);
            t.state = ThreadState::Terminated;
            sched.dead_threads.push(t);
        } else {
            i += 1;
        }
    }

    let blocked_ids: Vec<ThreadId> = sched
        .blocked_threads
        .iter()
        .filter_map(|(&tid, t)| {
            if t.process_id == Some(pid) {
                Some(tid)
            } else {
                None
            }
        })
        .collect();
    for tid in blocked_ids {
        if let Some(mut t) = sched.blocked_threads.remove(&tid) {
            t.state = ThreadState::Terminated;
            sched.dead_threads.push(t);
        }
    }
}

/// Terminates the current thread cleanly.
pub fn exit() -> ! {
    crate::sync::disable_interrupts();
    let next_rsp = {
        let mut guard = SCHEDULER.lock();
        let sched = guard.as_mut().expect("Scheduler not active");

        if let Some(mut current) = sched.current.take() {
            println!("[TASK] Thread #{} \"{}\" finished (total ticks: {}).", current.id.0, current.name, current.total_ticks);
            current.state = ThreadState::Terminated;
            // Defer dropping until we are running on another thread's stack!
            sched.dead_threads.push(current);
        }

        // Schedule next thread
        if let Some(mut next) = sched.ready_queue.pop_front() {
            next.state = ThreadState::Running;
            let rsp = next.rsp;
            activate_thread_hardware_state(&next);
            sched.current = Some(next);
            sched.total_switches += 1;
            rsp
        } else {
            0
        }
    };

    if next_rsp != 0 {
        crate::perf::pmu::record_sw_ctx_switch();
        let mut dummy: u64 = 0;
        unsafe {
            switch_threads(&mut dummy as *mut u64, next_rsp);
        }
    }

    // If no threads remain, halt CPU
    loop {
        unsafe {
            core::arch::asm!("sti; hlt");
        }
    }
}

/// Diagnostic thread information struct for inspection.
#[derive(Debug, Clone)]
pub struct ThreadInfo {
    pub id: ThreadId,
    pub name: alloc::string::String,
    pub state: ThreadState,
    pub priority: u8,
    pub total_ticks: u64,
    pub is_user: bool,
    pub process_id: Option<super::process::ProcessId>,
    pub stack_bottom: u64,
    pub stack_top: u64,
    pub fs_base: u64,
}

/// Returns a snapshot of all active, sleeping, and blocked threads.
pub fn thread_list() -> Vec<ThreadInfo> {
    let guard = SCHEDULER.lock();
    let mut list = Vec::new();
    if let Some(ref sched) = *guard {
        if let Some(ref cur) = sched.current {
            list.push(ThreadInfo {
                id: cur.id,
                name: cur.name.clone(),
                state: cur.state,
                priority: cur.priority,
                total_ticks: cur.total_ticks,
                is_user: cur.is_user,
                process_id: cur.process_id,
                stack_bottom: cur.stack.bottom(),
                stack_top: cur.stack.top(),
                fs_base: cur.fs_base,
            });
        }
        for t in &sched.ready_queue {
            list.push(ThreadInfo {
                id: t.id,
                name: t.name.clone(),
                state: t.state,
                priority: t.priority,
                total_ticks: t.total_ticks,
                is_user: t.is_user,
                process_id: t.process_id,
                stack_bottom: t.stack.bottom(),
                stack_top: t.stack.top(),
                fs_base: t.fs_base,
            });
        }
        for (_, t) in &sched.blocked_threads {
            list.push(ThreadInfo {
                id: t.id,
                name: t.name.clone(),
                state: t.state,
                priority: t.priority,
                total_ticks: t.total_ticks,
                is_user: t.is_user,
                process_id: t.process_id,
                stack_bottom: t.stack.bottom(),
                stack_top: t.stack.top(),
                fs_base: t.fs_base,
            });
        }
        for t in &sched.sleeping_queue {
            list.push(ThreadInfo {
                id: t.id,
                name: t.name.clone(),
                state: t.state,
                priority: t.priority,
                total_ticks: t.total_ticks,
                is_user: t.is_user,
                process_id: t.process_id,
                stack_bottom: t.stack.bottom(),
                stack_top: t.stack.top(),
                fs_base: t.fs_base,
            });
        }
    }
    list
}

/// Returns current scheduler statistics.
pub fn stats() -> (usize, u64) {
    let guard = SCHEDULER.lock();
    if let Some(ref sched) = *guard {
        (sched.ready_queue.len(), sched.total_switches)
    } else {
        (0, 0)
    }
}
