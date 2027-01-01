//! What a host's KVM offers a guest, and whether a VM booted on one host
//! fits another (spec/32-live-migration.md §9, decisions 4 and 11).
//!
//! A root oneshot at boot (`glidex-vm-shim --kvm-cpuid`, from
//! `glidex-kvm-cpuid.service`) asks KVM for `KVM_GET_SUPPORTED_CPUID` and
//! writes [`KvmCpuidFile`] to [`KVM_CPUID_FILE`]; the control plane, which
//! has no `/dev/kvm`, reads the file into the node's status.
//!
//! Compatibility follows Cloud Hypervisor's own check on a migration's
//! target (`CpuidFeatureEntry::check_cpuid_compatibility` in v55.0): the
//! same registers and the same comparisons, so glidex refuses what Cloud
//! Hypervisor would and names the register before any memory is sent.
//! Glidex runs every VM with nested virtualization (spec/32 decision 10),
//! so the list includes the SVM leaf Cloud Hypervisor checks only then.
//!
//! On aarch64 there is no CPUID: the file has no entries. It says instead
//! whether KVM offers a guest EL2 (`KVM_CAP_ARM_EL2`), without which Cloud
//! Hypervisor refuses `nested=on` (spec/32 decision 23), and holds the ID
//! registers a VM's vCPU gets ([`crate::arm_id`], decision 24).

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Where the boot step writes what KVM offers.
pub const KVM_CPUID_FILE: &str = "/run/glidex/kvm-cpuid.json";

/// One CPUID leaf and subleaf as KVM reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuidEntry {
    pub function: u32,
    pub index: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

/// The host's CPU and kernel, for people: they don't decide a fit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCpu {
    pub vendor: String,
    pub family: u32,
    pub model: u32,
    pub stepping: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microcode: Option<String>,
    /// The running kernel's release, whose KVM the entries come from.
    pub kernel: String,
}

/// The file the boot step writes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvmCpuidFile {
    pub cpu: HostCpu,
    pub entries: Vec<CpuidEntry>,
    /// aarch64 only: whether KVM offers a guest EL2, which nested
    /// virtualization needs (spec/32 decision 23).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arm_el2: Option<bool>,
    /// aarch64 only: the ID registers a VM's vCPU gets (decision 24).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arm: Option<crate::arm_id::ArmCpu>,
    /// x86_64 only: the TSC rate KVM gives a new vCPU, in kHz, which a
    /// Pylon VM's migration compares (decisions 31, 32).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tsc_khz: Option<u32>,
}

impl KvmCpuidFile {
    pub fn read(path: &Path) -> std::io::Result<KvmCpuidFile> {
        let raw = std::fs::read(path)?;
        serde_json::from_slice(&raw)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    /// Write atomically, readable by all: the control plane runs as
    /// another user.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
        std::fs::rename(&tmp, path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reg {
    Eax,
    Ebx,
    Ecx,
    Edx,
}

impl Reg {
    fn of(self, e: &CpuidEntry) -> u32 {
        match self {
            Reg::Eax => e.eax,
            Reg::Ebx => e.ebx,
            Reg::Ecx => e.ecx,
            Reg::Edx => e.edx,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Reg::Eax => "eax",
            Reg::Ebx => "ebx",
            Reg::Ecx => "ecx",
            Reg::Edx => "edx",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    /// Every bit the VM has, the target has.
    Subset,
    /// [`Check::Subset`], but for these bits.
    SubsetExcept(u32),
    Equal,
    /// The VM's value, as a number, is at most the target's.
    NotGreater,
    /// AMD's leaf 0x8000_0021 EAX (v55's
    /// `extended_feature_identification2_eax_compatible`): some bits must
    /// be equal, "defeatures" the target may have only if the VM did, one
    /// bit ignored, the rest a subset.
    ExtendedFeatures2Eax,
}

/// Leaf 0x8000_0008 EBX bit 20, `EFER_LMSLE_UNSUPPORTED`: obsolete, ignored.
const EFER_LMSLE_UNSUPPORTED: u32 = 1 << 20;

impl Check {
    fn holds(self, vm: u32, target: u32) -> bool {
        match self {
            Check::Subset => vm & !target == 0,
            Check::SubsetExcept(ignored) => vm & !target & !ignored == 0,
            Check::Equal => vm == target,
            Check::NotGreater => vm <= target,
            Check::ExtendedFeatures2Eax => {
                // NullSelectClearsBase, OpcodeReclaim, and reserved bits.
                const EQUAL: u32 = 1 << 6 | 1 << 16 | 1 << 4 | 1 << 25 | 1 << 26;
                // FsGsBaseWriteNotSerializing, NoSmmCtlMsr.
                const DEFEATURES: u32 = 1 << 1 | 1 << 9;
                // L2TlbSizeX32.
                const IGNORED: u32 = 1 << 14;
                const SUBSET: u32 = !(EQUAL | DEFEATURES | IGNORED);
                vm & EQUAL == target & EQUAL
                    && target & DEFEATURES & !vm == 0
                    && vm & SUBSET & !target == 0
            }
        }
    }
}

/// Cloud Hypervisor v55.0's list: leaf, subleaf, register, comparison.
const CHECKED: &[(u32, u32, Reg, Check)] = &[
    (0x1, 0, Reg::Ecx, Check::Subset),
    (0x1, 0, Reg::Edx, Check::Subset),
    (0x7, 0, Reg::Eax, Check::NotGreater),
    (0x7, 0, Reg::Ebx, Check::Subset),
    (0x7, 0, Reg::Ecx, Check::Subset),
    (0x7, 0, Reg::Edx, Check::Subset),
    (0x7, 1, Reg::Eax, Check::Subset),
    (0x7, 1, Reg::Ecx, Check::Subset),
    (0x7, 1, Reg::Edx, Check::Subset),
    (0x7, 2, Reg::Edx, Check::Subset),
    (0xd, 0, Reg::Eax, Check::Subset),
    (0xd, 0, Reg::Edx, Check::Subset),
    (0xd, 1, Reg::Eax, Check::Subset),
    (0xd, 1, Reg::Ecx, Check::Subset),
    (0xd, 1, Reg::Edx, Check::Subset),
    (0x1d, 0, Reg::Eax, Check::NotGreater),
    (0x1e, 0, Reg::Eax, Check::NotGreater),
    (0x1e, 1, Reg::Eax, Check::Subset),
    (0x8000_0001, 0, Reg::Ecx, Check::Subset),
    (0x8000_0001, 0, Reg::Edx, Check::Subset),
    (
        0x8000_0008,
        0,
        Reg::Ebx,
        Check::SubsetExcept(EFER_LMSLE_UNSUPPORTED),
    ),
    (0x8000_0021, 0, Reg::Ecx, Check::Subset),
    // SVM: checked by Cloud Hypervisor only with nested virtualization.
    (0x8000_000a, 0, Reg::Edx, Check::Subset),
    (0x4000_0000, 0, Reg::Eax, Check::NotGreater),
    (0x4000_0000, 0, Reg::Ebx, Check::Equal),
    (0x4000_0000, 0, Reg::Ecx, Check::Equal),
    (0x4000_0000, 0, Reg::Edx, Check::Equal),
    (0x4000_0001, 0, Reg::Eax, Check::Subset),
    (0x4000_0001, 0, Reg::Ebx, Check::Subset),
    (0x4000_0001, 0, Reg::Ecx, Check::Subset),
    (0x4000_0001, 0, Reg::Edx, Check::Subset),
    (0x8000_0021, 0, Reg::Eax, Check::ExtendedFeatures2Eax),
];

/// Bits Cloud Hypervisor sets in every guest on KVM, whatever KVM offers
/// (`required_common_cpuid_updates` in its `arch` crate): leaf 0x1 ECX
/// HYPERVISOR (31) and TSC_DEADLINE_TIMER (24), and EDX MTRR (12). The
/// guests of both hosts have them, so [`fits`] doesn't compare them: a
/// kernel whose KVM doesn't list them (6.8 doesn't list the ECX two) would
/// otherwise be refused for a VM it would take (#585).
const VMM_SET: &[(u32, u32, Reg, u32)] = &[
    (0x1, 0, Reg::Ecx, (1 << 31) | (1 << 24)),
    (0x1, 0, Reg::Edx, 1 << 12),
];

/// One checked register's value: what node and VM status keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuidValue {
    pub leaf: u32,
    pub subleaf: u32,
    pub reg: Reg,
    pub value: u32,
}

/// The checked registers of `entries`, in the list's order; a leaf KVM
/// doesn't report counts as zero, as Cloud Hypervisor counts it.
pub fn checked_values(entries: &[CpuidEntry]) -> Vec<CpuidValue> {
    CHECKED
        .iter()
        .map(|&(leaf, subleaf, reg, _)| CpuidValue {
            leaf,
            subleaf,
            reg,
            value: entries
                .iter()
                .find(|e| e.function == leaf && e.index == subleaf)
                .map(|e| reg.of(e))
                .unwrap_or(0),
        })
        .collect()
}

/// The first register where a VM doesn't fit a target.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.describe())]
pub struct Misfit {
    pub leaf: u32,
    pub subleaf: u32,
    pub reg: Reg,
    pub vm: u32,
    pub target: u32,
}

impl Misfit {
    fn describe(&self) -> String {
        let at = format!(
            "CPUID leaf {:#x} subleaf {} {}",
            self.leaf,
            self.subleaf,
            self.reg.name()
        );
        let missing = self.vm & !self.target;
        if missing != 0 && missing != self.vm {
            format!(
                "{at}: the node lacks bits {missing:#010x} the VM booted with ({:#010x} against {:#010x})",
                self.vm, self.target
            )
        } else {
            format!(
                "{at}: the VM booted with {:#010x}, the node offers {:#010x}",
                self.vm, self.target
            )
        }
    }
}

/// Whether a VM that booted with `vm` can run where KVM offers `target`.
/// A register the VM's record lacks was recorded under an older list and
/// isn't compared: Cloud Hypervisor's own check on the target, which sees
/// the VM's CPUID, decides it. One the target lacks counts as zero, as
/// KVM not reporting the leaf does. The bits Cloud Hypervisor sets itself
/// ([`VMM_SET`]) count as set on both.
pub fn fits(vm: &[CpuidValue], target: &[CpuidValue]) -> Result<(), Misfit> {
    let get = |of: &[CpuidValue], leaf, subleaf, reg| {
        of.iter()
            .find(|v| v.leaf == leaf && v.subleaf == subleaf && v.reg == reg)
            .map(|v| v.value)
    };
    for &(leaf, subleaf, reg, check) in CHECKED {
        let set = VMM_SET
            .iter()
            .find(|s| (s.0, s.1, s.2) == (leaf, subleaf, reg))
            .map_or(0, |s| s.3);
        let Some(v) = get(vm, leaf, subleaf, reg) else {
            continue;
        };
        let (v, t) = (v | set, get(target, leaf, subleaf, reg).unwrap_or(0) | set);
        if !check.holds(v, t) {
            return Err(Misfit {
                leaf,
                subleaf,
                reg,
                vm: v,
                target: t,
            });
        }
    }
    Ok(())
}

/// Ask KVM what it offers, and describe the host: what the boot step
/// writes. Needs read access to `/dev/kvm`.
#[cfg(target_arch = "x86_64")]
pub fn read_host(kvm: &Path) -> std::io::Result<KvmCpuidFile> {
    Ok(KvmCpuidFile {
        cpu: host_cpu(),
        entries: kvm_supported_cpuid(kvm)?,
        arm_el2: None,
        arm: None,
        // Only Pylon VMs' migration needs it: without it the rest stands.
        tsc_khz: kvm_tsc_khz(kvm)
            .inspect_err(|e| eprintln!("KVM's TSC rate: {e}"))
            .ok(),
    })
}

/// aarch64: no CPUID, but whether KVM offers a guest EL2 and the ID
/// registers a VM's vCPU gets (decision 24).
#[cfg(target_arch = "aarch64")]
pub fn read_host(kvm: &Path) -> std::io::Result<KvmCpuidFile> {
    let arm = crate::arm_id::read_kvm(kvm)?;
    Ok(KvmCpuidFile {
        cpu: arm_host_cpu(&std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default()),
        entries: Vec::new(),
        arm_el2: Some(arm.el2),
        arm: Some(arm),
        tsc_khz: None,
    })
}

/// An Arm host from `/proc/cpuinfo`'s first CPU: its implementer as the
/// vendor, its part as the model, its variant and revision as the stepping.
#[cfg(any(target_arch = "aarch64", test))]
fn arm_host_cpu(cpuinfo: &str) -> HostCpu {
    let field = |name: &str| {
        cpuinfo.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == name).then(|| v.trim().to_string())
        })
    };
    // Hex with `0x` (implementer, variant, part), else decimal.
    let num = |name: &str| {
        field(name)
            .and_then(|v| match v.strip_prefix("0x") {
                Some(h) => u32::from_str_radix(h, 16).ok(),
                None => v.parse().ok(),
            })
            .unwrap_or(0)
    };
    let vendor = match num("CPU implementer") {
        0x41 => "ARM".to_string(),
        0x4e => "NVIDIA".to_string(),
        0x51 => "Qualcomm".to_string(),
        0xc0 => "Ampere".to_string(),
        n => format!("implementer 0x{n:02x}"),
    };
    HostCpu {
        vendor,
        family: num("CPU architecture"),
        model: num("CPU part"),
        stepping: (num("CPU variant") << 4) | num("CPU revision"),
        model_name: field("model name").unwrap_or_default(),
        microcode: None,
        kernel: std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn read_host(_kvm: &Path) -> std::io::Result<KvmCpuidFile> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "glidex reads KVM's CPUID on x86_64 and ID registers on aarch64 only",
    ))
}

/// The TSC rate of a new vCPU of a throwaway VM: the host's, which is what
/// Pylon compares a restored vCPU's with. Opening `/dev/kvm` for writing
/// isn't needed: the ioctls check no mode.
#[cfg(target_arch = "x86_64")]
fn kvm_tsc_khz(kvm: &Path) -> std::io::Result<u32> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // `_IO(KVMIO, nr)`.
    const KVM_CREATE_VM: libc::c_ulong = 0xAE01;
    const KVM_CREATE_VCPU: libc::c_ulong = 0xAE41;
    const KVM_GET_TSC_KHZ: libc::c_ulong = 0xAEA3;
    let call = |fd: &dyn AsRawFd, nr: libc::c_ulong| {
        // SAFETY: each of these ioctls takes an integer, here 0 (the
        // default machine type, vCPU 0, no argument), and no pointer.
        let r = unsafe { libc::ioctl(fd.as_raw_fd(), nr, 0) };
        if r < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(r)
    };
    let dev = std::fs::File::open(kvm)?;
    // SAFETY: KVM returned each as a new descriptor that nothing else owns.
    let vm = unsafe { OwnedFd::from_raw_fd(call(&dev, KVM_CREATE_VM)?) };
    // SAFETY: as above.
    let vcpu = unsafe { OwnedFd::from_raw_fd(call(&vm, KVM_CREATE_VCPU)?) };
    match call(&vcpu, KVM_GET_TSC_KHZ)? {
        0 => Err(std::io::Error::other("KVM reports no rate")),
        khz => Ok(khz as u32),
    }
}

/// `KVM_GET_SUPPORTED_CPUID`: `_IOWR(KVMIO, 0x05, struct kvm_cpuid2)`.
#[cfg(target_arch = "x86_64")]
const KVM_GET_SUPPORTED_CPUID: libc::c_ulong = 0xC008_AE05;

#[cfg(target_arch = "x86_64")]
fn kvm_supported_cpuid(kvm: &Path) -> std::io::Result<Vec<CpuidEntry>> {
    use std::os::fd::AsRawFd;
    // struct kvm_cpuid2 { u32 nent; u32 padding; struct kvm_cpuid_entry2
    // entries[]; }, each entry { function, index, flags, eax, ebx, ecx,
    // edx, padding[3] }: ten u32s.
    // A few fields are the calling CPU's (its APIC id in leaf 0x1 EBX and
    // leaf 0xb EDX), so the file differs run to run; none is compared.
    const ENTRY_WORDS: usize = 10;
    let dev = std::fs::File::open(kvm)?;
    let mut nent = 128usize;
    loop {
        let mut buf = vec![0u32; 2 + nent * ENTRY_WORDS];
        buf[0] = nent as u32;
        // SAFETY: `buf` is a kvm_cpuid2 with room for `nent` entries, as
        // its first word says; KVM writes at most that many.
        let r = unsafe { libc::ioctl(dev.as_raw_fd(), KVM_GET_SUPPORTED_CPUID, buf.as_mut_ptr()) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::E2BIG) && nent < 4096 {
                nent *= 2;
                continue;
            }
            return Err(e);
        }
        let n = (buf[0] as usize).min(nent);
        return Ok(buf[2..2 + n * ENTRY_WORDS]
            .as_chunks::<ENTRY_WORDS>()
            .0
            .iter()
            .map(|w| CpuidEntry {
                function: w[0],
                index: w[1],
                eax: w[3],
                ebx: w[4],
                ecx: w[5],
                edx: w[6],
            })
            .collect());
    }
}

#[cfg(target_arch = "x86_64")]
fn host_cpu() -> HostCpu {
    use std::arch::x86_64::__cpuid;
    let (l0, l1) = (__cpuid(0), __cpuid(1));
    let vendor: Vec<u8> = [l0.ebx, l0.edx, l0.ecx]
        .iter()
        .flat_map(|r| r.to_le_bytes())
        .collect();
    let base_family = (l1.eax >> 8) & 0xf;
    let base_model = (l1.eax >> 4) & 0xf;
    let family = if base_family == 0xf {
        base_family + ((l1.eax >> 20) & 0xff)
    } else {
        base_family
    };
    let model = if base_family == 0x6 || base_family == 0xf {
        base_model | (((l1.eax >> 16) & 0xf) << 4)
    } else {
        base_model
    };
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let field = |name: &str| {
        cpuinfo.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == name).then(|| v.trim().to_string())
        })
    };
    HostCpu {
        vendor: String::from_utf8_lossy(&vendor).into_owned(),
        family,
        model,
        stepping: l1.eax & 0xf,
        model_name: field("model name").unwrap_or_default(),
        microcode: field("microcode"),
        kernel: std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(function: u32, index: u32, regs: [u32; 4]) -> CpuidEntry {
        CpuidEntry {
            function,
            index,
            eax: regs[0],
            ebx: regs[1],
            ecx: regs[2],
            edx: regs[3],
        }
    }

    /// The spike's two hosts (spec/32 §0 #7): the same CPU model on
    /// kernels 6.8 and 6.17, whose KVMs differ in leaf 0x7 EDX bit 26.
    fn hosts() -> (Vec<CpuidValue>, Vec<CpuidValue>) {
        let base = |edx7| {
            vec![
                entry(0x1, 0, [0x830f10, 0x800, 0xf6d8320b, 0x178bfbff]),
                entry(0x7, 0, [0x1, 0x219c07a9, 0x40069c, edx7]),
                entry(0x8000_0001, 0, [0x830f10, 0, 0x75c237ff, 0x2fd3fbff]),
            ]
        };
        (
            checked_values(&base(0xac00_0000)),
            checked_values(&base(0xa800_0000)),
        )
    }

    #[test]
    fn compatibility_is_one_way() {
        let (old_kernel, new_kernel) = hosts();
        let m = fits(&old_kernel, &new_kernel).unwrap_err();
        assert_eq!((m.leaf, m.subleaf, m.reg), (0x7, 0, Reg::Edx));
        assert_eq!(m.vm & !m.target, 1 << 26);
        assert!(m.to_string().contains("lacks bits 0x04000000"), "{m}");
        assert_eq!(fits(&new_kernel, &old_kernel), Ok(()));
        assert_eq!(fits(&old_kernel, &old_kernel), Ok(()));
    }

    /// #585: node-a (6.8) and node-b (6.17), both EPYC 7742. 6.8's KVM
    /// doesn't list HYPERVISOR or TSC_DEADLINE_TIMER in leaf 0x1 ECX, which
    /// Cloud Hypervisor gives every guest anyway.
    #[test]
    fn bits_the_vmm_sets_itself_are_not_compared() {
        let host = |ecx1, edx7| {
            checked_values(&[
                entry(0x1, 0, [0x830f10, 0x800, ecx1, 0x178bebff]),
                entry(0x7, 0, [0x1, 0x219c07a9, 0x40069c, edx7]),
            ])
        };
        let (k68, k617) = (
            host(0x76f8_3203, 0xac00_0000),
            host(0xf7f8_3203, 0xa800_0000),
        );
        // A VM booted on 6.17 fits 6.8: only VMM-set bits differ in leaf 0x1.
        assert_eq!(fits(&k617, &k68), Ok(()));
        // The other way the leaf 0x7 EDX difference is real and still refused.
        let m = fits(&k68, &k617).unwrap_err();
        assert_eq!((m.leaf, m.reg, m.vm & !m.target), (0x7, Reg::Edx, 1 << 26));
        // Any other missing leaf 0x1 ECX bit is still refused.
        let m = fits(&host(0xf7f8_3203 | 1 << 2, 0xa800_0000), &k68).unwrap_err();
        assert_eq!((m.leaf, m.reg, m.vm & !m.target), (0x1, Reg::Ecx, 1 << 2));
    }

    #[test]
    fn each_comparison_is_cloud_hypervisors() {
        let one = |leaf, subleaf, reg, value| {
            vec![CpuidValue {
                leaf,
                subleaf,
                reg,
                value,
            }]
        };
        // Leaf 0x7 EAX is the highest subleaf: a number, not bits.
        assert!(fits(&one(0x7, 0, Reg::Eax, 1), &one(0x7, 0, Reg::Eax, 2)).is_ok());
        assert!(fits(&one(0x7, 0, Reg::Eax, 2), &one(0x7, 0, Reg::Eax, 1)).is_err());
        // The KVM signature must be the same.
        let sig = |v| one(0x4000_0000, 0, Reg::Ebx, v);
        assert!(fits(&sig(0x4b4d564b), &sig(0x4b4d564b)).is_ok());
        assert!(fits(&sig(0x4b4d564b), &sig(0)).is_err());
        assert!(fits(&sig(0), &sig(0x4b4d564b)).is_err());
        // A register the target lacks counts as zero; one the VM's record
        // lacks (recorded under an older list) isn't compared.
        assert!(fits(&[], &[]).is_ok());
        assert!(fits(&one(0x7, 0, Reg::Ebx, 1), &[]).is_err());
        assert!(fits(&[], &one(0x7, 0, Reg::Ebx, 1)).is_ok());
        assert!(fits(&[], &one(0x8000_0021, 0, Reg::Eax, 1 << 6)).is_ok());
    }

    /// v55's AMD leaves (spec/32 §9).
    #[test]
    fn amd_leaves_are_compared_as_cloud_hypervisor_v55_does() {
        let one = |leaf, reg, value| {
            vec![CpuidValue {
                leaf,
                subleaf: 0,
                reg,
                value,
            }]
        };
        // 0x8000_0008 EBX: a subset, but for the obsolete LMSLE bit.
        let ebx = |v| one(0x8000_0008, Reg::Ebx, v);
        assert!(fits(&ebx(1 << 9), &ebx(0)).is_err());
        assert!(fits(&ebx(1 << 20), &ebx(0)).is_ok());
        // 0x8000_000a EDX (SVM, nested virtualization): a subset.
        let svm = |v| one(0x8000_000a, Reg::Edx, v);
        assert!(fits(&svm(0b11), &svm(0b01)).is_err());
        assert!(fits(&svm(0b01), &svm(0b11)).is_ok());
        // 0x8000_0021 EAX: bit 6 equal either way; defeature bit 1 not on
        // the target alone; bit 14 ignored; others a subset.
        let eax = |v| one(0x8000_0021, Reg::Eax, v);
        assert!(fits(&eax(1 << 6), &eax(0)).is_err());
        assert!(fits(&eax(0), &eax(1 << 6)).is_err());
        assert!(fits(&eax(0), &eax(1 << 1)).is_err());
        assert!(fits(&eax(1 << 1), &eax(0)).is_ok());
        assert!(fits(&eax(1 << 14), &eax(0)).is_ok());
        assert!(fits(&eax(1 << 0), &eax(0)).is_err());
        assert!(fits(&eax(0), &eax(1 << 0)).is_ok());
        // Cloud Hypervisor's own vectors: Zen 4 to Zen 5 fits, not back.
        let (zen4, zen5) = (eax(0x1802_0367), eax(0x5912_0367));
        assert!(fits(&zen4, &zen5).is_ok());
        assert!(fits(&zen5, &zen4).is_err());
    }

    #[test]
    fn checked_values_keep_the_list_and_count_missing_leaves_as_zero() {
        let v = checked_values(&[entry(0x7, 0, [0, 0, 0, 0xac00_0000])]);
        assert_eq!(v.len(), CHECKED.len());
        assert!(
            v.iter()
                .any(|c| c.leaf == 0x7 && c.reg == Reg::Edx && c.value == 0xac00_0000)
        );
        assert!(v.iter().filter(|c| c.leaf != 0x7).all(|c| c.value == 0));
    }

    #[test]
    fn the_file_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kvm-cpuid.json");
        let f = KvmCpuidFile {
            cpu: HostCpu {
                vendor: "AuthenticAMD".into(),
                family: 0x17,
                model: 0x31,
                stepping: 0,
                model_name: "AMD EPYC 7742 64-Core Processor".into(),
                microcode: Some("0x830107c".into()),
                kernel: "6.17.0-42-generic".into(),
            },
            entries: vec![entry(0x7, 0, [1, 2, 3, 4])],
            arm_el2: None,
            arm: None,
            tsc_khz: Some(2_245_781),
        };
        f.write(&path).unwrap();
        assert_eq!(KvmCpuidFile::read(&path).unwrap(), f);
        // A file from before the TSC rate still reads.
        let old = KvmCpuidFile {
            tsc_khz: None,
            ..f.clone()
        };
        old.write(&path).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("tsc_khz"));
        assert_eq!(KvmCpuidFile::read(&path).unwrap(), old);
        // An x86 file says nothing of EL2, and one written before
        // `arm_el2` existed still reads.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("arm_el2"), "{raw}");
        assert!(!raw.contains("\"arm\""), "{raw}");
        let arm = KvmCpuidFile {
            entries: Vec::new(),
            arm_el2: Some(false),
            arm: Some(crate::arm_id::ArmCpu {
                pmu: true,
                sve: true,
                sve_vqs: vec![1, 2, 4],
                regs: vec![crate::arm_id::ArmIdReg::new((3, 0, 0, 4, 0), 0x11, 0xf0)],
                ..Default::default()
            }),
            ..f
        };
        arm.write(&path).unwrap();
        assert_eq!(KvmCpuidFile::read(&path).unwrap(), arm);
    }

    #[test]
    fn an_arm_host_from_cpuinfo() {
        let cpuinfo = "processor\t: 0\nBogoMIPS\t: 2000.00\n\
            CPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x1\n\
            CPU part\t: 0xd87\nCPU revision\t: 12\n\nprocessor\t: 1\n\
            CPU implementer\t: 0x4e\n";
        let c = arm_host_cpu(cpuinfo);
        assert_eq!(c.vendor, "ARM");
        assert_eq!(c.family, 8);
        assert_eq!(c.model, 0xd87);
        assert_eq!(c.stepping, 0x1c);
        assert_eq!(c.microcode, None);
        assert_eq!(arm_host_cpu("").vendor, "implementer 0x00");
    }
}
