//! GitHub's standard hosted runners.

use pipeline_ir::{Arch, Os, Requires};

const GIB: u64 = 1 << 30;

pub struct Runner {
    /// Pinned to a version, as `-latest` moves.
    pub label: &'static str,
    os: Os,
    arch: Arch,
    /// For public repositories, then private: CPUs and memory in GiB. Less
    /// than advertised, since a "16 GB" machine doesn't have 16 GiB to use.
    public: (u64, u64),
    private: (u64, u64),
}

/// Advertised as 14 GB.
const DISK_GIB: u64 = 13;

/// In order of preference.
const RUNNERS: [Runner; 4] = [
    Runner {
        label: "ubuntu-24.04",
        os: Os::Linux,
        arch: Arch::X86_64,
        public: (4, 15),
        private: (2, 7),
    },
    Runner {
        label: "ubuntu-24.04-arm",
        os: Os::Linux,
        arch: Arch::Aarch64,
        public: (4, 15),
        private: (2, 7),
    },
    Runner {
        label: "macos-15",
        os: Os::Macos,
        arch: Arch::Aarch64,
        public: (3, 7),
        private: (3, 7),
    },
    Runner {
        label: "macos-15-intel",
        os: Os::Macos,
        arch: Arch::X86_64,
        public: (4, 13),
        private: (4, 13),
    },
];

/// The first runner that is enough, or everything the likeliest one lacks.
pub fn choose(needs: &Requires, public: bool) -> Result<&'static Runner, Vec<String>> {
    let right_kind = |r: &&Runner| {
        (needs.os == Os::Any || needs.os == r.os)
            && (needs.arch == Arch::Any || needs.arch == r.arch)
    };
    let mut first = None;
    for runner in RUNNERS.iter().filter(right_kind) {
        let lacks = runner.lacks(needs, public);
        if lacks.is_empty() {
            return Ok(runner);
        }
        first.get_or_insert(lacks);
    }
    Err(first.expect("there is a runner of every kind"))
}

impl Runner {
    pub fn is_linux(&self) -> bool {
        self.os == Os::Linux
    }

    fn lacks(&self, needs: &Requires, public: bool) -> Vec<String> {
        let (cpus, memory) = if public { self.public } else { self.private };
        let mut lacks = Vec::new();
        for (what, needed, has, for_public) in [
            ("CPUs", needs.cpus, cpus, self.public.0),
            (
                "GiB of memory",
                needs.memory_bytes.div_ceil(GIB),
                memory,
                self.public.1,
            ),
            (
                "GiB of disk",
                needs.disk_bytes.div_ceil(GIB),
                DISK_GIB,
                DISK_GIB,
            ),
        ] {
            if needed > has {
                let mut why = format!("needs {needed} {what}; {} has {has}", self.label);
                if needed <= for_public {
                    why += &format!(
                        ", or {for_public} in a public repository, which \
                         extension(\"github\", json!({{\"public\": true}})) says it is"
                    );
                }
                lacks.push(why);
            }
        }
        lacks
    }
}
