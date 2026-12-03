//! Dynamic `/proc` Virtual Filesystem (`ProcFs`).
//!
//! Exposes live kernel and process information under `/proc`:
//! - `/proc/meminfo`
//! - `/proc/uptime`
//! - `/proc/cpuinfo`
//! - `/proc/self` -> current process directory
//! - `/proc/<pid>/stat`, `/proc/<pid>/cmdline`, `/proc/<pid>/status`, `/proc/<pid>/exe`

use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::fs::vfs::{DirEntry, FileStat, FileSystem, FileType, FsError, Inode};
use crate::task::process::{ProcessId, ProcessState, PROCESS_TABLE};

/// Virtual `/proc` filesystem driver.
pub struct ProcFs;

impl ProcFs {
    pub const fn new() -> Self {
        Self
    }
}

impl FileSystem for ProcFs {
    fn name(&self) -> &str {
        "procfs"
    }

    fn root(&self) -> Arc<dyn Inode> {
        Arc::new(ProcRootDir)
    }
}

/// Root `/proc` directory inode.
struct ProcRootDir;

impl Inode for ProcRootDir {
    fn stat(&self) -> FileStat {
        FileStat {
            inode_num: 1,
            file_type: FileType::Directory,
            size: 0,
            mode: 0o555,
        }
    }

    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize, FsError> {
        Err(FsError::IsADirectory)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, FsError> {
        Err(FsError::IsADirectory)
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, FsError> {
        match name {
            "meminfo" => Ok(Arc::new(ProcVirtualFile::new(ProcFileKind::Meminfo, 2))),
            "uptime" => Ok(Arc::new(ProcVirtualFile::new(ProcFileKind::Uptime, 3))),
            "cpuinfo" => Ok(Arc::new(ProcVirtualFile::new(ProcFileKind::Cpuinfo, 4))),
            "self" => {
                let pid = crate::task::syscall::current_pid();
                Ok(Arc::new(ProcSymlink::new(format!("{}", pid.0), 5)))
            }
            _ => {
                let pid_num = name.parse::<u64>().map_err(|_| FsError::NotFound)?;
                let pid = ProcessId(pid_num);
                let exists = {
                    let table = PROCESS_TABLE.lock();
                    table
                        .get(pid)
                        .map_or(false, |p| p.state != ProcessState::Terminated)
                };
                if exists {
                    Ok(Arc::new(ProcPidDir::new(pid)))
                } else {
                    Err(FsError::NotFound)
                }
            }
        }
    }

    fn read_dir(&self) -> Result<Vec<DirEntry>, FsError> {
        let mut entries = Vec::new();
        entries.push(DirEntry {
            name: "meminfo".to_string(),
            inode_num: 2,
            file_type: FileType::File,
        });
        entries.push(DirEntry {
            name: "uptime".to_string(),
            inode_num: 3,
            file_type: FileType::File,
        });
        entries.push(DirEntry {
            name: "cpuinfo".to_string(),
            inode_num: 4,
            file_type: FileType::File,
        });
        entries.push(DirEntry {
            name: "self".to_string(),
            inode_num: 5,
            file_type: FileType::Symlink,
        });

        let table = PROCESS_TABLE.lock();
        for (pid, proc) in table.iter() {
            if proc.state != ProcessState::Terminated {
                entries.push(DirEntry {
                    name: format!("{}", pid.0),
                    inode_num: 1000 + pid.0 * 16,
                    file_type: FileType::Directory,
                });
            }
        }
        Ok(entries)
    }

    fn create(&self, _name: &str, _file_type: FileType) -> Result<Arc<dyn Inode>, FsError> {
        Err(FsError::PermissionDenied)
    }
}

/// Per-process `/proc/<pid>` directory inode.
struct ProcPidDir {
    pid: ProcessId,
}

impl ProcPidDir {
    fn new(pid: ProcessId) -> Self {
        Self { pid }
    }

    fn base_inode(&self) -> u64 {
        1000 + self.pid.0 * 16
    }
}

impl Inode for ProcPidDir {
    fn stat(&self) -> FileStat {
        FileStat {
            inode_num: self.base_inode(),
            file_type: FileType::Directory,
            size: 0,
            mode: 0o555,
        }
    }

    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize, FsError> {
        Err(FsError::IsADirectory)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, FsError> {
        Err(FsError::IsADirectory)
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, FsError> {
        let exists = {
            let table = PROCESS_TABLE.lock();
            table
                .get(self.pid)
                .map_or(false, |p| p.state != ProcessState::Terminated)
        };
        if !exists {
            return Err(FsError::NotFound);
        }

        let base = self.base_inode();
        match name {
            "stat" => Ok(Arc::new(ProcVirtualFile::new(
                ProcFileKind::PidStat(self.pid),
                base + 1,
            ))),
            "cmdline" => Ok(Arc::new(ProcVirtualFile::new(
                ProcFileKind::PidCmdline(self.pid),
                base + 2,
            ))),
            "status" => Ok(Arc::new(ProcVirtualFile::new(
                ProcFileKind::PidStatus(self.pid),
                base + 3,
            ))),
            "exe" => {
                let name = {
                    let table = PROCESS_TABLE.lock();
                    table.get(self.pid).map(|p| p.name.clone()).unwrap_or_default()
                };
                let target = if name.starts_with('/') {
                    name
                } else if name == "sh" || name == "init" {
                    "/bin/sh".to_string()
                } else {
                    format!("/bin/{}", name)
                };
                Ok(Arc::new(ProcSymlink::new(target, base + 4)))
            }
            _ => Err(FsError::NotFound),
        }
    }

    fn read_dir(&self) -> Result<Vec<DirEntry>, FsError> {
        let base = self.base_inode();
        Ok(alloc::vec![
            DirEntry {
                name: "stat".to_string(),
                inode_num: base + 1,
                file_type: FileType::File,
            },
            DirEntry {
                name: "cmdline".to_string(),
                inode_num: base + 2,
                file_type: FileType::File,
            },
            DirEntry {
                name: "status".to_string(),
                inode_num: base + 3,
                file_type: FileType::File,
            },
            DirEntry {
                name: "exe".to_string(),
                inode_num: base + 4,
                file_type: FileType::Symlink,
            },
        ])
    }

    fn create(&self, _name: &str, _file_type: FileType) -> Result<Arc<dyn Inode>, FsError> {
        Err(FsError::PermissionDenied)
    }
}

#[derive(Clone, Copy)]
enum ProcFileKind {
    Meminfo,
    Uptime,
    Cpuinfo,
    PidStat(ProcessId),
    PidCmdline(ProcessId),
    PidStatus(ProcessId),
}

struct ProcSymlink {
    target: String,
    inode_num: u64,
}

impl ProcSymlink {
    fn new(target: String, inode_num: u64) -> Self {
        Self { target, inode_num }
    }
}

impl Inode for ProcSymlink {
    fn stat(&self) -> FileStat {
        FileStat {
            inode_num: self.inode_num,
            file_type: FileType::Symlink,
            size: self.target.len(),
            mode: 0o777,
        }
    }

    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize, FsError> {
        Err(FsError::InvalidInput)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, FsError> {
        Err(FsError::PermissionDenied)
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

    fn readlink(&self) -> Result<String, FsError> {
        Ok(self.target.clone())
    }
}

struct ProcVirtualFile {
    kind: ProcFileKind,
    inode_num: u64,
}

impl ProcVirtualFile {
    fn new(kind: ProcFileKind, inode_num: u64) -> Self {
        Self { kind, inode_num }
    }

    fn generate_content(&self) -> Vec<u8> {
        match self.kind {
            ProcFileKind::Meminfo => {
                let (total_kb, free_kb) = if let Some(st) = crate::memory::stats() {
                    (st.total_bytes / 1024, st.free_bytes / 1024)
                } else {
                    (512 * 1024, 256 * 1024)
                };
                format!(
                    "MemTotal:       {:8} kB\n\
                     MemFree:        {:8} kB\n\
                     MemAvailable:   {:8} kB\n\
                     Buffers:               0 kB\n\
                     Cached:                0 kB\n\
                     SwapTotal:             0 kB\n\
                     SwapFree:              0 kB\n",
                    total_kb, free_kb, free_kb
                )
                .into_bytes()
            }
            ProcFileKind::Uptime => {
                let ms = crate::arch::x86_64::apic::get_ticks();
                let secs = ms / 1000;
                let centisecs = (ms % 1000) / 10;
                format!("{}.{:02} 0.00\n", secs, centisecs).into_bytes()
            }
            ProcFileKind::Cpuinfo => {
                let cpus = crate::arch::x86_64::smp::online_cpu_count().max(1);
                let mut out = String::new();
                for cpu in 0..cpus {
                    out.push_str(&format!(
                        "processor\t: {}\n\
                         vendor_id\t: GenuineIntel\n\
                         cpu family\t: 6\n\
                         model\t\t: 0\n\
                         model name\t: x86_64 NullOS Virtual CPU\n\
                         stepping\t: 0\n\
                         cpu MHz\t\t: 2000.000\n\
                         cache size\t: 4096 KB\n\
                         physical id\t: 0\n\
                         siblings\t: {}\n\
                         core id\t\t: {}\n\
                         cpu cores\t: {}\n\
                         flags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 syscall nx lm\n\n",
                        cpu, cpus, cpu, cpus
                    ));
                }
                out.into_bytes()
            }
            ProcFileKind::PidStat(pid) => {
                let info = {
                    let table = PROCESS_TABLE.lock();
                    table.get(pid).map(|p| {
                        (
                            p.name.clone(),
                            p.state,
                            p.parent_pid.map_or(0, |pp| pp.0),
                            p.threads.len().max(1),
                        )
                    })
                };
                match info {
                    Some((name, state, ppid, num_threads)) => {
                        let comm = name.rsplit('/').next().unwrap_or(&name);
                        let state_char = match state {
                            ProcessState::Created | ProcessState::Ready | ProcessState::Running => 'R',
                            ProcessState::Waiting(_) => 'S',
                            ProcessState::Zombie(_) => 'Z',
                            ProcessState::Terminated => 'X',
                        };
                        format!(
                            "{} ({}) {} {} {} {} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 {} 0 0 4194304 1024 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0\n",
                            pid.0, comm, state_char, ppid, pid.0, pid.0, num_threads
                        )
                        .into_bytes()
                    }
                    None => Vec::new(),
                }
            }
            ProcFileKind::PidCmdline(pid) => {
                let name = {
                    let table = PROCESS_TABLE.lock();
                    table.get(pid).map(|p| p.name.clone())
                };
                match name {
                    Some(n) => format!("{}\0", n).into_bytes(),
                    None => Vec::new(),
                }
            }
            ProcFileKind::PidStatus(pid) => {
                let info = {
                    let table = PROCESS_TABLE.lock();
                    table.get(pid).map(|p| {
                        (
                            p.name.clone(),
                            p.state,
                            p.parent_pid.map_or(0, |pp| pp.0),
                            p.threads.len().max(1),
                        )
                    })
                };
                match info {
                    Some((name, state, ppid, num_threads)) => {
                        let comm = name.rsplit('/').next().unwrap_or(&name);
                        let (state_char, state_desc) = match state {
                            ProcessState::Created | ProcessState::Ready | ProcessState::Running => {
                                ('R', "running")
                            }
                            ProcessState::Waiting(_) => ('S', "sleeping"),
                            ProcessState::Zombie(_) => ('Z', "zombie"),
                            ProcessState::Terminated => ('X', "dead"),
                        };
                        format!(
                            "Name:\t{}\n\
                             Umask:\t0022\n\
                             State:\t{} ({})\n\
                             Tgid:\t{}\n\
                             Ngid:\t0\n\
                             Pid:\t{}\n\
                             PPid:\t{}\n\
                             TracerPid:\t0\n\
                             Uid:\t0\t0\t0\t0\n\
                             Gid:\t0\t0\t0\t0\n\
                             Threads:\t{}\n\
                             VmSize:\t    4096 kB\n\
                             VmRSS:\t    1024 kB\n",
                            comm, state_char, state_desc, pid.0, pid.0, ppid, num_threads
                        )
                        .into_bytes()
                    }
                    None => Vec::new(),
                }
            }
        }
    }
}

impl Inode for ProcVirtualFile {
    fn stat(&self) -> FileStat {
        FileStat {
            inode_num: self.inode_num,
            file_type: FileType::File,
            size: self.generate_content().len(),
            mode: 0o444,
        }
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
        let content = self.generate_content();
        if offset >= content.len() {
            return Ok(0);
        }
        let n = core::cmp::min(buf.len(), content.len() - offset);
        buf[..n].copy_from_slice(&content[offset..offset + n]);
        Ok(n)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, FsError> {
        Err(FsError::PermissionDenied)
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
}
