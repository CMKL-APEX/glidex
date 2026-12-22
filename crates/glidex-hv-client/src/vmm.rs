//! Which VMM a node runs, from the installer's record
//! (spec/32-live-migration.md decision 28). The binary can't say: Pylon's
//! VMM reports Cloud Hypervisor's version, and the option that marks it as
//! Pylon's is in releases that restore the implementation registers too.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Where `glidex-install` writes the record.
pub const VMM_RECORD_FILE: &str = "/usr/local/share/glidex/vmm.json";

/// The first Pylon release whose restore leaves MIDR, REVIDR and AIDR to
/// the host (pylon#166; decision 27).
const PYLON_SKIPS_IMPLEMENTATION_FROM: (u32, u32, u32) = (0, 0, 13);

/// What the installer put at `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmmRecord {
    /// The binary, `/usr/local/bin/cloud-hypervisor`.
    pub path: String,
    /// The VMM and release it came from.
    #[serde(flatten)]
    pub vmm: Vmm,
    /// Its sha256, hex.
    pub sha256: String,
}

/// A VMM and its release, as a node reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vmm {
    /// `cloud-hypervisor` or `pylon`.
    pub source: String,
    /// The release's tag: `v55.0`, `v0.0.13`.
    pub release: String,
}

impl Vmm {
    /// Whether a restore leaves the implementation registers to the host.
    pub fn skips_implementation_regs(&self) -> bool {
        self.source == "pylon"
            && release_triple(&self.release).is_some_and(|v| v >= PYLON_SKIPS_IMPLEMENTATION_FROM)
    }
}

/// `v0.0.13` (or `v0.0.14-rc1`) as numbers.
fn release_triple(tag: &str) -> Option<(u32, u32, u32)> {
    let core = tag.strip_prefix('v')?.split('-').next()?;
    let mut it = core.split('.').map(|p| p.parse::<u32>().ok());
    let t = (it.next()??, it.next()??, it.next().unwrap_or(Some(0))?);
    it.next().is_none().then_some(t)
}

impl VmmRecord {
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        let mut s = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        s.push('\n');
        std::fs::write(path, s)
    }

    pub fn read(path: &Path) -> std::io::Result<VmmRecord> {
        let raw = std::fs::read_to_string(path)?;
        serde_json::from_str(&raw)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vmm(source: &str, release: &str) -> Vmm {
        Vmm {
            source: source.into(),
            release: release.into(),
        }
    }

    #[test]
    fn only_pylon_from_v0_0_13_skips_the_registers() {
        assert!(vmm("pylon", "v0.0.13").skips_implementation_regs());
        assert!(vmm("pylon", "v0.0.14-rc1").skips_implementation_regs());
        assert!(vmm("pylon", "v0.1.0").skips_implementation_regs());
        assert!(!vmm("pylon", "v0.0.12").skips_implementation_regs());
        assert!(!vmm("pylon", "v0.0.9-rc3").skips_implementation_regs());
        assert!(!vmm("pylon", "main").skips_implementation_regs());
        assert!(!vmm("cloud-hypervisor", "v55.0").skips_implementation_regs());
        assert!(!vmm("cloud-hypervisor", "v99.0").skips_implementation_regs());
    }

    #[test]
    fn the_record_round_trips_flat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vmm.json");
        let r = VmmRecord {
            path: "/usr/local/bin/cloud-hypervisor".into(),
            vmm: vmm("pylon", "v0.0.13"),
            sha256: "ab".repeat(32),
        };
        r.write(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"source\": \"pylon\""), "{raw}");
        assert_eq!(VmmRecord::read(&path).unwrap(), r);
        std::fs::write(&path, "{}").unwrap();
        assert!(VmmRecord::read(&path).is_err());
    }
}
