//! What this machine has, and whether that's enough for a job.

use std::fs;
use std::path::Path;
use std::process::Command;

use pipeline_ir::{Arch, Environment, Job, Os};

const GIB: u64 = 1 << 30;

#[derive(Clone, Debug)]
pub struct Host {
    pub os: Os,
    pub arch: Arch,
    pub cpus: u64,
    pub memory_bytes: u64,
    /// Free, where jobs keep their files.
    pub disk_bytes: u64,
}

impl Host {
    pub fn here(state: &Path) -> Result<Self, String> {
        let os = match std::env::consts::OS {
            "macos" => Os::Macos,
            "linux" => Os::Linux,
            other => return Err(format!("jobs can't run on {other}")),
        };
        let arch = match std::env::consts::ARCH {
            "aarch64" => Arch::Aarch64,
            "x86_64" => Arch::X86_64,
            other => return Err(format!("jobs can't run on {other}")),
        };
        let cpus = std::thread::available_parallelism()
            .map_err(|e| format!("can't count the CPUs: {e}"))?;
        let disk = rustix::fs::statvfs(state)
            .map_err(|e| format!("can't measure the disk at {}: {e}", state.display()))?;
        Ok(Self {
            os,
            arch,
            cpus: cpus.get() as u64,
            memory_bytes: memory(os).ok_or("can't measure the memory")?,
            disk_bytes: disk.f_bavail.saturating_mul(disk.f_frsize),
        })
    }

    /// Why the job can't run here, if it can't.
    pub fn lacks(&self, job: &Job) -> Option<String> {
        let needs = &job.requires;
        if matches!(job.environment, Environment::Container { .. }) {
            return Some("runs in a container, which local runs can't do yet".into());
        }
        if needs.os != Os::Any && needs.os != self.os {
            return Some(format!("needs {}", os(needs.os)));
        }
        if needs.arch != Arch::Any && needs.arch != self.arch {
            return Some(format!("needs {}", arch(needs.arch)));
        }
        if needs.cpus > self.cpus {
            return Some(format!(
                "needs {} CPUs; this machine has {}",
                needs.cpus, self.cpus
            ));
        }
        for (what, needed, has) in [
            ("memory", needs.memory_bytes, self.memory_bytes),
            ("free disk", needs.disk_bytes, self.disk_bytes),
        ] {
            if needed > has {
                return Some(format!(
                    "needs {} GiB of {what}; this machine has {}",
                    needed.div_ceil(GIB),
                    has / GIB
                ));
            }
        }
        None
    }
}

fn os(os: Os) -> &'static str {
    match os {
        Os::Linux => "Linux",
        Os::Macos => "macOS",
        Os::Any => "any system",
    }
}

fn arch(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => "x86_64",
        Arch::Aarch64 => "aarch64",
        Arch::Any => "any processor",
    }
}

fn memory(os: Os) -> Option<u64> {
    if os == Os::Linux {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        let line = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
        return Some(line.trim().strip_suffix(" kB")?.parse::<u64>().ok()? * 1024);
    }
    let read = Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    String::from_utf8(read.stdout).ok()?.trim().parse().ok()
}
