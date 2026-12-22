//! aarch64: the ID registers a VM's vCPU gets from KVM
//! (spec/32-live-migration.md decision 24).
//!
//! There is no CPUID on aarch64. What a guest may use is in its ID
//! registers, and KVM's limit for each is what a new vCPU reads (§0 #13).
//! The boot step (`glidex-vm-shim --kvm-cpuid`, as root) makes a
//! throwaway VM and vCPU with the features Cloud Hypervisor v55.0 gives
//! its vCPUs (§0 #12), and reads the registers KVM keeps per VM, their
//! writable masks and the SVE vector lengths into [`ArmCpu`].
//!
//! [`fits`] says whether a VM that booted with one node's record can run
//! where KVM gave another (decision 25): KVM's own rule for writing a
//! vCPU's ID registers, which is what Cloud Hypervisor does on a
//! migration's target, after the memory is sent.

use serde::{Deserialize, Serialize};
use std::path::Path;

mod ftr;

/// A field's type in the kernel's `cpufeature.c`: which values are safe
/// against KVM's limit (spec/32 §0 #13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FtrKind {
    Exact,
    LowerSafe,
    HigherSafe,
    HigherOrZeroSafe,
}

/// One field of an ID register, as the kernel describes it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ftr {
    pub shift: u8,
    pub width: u8,
    pub signed: bool,
    pub kind: FtrKind,
    pub safe: i64,
}

/// An ID register KVM keeps per VM: its name, encoding (op0, op1, CRn,
/// CRm, op2) and fields, `None` where the kernel has no table for it.
#[derive(Debug)]
pub(crate) struct IdReg {
    pub name: &'static str,
    pub enc: Enc,
    pub fields: Option<&'static [Ftr]>,
}

/// A system register's (op0, op1, CRn, CRm, op2).
pub(crate) type Enc = (u8, u8, u8, u8, u8);

/// The implementation registers: KVM takes only the host's own values
/// unless the VMM asks otherwise, which Cloud Hypervisor doesn't.
pub(crate) const IMPLEMENTATION: &[(&str, Enc)] = &[
    ("MIDR_EL1", (3, 0, 0, 0, 0)),
    ("REVIDR_EL1", (3, 0, 0, 0, 6)),
    ("AIDR_EL1", (3, 1, 0, 0, 7)),
];

#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
const CTR_EL0: Enc = (3, 3, 0, 0, 1);

#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
/// Whether KVM keeps `enc` per VM (`is_vm_ftr_id_reg` in Linux v7.0):
/// the feature ID range, CTR_EL0 and the implementation registers. Not
/// MPIDR_EL1, which is each vCPU's own.
pub(crate) fn kept_per_vm(enc: Enc) -> bool {
    let (op0, op1, crn, crm, _) = enc;
    (op0 == 3 && op1 == 0 && crn == 0 && (1..8).contains(&crm))
        || enc == CTR_EL0
        || IMPLEMENTATION.iter().any(|(_, e)| *e == enc)
}

/// Arm's generic name of a system register, `S3_0_C0_C4_0`.
pub(crate) fn generic_name(enc: Enc) -> String {
    let (op0, op1, crn, crm, op2) = enc;
    format!("S{op0}_{op1}_C{crn}_C{crm}_{op2}")
}

pub(crate) fn parse_generic_name(s: &str) -> Option<Enc> {
    let mut p = s.strip_prefix('S')?.split('_');
    let mut next = |c: Option<char>| -> Option<u8> {
        let v = p.next()?;
        let v = match c {
            Some(c) => v.strip_prefix(c)?,
            None => v,
        };
        v.parse().ok()
    };
    let enc = (
        next(None)?,
        next(None)?,
        next(Some('C'))?,
        next(Some('C'))?,
        next(None)?,
    );
    p.next().is_none().then_some(enc)
}

/// The register's name where the kernel has one.
pub(crate) fn name_of(enc: Enc) -> Option<&'static str> {
    IMPLEMENTATION
        .iter()
        .find(|(_, e)| *e == enc)
        .map(|(n, _)| *n)
        .or_else(|| ftr::REGS.iter().find(|r| r.enc == enc).map(|r| r.name))
}

/// What an aarch64 node's KVM gives a VM's vCPU (decision 24).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmCpu {
    /// Whether the vCPU was made with EL2, as glidex runs VMs where KVM
    /// offers it (decision 23).
    pub el2: bool,
    /// With PMUv3 (`KVM_CAP_ARM_PMU_V3`).
    pub pmu: bool,
    /// With SVE (the host's and KVM's).
    pub sve: bool,
    /// The SVE vector lengths, in 128-bit quadwords.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sve_vqs: Vec<u32>,
    /// The registers KVM keeps per VM, in encoding order.
    pub regs: Vec<ArmIdReg>,
    /// The host's kinds of core, each once, in order (decision 27): what
    /// a guest reads in MIDR and REVIDR where the VMM leaves them to the
    /// host. Empty in a record from before glidex read them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cores: Vec<ArmCore>,
}

/// A kind of core: its MIDR_EL1 and REVIDR_EL1, from sysfs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ArmCore {
    #[serde(with = "hex64")]
    pub midr: u64,
    #[serde(with = "hex64")]
    pub revidr: u64,
}

/// The kinds of core under `cpus` (`/sys/devices/system/cpu`): each
/// `cpuN/regs/identification/{midr_el1,revidr_el1}`, each kind once, in
/// order. A CPU whose files can't be read is left out.
pub fn host_cores(cpus: &Path) -> Vec<ArmCore> {
    let read = |p: std::path::PathBuf| {
        let s = std::fs::read_to_string(p).ok()?;
        u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
    };
    let mut cores: Vec<ArmCore> = std::fs::read_dir(cpus)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.strip_prefix("cpu")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|e| {
            let id = e.path().join("regs/identification");
            Some(ArmCore {
                midr: read(id.join("midr_el1"))?,
                revidr: read(id.join("revidr_el1"))?,
            })
        })
        .collect();
    cores.sort();
    cores.dedup();
    cores
}

/// One ID register as a new vCPU reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmIdReg {
    /// Arm's generic name, `S3_0_C0_C4_0`.
    pub id: String,
    /// The kernel's name, `ID_AA64PFR0_EL1`, where it has one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Hex strings: 64-bit values don't survive JSON numbers in a browser.
    #[serde(with = "hex64")]
    pub value: u64,
    /// The bits KVM lets a VMM change (`KVM_ARM_GET_REG_WRITABLE_MASKS`);
    /// zero where the kernel can't say.
    #[serde(with = "hex64", default)]
    pub writable: u64,
}

impl ArmIdReg {
    #[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
    pub(crate) fn new(enc: Enc, value: u64, writable: u64) -> ArmIdReg {
        ArmIdReg {
            id: generic_name(enc),
            name: name_of(enc).unwrap_or_default().to_string(),
            value,
            writable,
        }
    }
}

impl ArmCpu {
    /// MIDR_EL1's implementer, part and revision, for people.
    pub fn midr(&self) -> Option<u64> {
        let id = generic_name(IMPLEMENTATION[0].1);
        self.regs.iter().find(|r| r.id == id).map(|r| r.value)
    }
}

/// Why a VM's vCPU doesn't fit a node (decision 25).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArmMisfit {
    #[error("the VM's vCPU has {0}, which the node's KVM doesn't give")]
    Feature(&'static str),
    #[error("the VM's vCPU has SVE vector lengths {vm:?}, the node's {node:?}")]
    SveLengths { vm: Vec<u32>, node: Vec<u32> },
    #[error("the node's KVM has no {0}")]
    Missing(String),
    #[error("{name}: the VM has {vm:#x}, the node {node:#x} (another CPU part or revision)")]
    Implementation { name: String, vm: u64, node: u64 },
    #[error(
        "the VM booted on cores with MIDR {:#x} and REVIDR {:#x}, which the node doesn't have",
        .0.midr,
        .0.revidr
    )]
    Core(ArmCore),
    #[error("the VM's boot recorded no kinds of core; restart it once")]
    NoBootCores,
    #[error("{name} bits {hi}:{lo}: the VM has {vm}, the node offers {node}")]
    Field {
        name: String,
        hi: u8,
        lo: u8,
        vm: i64,
        node: i64,
    },
    #[error("{name}: KVM takes no value with {why}")]
    Invalid { name: String, why: &'static str },
    #[error(
        "{name}: the VM has {vm:#018x}, the node {node:#018x}, differing in bits KVM doesn't let a VMM change ({bits:#x})"
    )]
    Fixed {
        name: String,
        vm: u64,
        node: u64,
        bits: u64,
    },
}

/// Whether a VM whose vCPU got `vm` can run where KVM gives `node`, by
/// KVM's rule for writing ID registers (spec/32 §0 #13, decision 25):
/// the features the vCPU was made with, its SVE vector lengths, then
/// each register. KVM on the node stays the last word.
pub fn fits(vm: &ArmCpu, node: &ArmCpu) -> Result<(), ArmMisfit> {
    fits_with(vm, node, false)
}

/// `fits`, for a node whose VMM leaves MIDR, REVIDR and AIDR to the host
/// when `skip_implementation` (decision 27): those three aren't compared,
/// and the node must have every kind of core the VM's boot node had, since
/// the guest then reads the cores it runs on. AIDR isn't compared: the
/// kernel reads no feature from it.
pub fn fits_with(vm: &ArmCpu, node: &ArmCpu, skip_implementation: bool) -> Result<(), ArmMisfit> {
    if skip_implementation {
        if vm.cores.is_empty() {
            return Err(ArmMisfit::NoBootCores);
        }
        if node.cores.is_empty() {
            return Err(ArmMisfit::Missing("kinds of core".into()));
        }
        if let Some(c) = vm.cores.iter().find(|c| !node.cores.contains(c)) {
            return Err(ArmMisfit::Core(*c));
        }
    }
    // Cloud Hypervisor makes the target's vCPU with the VM's own nested
    // setting, and with PMU and SVE where that host has them; it restores
    // PMU registers only a vCPU with a PMU has, and a vCPU with SVE
    // refuses the plain FP registers a VM without it brings.
    if vm.el2 && !node.el2 {
        return Err(ArmMisfit::Feature("EL2 (nested virtualization)"));
    }
    if vm.pmu && !node.pmu {
        return Err(ArmMisfit::Feature("a PMU"));
    }
    if vm.sve != node.sve || !vm.sve_vqs.iter().all(|q| node.sve_vqs.contains(q)) {
        if vm.sve && !node.sve {
            return Err(ArmMisfit::Feature("SVE"));
        }
        return Err(ArmMisfit::SveLengths {
            vm: vm.sve_vqs.clone(),
            node: node.sve_vqs.clone(),
        });
    }
    for r in &vm.regs {
        let enc = parse_generic_name(&r.id);
        let name = match (r.name.as_str(), enc.and_then(name_of)) {
            ("", Some(n)) => n.to_string(),
            ("", None) => r.id.clone(),
            (n, _) => n.to_string(),
        };
        let Some(t) = node.regs.iter().find(|t| t.id == r.id) else {
            return Err(ArmMisfit::Missing(name));
        };
        if IMPLEMENTATION.iter().any(|(_, e)| Some(*e) == enc) {
            if !skip_implementation && r.value != t.value {
                return Err(ArmMisfit::Implementation {
                    name,
                    vm: r.value,
                    node: t.value,
                });
            }
            continue;
        }
        let fields = enc
            .and_then(|e| ftr::REGS.iter().find(|x| x.enc == e))
            .and_then(|x| x.fields)
            .unwrap_or(&[]);
        if let Some(why) = enc.and_then(|e| refused_outright(e, r.value, vm.el2)) {
            return Err(ArmMisfit::Invalid { name, why });
        }
        check_features(enc, fields, r.value, t.value, t.writable).map_err(|e| e.named(name))?;
    }
    Ok(())
}

/// A misfit before it has the register's name.
enum Unnamed {
    Field { hi: u8, lo: u8, vm: i64, node: i64 },
    Fixed { bits: u64, vm: u64, node: u64 },
}

impl Unnamed {
    fn named(self, name: String) -> ArmMisfit {
        match self {
            Unnamed::Field { hi, lo, vm, node } => ArmMisfit::Field {
                name,
                hi,
                lo,
                vm,
                node,
            },
            Unnamed::Fixed { bits, vm, node } => ArmMisfit::Fixed {
                name,
                vm,
                node,
                bits,
            },
        }
    }
}

/// A field's value, sign-extended where the field is signed
/// (`arm64_ftr_value`).
fn field_value(f: &Ftr, reg: u64) -> i64 {
    let v = (reg >> f.shift) & field_bits(f);
    if f.signed && f.width < 64 && v >> (f.width - 1) & 1 == 1 {
        v as i64 - (1i64 << f.width)
    } else {
        v as i64
    }
}

fn field_bits(f: &Ftr) -> u64 {
    if f.width >= 64 {
        u64::MAX
    } else {
        (1u64 << f.width) - 1
    }
}

/// `kvm_arm64_ftr_safe_value`, then `arm64_ftr_safe_value` (Linux v7.0):
/// KVM counts three fields as lower-safe that the host's table doesn't.
fn safe_value(enc: Option<Enc>, f: &Ftr, new: i64, cur: i64) -> i64 {
    const ID_AA64DFR0_EL1: Enc = (3, 0, 0, 5, 0);
    const ID_DFR0_EL1: Enc = (3, 0, 0, 1, 2);
    let kind = match (enc, f.shift) {
        // PMUVer and DebugVer; PerfMon.
        (Some(ID_AA64DFR0_EL1), 8 | 0) | (Some(ID_DFR0_EL1), 24) => FtrKind::LowerSafe,
        _ => f.kind,
    };
    match kind {
        FtrKind::Exact => f.safe,
        FtrKind::LowerSafe => new.min(cur),
        FtrKind::HigherOrZeroSafe if new == 0 || cur == 0 => 0,
        FtrKind::HigherOrZeroSafe | FtrKind::HigherSafe => new.max(cur),
    }
}

/// The values Linux v7.0's per-register setters refuse whatever the node
/// offers (`set_id_aa64pfr0_el1`, `set_id_aa64dfr0_el1`, `set_ctr_el0`).
/// KVM never gives a vCPU these, so a real VM's record doesn't have them;
/// they are here so the port refuses what the kernel does. Not ported:
/// `set_id_dfr0_el1`'s, as a host without 32-bit EL0 ignores writes to
/// AArch32 registers before they run, and what the setters accept and
/// then ignore (MPAM, MTE_frac, NV, DoubleLock): the fit is stricter
/// there.
fn refused_outright(enc: Enc, val: u64, el2: bool) -> Option<&'static str> {
    let field = |shift: u32| val >> shift & 0xf;
    match enc {
        // ID_AA64PFR0_EL1: EL0, EL1, and EL2 with nested virtualization.
        (3, 0, 0, 4, 0) if field(0) == 0 || field(4) == 0 => Some("AArch64 off at EL0 or EL1"),
        (3, 0, 0, 4, 0) if el2 && field(8) == 0 => Some("AArch64 off at EL2"),
        // ID_AA64DFR0_EL1 DebugVer below Armv8 debug.
        (3, 0, 0, 5, 0) if field(0) < 6 => Some("DebugVer below 6"),
        // CTR_EL0 L1Ip: the two reserved policies.
        (3, 3, 0, 0, 1) if val >> 14 & 3 < 2 => Some("a reserved L1Ip"),
        _ => None,
    }
}

/// `arm64_check_features` (Linux v7.0) for one register: each field
/// wholly inside `writable` must be safe against `limit`, the node's value
/// for it; every other bit must equal the limit's.
fn check_features(
    enc: Option<Enc>,
    fields: &[Ftr],
    val: u64,
    limit: u64,
    writable: u64,
) -> Result<(), Unnamed> {
    let mut mask = 0u64;
    for f in fields {
        let fmask = field_bits(f) << f.shift;
        if fmask & writable != fmask {
            continue;
        }
        mask |= fmask;
        let (v, l) = (field_value(f, val), field_value(f, limit));
        let safe = if v == l { v } else { safe_value(enc, f, v, l) };
        if safe != v {
            return Err(Unnamed::Field {
                hi: f.shift + f.width - 1,
                lo: f.shift,
                vm: v,
                node: l,
            });
        }
    }
    let bits = (val ^ limit) & !mask;
    if bits != 0 {
        return Err(Unnamed::Fixed {
            bits,
            vm: val,
            node: limit,
        });
    }
    Ok(())
}

mod hex64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{v:#018x}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        let s = String::deserialize(d)?;
        u64::from_str_radix(s.trim_start_matches("0x"), 16).map_err(serde::de::Error::custom)
    }
}

#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
/// The quadword lengths set in KVM's SVE vector-length bitmap
/// (`KVM_REG_ARM64_SVE_VLS`: bit `vq - 1`).
pub(crate) fn vqs_of(bitmap: &[u64; 8]) -> Vec<u32> {
    (1..=512u32)
        .filter(|vq| bitmap[((vq - 1) / 64) as usize] >> ((vq - 1) % 64) & 1 == 1)
        .collect()
}

#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
/// A KVM register id's system-register encoding
/// (`KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM64_SYSREG`).
pub(crate) fn sysreg_of(id: u64) -> Option<Enc> {
    const SYSREG: u64 = 0x6030_0000_0013_0000;
    (id & !0xffff == SYSREG).then(|| {
        let x = id & 0xffff;
        (
            (x >> 14 & 3) as u8,
            (x >> 11 & 7) as u8,
            (x >> 7 & 0xf) as u8,
            (x >> 3 & 0xf) as u8,
            (x & 7) as u8,
        )
    })
}

#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
/// The index of `enc` in `KVM_ARM_GET_REG_WRITABLE_MASKS`'s array
/// (`KVM_ARM_FEATURE_ID_RANGE_IDX`).
pub(crate) fn mask_index(enc: Enc) -> usize {
    let (_, op1, _, crm, op2) = enc;
    let op1 = (op1 & 3) as usize;
    let op1 = op1 - usize::from(op1 == 3);
    op1 << 6 | ((crm & 7) as usize) << 3 | op2 as usize
}

#[cfg(target_arch = "aarch64")]
pub(crate) use kvm::read_kvm;

#[cfg(target_arch = "aarch64")]
mod kvm {
    use super::*;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::Path;

    // KVMIO is 0xAE; _IOC(dir, 0xAE, nr, size) = dir << 30 | size << 16 | 0xAE00 | nr.
    const KVM_CHECK_EXTENSION: libc::c_ulong = 0xAE03;
    const KVM_CREATE_VM: libc::c_ulong = 0xAE01;
    const KVM_CREATE_VCPU: libc::c_ulong = 0xAE41;
    /// `_IOW(KVMIO, 0xab, struct kvm_one_reg)`.
    const KVM_GET_ONE_REG: libc::c_ulong = 0x4010_AEAB;
    /// `_IOW(KVMIO, 0xae, struct kvm_vcpu_init)`.
    const KVM_ARM_VCPU_INIT: libc::c_ulong = 0x4020_AEAE;
    /// `_IOR(KVMIO, 0xaf, struct kvm_vcpu_init)`.
    const KVM_ARM_PREFERRED_TARGET: libc::c_ulong = 0x8020_AEAF;
    /// `_IOWR(KVMIO, 0xb0, struct kvm_reg_list)`.
    const KVM_GET_REG_LIST: libc::c_ulong = 0xC008_AEB0;
    /// `_IOR(KVMIO, 0xb6, struct reg_mask_range)`.
    const KVM_ARM_GET_REG_WRITABLE_MASKS: libc::c_ulong = 0x8040_AEB6;
    /// `_IOW(KVMIO, 0xc2, int)`.
    const KVM_ARM_VCPU_FINALIZE: libc::c_ulong = 0x4004_AEC2;

    const KVM_CAP_ARM_PMU_V3: libc::c_ulong = 126;
    const KVM_CAP_ARM_SVE: libc::c_ulong = 170;
    const KVM_CAP_ARM_SUPPORTED_REG_MASK_RANGES: libc::c_ulong = 230;
    const KVM_CAP_ARM_EL2: libc::c_ulong = 240;

    const KVM_ARM_VCPU_PSCI_0_2: u32 = 2;
    const KVM_ARM_VCPU_PMU_V3: u32 = 3;
    const KVM_ARM_VCPU_SVE: u32 = 4;
    const KVM_ARM_VCPU_HAS_EL2: u32 = 7;
    /// `KVM_REG_ARM64 | KVM_REG_SIZE_U512 | KVM_REG_ARM64_SVE | 0xffff`.
    const KVM_REG_ARM64_SVE_VLS: u64 = 0x6060_0000_0015_FFFF;
    /// `KVM_ARM_FEATURE_ID_RANGE_SIZE`.
    const MASKS: usize = 3 * 8 * 8;

    fn check(r: libc::c_int) -> io::Result<libc::c_int> {
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(r)
        }
    }

    fn owned(r: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: a non-negative return of KVM_CREATE_VM or
        // KVM_CREATE_VCPU is a new file descriptor this process owns.
        check(r).map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn get_one_reg(vcpu: &OwnedFd, id: u64, out: *mut u8) -> io::Result<()> {
        let reg = [id, out as u64];
        // SAFETY: struct kvm_one_reg { u64 id; u64 addr; }; KVM writes the
        // register's size, which the id gives, at `addr`; every caller
        // passes room for it.
        check(unsafe { libc::ioctl(vcpu.as_raw_fd(), KVM_GET_ONE_REG, reg.as_ptr()) })?;
        Ok(())
    }

    fn reg_list(vcpu: &OwnedFd) -> io::Result<Vec<u64>> {
        let mut n = 512usize;
        loop {
            // struct kvm_reg_list { u64 n; u64 reg[]; }
            let mut buf = vec![0u64; 1 + n];
            buf[0] = n as u64;
            // SAFETY: `buf` holds `n` ids after the count, as its first
            // word says; KVM writes at most that many.
            let r = unsafe { libc::ioctl(vcpu.as_raw_fd(), KVM_GET_REG_LIST, buf.as_mut_ptr()) };
            if r < 0 {
                let e = io::Error::last_os_error();
                // E2BIG: KVM wrote the count it needs.
                if e.raw_os_error() == Some(libc::E2BIG) && (buf[0] as usize) > n && n < 1 << 16 {
                    n = buf[0] as usize;
                    continue;
                }
                return Err(e);
            }
            let k = (buf[0] as usize).min(n);
            buf.truncate(1 + k);
            buf.remove(0);
            return Ok(buf);
        }
    }

    /// A throwaway VM with one vCPU made as Cloud Hypervisor v55.0 makes
    /// its vCPUs (spec/32 §0 #12), finalized, before it ever runs.
    pub(super) struct Scratch {
        _dev: std::fs::File,
        pub vm: OwnedFd,
        pub vcpu: OwnedFd,
        pub el2: bool,
        pub pmu: bool,
        pub sve: bool,
        pub masks_known: bool,
        pub sve_vqs: Vec<u32>,
    }

    pub(super) fn scratch(kvm: &Path) -> io::Result<Scratch> {
        let dev = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(kvm)?;
        // SAFETY: KVM_CHECK_EXTENSION takes the capability by value and
        // writes nothing.
        let cap =
            |c: libc::c_ulong| unsafe { libc::ioctl(dev.as_raw_fd(), KVM_CHECK_EXTENSION, c) } > 0;
        let el2 = cap(KVM_CAP_ARM_EL2);
        let pmu = cap(KVM_CAP_ARM_PMU_V3);
        let sve = cap(KVM_CAP_ARM_SVE) && std::arch::is_aarch64_feature_detected!("sve");
        let masks_known = cap(KVM_CAP_ARM_SUPPORTED_REG_MASK_RANGES);

        // SAFETY: KVM_CREATE_VM takes the machine type by value (0: the
        // default IPA size); KVM_CREATE_VCPU takes the vCPU's index.
        let vm = owned(unsafe { libc::ioctl(dev.as_raw_fd(), KVM_CREATE_VM, 0 as libc::c_ulong) })?;
        let vcpu =
            owned(unsafe { libc::ioctl(vm.as_raw_fd(), KVM_CREATE_VCPU, 0 as libc::c_ulong) })?;

        // struct kvm_vcpu_init { u32 target; u32 features[7]; }
        let mut init = [0u32; 8];
        // SAFETY: KVM writes one kvm_vcpu_init into `init`.
        check(unsafe { libc::ioctl(vm.as_raw_fd(), KVM_ARM_PREFERRED_TARGET, init.as_mut_ptr()) })?;
        init[1] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
        if pmu {
            init[1] |= 1 << KVM_ARM_VCPU_PMU_V3;
        }
        if sve {
            init[1] |= 1 << KVM_ARM_VCPU_SVE;
        }
        if el2 {
            init[1] |= 1 << KVM_ARM_VCPU_HAS_EL2;
        }
        // SAFETY: KVM reads one kvm_vcpu_init from `init`.
        check(unsafe { libc::ioctl(vcpu.as_raw_fd(), KVM_ARM_VCPU_INIT, init.as_ptr()) })?;

        let sve_vqs = if sve {
            let mut vls = [0u64; 8];
            get_one_reg(&vcpu, KVM_REG_ARM64_SVE_VLS, vls.as_mut_ptr().cast())?;
            let what: libc::c_int = KVM_ARM_VCPU_SVE as libc::c_int;
            // SAFETY: KVM reads one int, the feature to finalize.
            check(unsafe { libc::ioctl(vcpu.as_raw_fd(), KVM_ARM_VCPU_FINALIZE, &what) })?;
            vqs_of(&vls)
        } else {
            Vec::new()
        };
        Ok(Scratch {
            _dev: dev,
            vm,
            vcpu,
            el2,
            pmu,
            sve,
            masks_known,
            sve_vqs,
        })
    }

    /// Ask KVM what a VM's vCPU gets here, with Cloud Hypervisor v55.0's
    /// features (spec/32 §0 #12). Needs read and write access to
    /// `/dev/kvm`.
    pub(crate) fn read_kvm(kvm: &Path) -> io::Result<ArmCpu> {
        let Scratch {
            vm,
            vcpu,
            el2,
            pmu,
            sve,
            masks_known,
            sve_vqs,
            ..
        } = scratch(kvm)?;

        let mut masks = vec![0u64; MASKS];
        if masks_known {
            // struct reg_mask_range { u64 addr; u32 range; u32 reserved[13]; }
            let mut range = [0u64; 8];
            range[0] = masks.as_mut_ptr() as u64;
            // SAFETY: `range` is a reg_mask_range for the feature ID range
            // (0) with the reserved words zero; KVM writes MASKS u64s at
            // `addr`, which `masks` holds.
            check(unsafe {
                libc::ioctl(
                    vm.as_raw_fd(),
                    KVM_ARM_GET_REG_WRITABLE_MASKS,
                    range.as_mut_ptr(),
                )
            })?;
        }

        let mut regs = Vec::new();
        for id in reg_list(&vcpu)? {
            let Some(enc) = sysreg_of(id).filter(|e| kept_per_vm(*e)) else {
                continue;
            };
            let mut v = 0u64;
            get_one_reg(&vcpu, id, (&mut v as *mut u64).cast())?;
            regs.push(ArmIdReg::new(enc, v, masks[mask_index(enc)]));
        }
        regs.sort_by_key(|r| parse_generic_name(&r.id));
        Ok(ArmCpu {
            el2,
            pmu,
            sve,
            sve_vqs,
            regs,
            cores: super::host_cores(Path::new("/sys/devices/system/cpu")),
        })
    }

    /// The port of `arm64_check_features` against the kernel it ports:
    /// each writable field of each register one below and one above this
    /// host's value, and one fixed bit flipped, written to a fresh vCPU.
    /// `cargo test -p glidex-hv-client --lib -- --ignored
    /// check_features_agrees_with_kvm --nocapture` on an aarch64 host,
    /// with read and write access to `/dev/kvm`.
    #[cfg(test)]
    mod against_kvm {
        use super::*;

        /// `_IOW(KVMIO, 0xac, struct kvm_one_reg)`.
        const KVM_SET_ONE_REG: libc::c_ulong = 0x4010_AEAC;

        fn kvm_takes(id: u64, value: u64) -> bool {
            let s = scratch(Path::new("/dev/kvm")).unwrap();
            let reg = [id, &value as *const u64 as u64];
            // SAFETY: struct kvm_one_reg { u64 id; u64 addr; }; KVM reads
            // the 8 bytes at `addr`.
            unsafe { libc::ioctl(s.vcpu.as_raw_fd(), KVM_SET_ONE_REG, reg.as_ptr()) == 0 }
        }

        fn kvm_id(enc: Enc) -> u64 {
            let (op0, op1, crn, crm, op2) = enc;
            0x6030_0000_0013_0000
                | (op0 as u64) << 14
                | (op1 as u64) << 11
                | (crn as u64) << 7
                | (crm as u64) << 3
                | op2 as u64
        }

        #[test]
        #[ignore]
        fn check_features_agrees_with_kvm() {
            let here = read_kvm(Path::new("/dev/kvm")).unwrap();
            let (mut tried, mut stricter, mut wrong) = (0, 0, Vec::new());
            for r in &here.regs {
                let enc = parse_generic_name(&r.id).unwrap();
                if IMPLEMENTATION.iter().any(|(_, e)| *e == enc) {
                    continue;
                }
                let fields = ftr::REGS
                    .iter()
                    .find(|x| x.enc == enc)
                    .and_then(|x| x.fields)
                    .unwrap_or(&[]);
                let mut values = Vec::new();
                for f in fields {
                    let bits = field_bits(f);
                    let cur = r.value >> f.shift & bits;
                    for v in [cur.wrapping_sub(1), cur + 1] {
                        if v <= bits {
                            values.push(r.value & !(bits << f.shift) | v << f.shift);
                        }
                    }
                }
                // A bit outside every writable field.
                if let Some(b) = (0..64).find(|b| r.writable >> b & 1 == 0) {
                    values.push(r.value ^ 1 << b);
                }
                for v in values {
                    tried += 1;
                    let ours = refused_outright(enc, v, here.el2).is_none()
                        && check_features(Some(enc), fields, v, r.value, r.writable).is_ok();
                    let kvm = kvm_takes(kvm_id(enc), v);
                    let line = format!("{} {v:#018x} (from {:#018x})", r.name, r.value);
                    if ours && !kvm {
                        wrong.push(format!("{line}: KVM refuses what the fit takes"));
                    } else if !ours && kvm {
                        // Stricter than KVM, only where it's known to be:
                        // AArch32 registers (CRm 1 to 3), whose writes a
                        // host without 32-bit EL0 ignores, and the fields
                        // KVM takes and ignores.
                        let (_, _, _, crm, _) = enc;
                        let ignored: u64 = match r.name.as_str() {
                            "ID_AA64PFR0_EL1" => 0xf << 40,
                            "ID_AA64PFR1_EL1" => 0xf << 16 | 0xf << 40,
                            "ID_AA64MMFR2_EL1" => 0xf << 24,
                            "ID_AA64DFR0_EL1" => 0xf << 36,
                            _ => 0,
                        };
                        if (1..=3).contains(&crm) || (v ^ r.value) & !ignored == 0 {
                            stricter += 1;
                        } else {
                            wrong.push(format!("{line}: the fit refuses what KVM takes"));
                        }
                    }
                }
            }
            println!("{tried} values tried, {stricter} refused where KVM takes and ignores them");
            assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_encodings() {
        let enc = (3, 0, 0, 4, 0);
        assert_eq!(generic_name(enc), "S3_0_C0_C4_0");
        assert_eq!(parse_generic_name("S3_0_C0_C4_0"), Some(enc));
        assert_eq!(parse_generic_name("S3_0_C0_C4"), None);
        assert_eq!(parse_generic_name("S3_0_C0_C4_0_1"), None);
        assert_eq!(name_of(enc), Some("ID_AA64PFR0_EL1"));
        assert_eq!(name_of((3, 0, 0, 0, 0)), Some("MIDR_EL1"));
        assert_eq!(name_of((3, 3, 0, 0, 1)), Some("CTR_EL0"));
    }

    #[test]
    fn which_registers_kvm_keeps_per_vm() {
        assert!(kept_per_vm((3, 0, 0, 4, 0)));
        assert!(kept_per_vm((3, 0, 0, 7, 7)));
        assert!(kept_per_vm((3, 3, 0, 0, 1)));
        assert!(kept_per_vm((3, 1, 0, 0, 7)));
        // MPIDR_EL1 is each vCPU's; CLIDR_EL1 isn't an ID register here.
        assert!(!kept_per_vm((3, 0, 0, 0, 5)));
        assert!(!kept_per_vm((3, 1, 0, 0, 1)));
        assert!(!kept_per_vm((3, 0, 1, 0, 0)));
    }

    #[test]
    fn kvm_register_ids_and_mask_indexes() {
        // ID_AA64PFR0_EL1: op0 3 << 14 | CRm 4 << 3.
        assert_eq!(sysreg_of(0x6030_0000_0013_C020), Some((3, 0, 0, 4, 0)));
        // CTR_EL0.
        assert_eq!(sysreg_of(0x6030_0000_0013_D801), Some((3, 3, 0, 0, 1)));
        // A core register isn't a system register.
        assert_eq!(sysreg_of(0x6030_0000_0010_0000), None);
        assert_eq!(mask_index((3, 0, 0, 4, 0)), 32);
        assert_eq!(mask_index((3, 1, 0, 0, 7)), 71);
        assert_eq!(mask_index((3, 3, 0, 0, 1)), 129);
    }

    #[test]
    fn sve_lengths_from_the_bitmap() {
        let mut b = [0u64; 8];
        b[0] = 0b1011;
        b[1] = 1;
        assert_eq!(vqs_of(&b), [1, 2, 4, 65]);
    }

    /// Reads this host's KVM: `cargo test -p glidex-hv-client --lib --
    /// --ignored this_hosts_kvm --nocapture` on an aarch64 host, with
    /// read and write access to `/dev/kvm`.
    #[cfg(target_arch = "aarch64")]
    #[test]
    #[ignore]
    fn this_hosts_kvm() {
        let a = read_kvm(std::path::Path::new("/dev/kvm")).unwrap();
        println!("{}", serde_json::to_string_pretty(&a).unwrap());
        let has = |name: &str| a.regs.iter().any(|r| r.name == name);
        for name in [
            "MIDR_EL1",
            "REVIDR_EL1",
            "AIDR_EL1",
            "CTR_EL0",
            "ID_AA64PFR0_EL1",
            "ID_AA64ISAR0_EL1",
        ] {
            assert!(has(name), "{name} missing");
        }
        assert!(a.midr().is_some_and(|m| m != 0));
        // ID_AA64PFR0_EL1: KVM lets a VMM lower some of its fields.
        let pfr0 = a.regs.iter().find(|r| r.name == "ID_AA64PFR0_EL1").unwrap();
        assert_ne!(pfr0.writable, 0);
        assert_eq!(a.sve, !a.sve_vqs.is_empty());
    }

    /// The aarch64 host's record (2026-12-15), cut to what the tests need.
    fn spark() -> ArmCpu {
        let reg = |enc, value, writable| ArmIdReg::new(enc, value, writable);
        ArmCpu {
            el2: false,
            pmu: true,
            sve: true,
            sve_vqs: vec![1],
            regs: vec![
                reg((3, 0, 0, 0, 0), 0x410f_d871, 0xffff_ffff),
                reg(
                    (3, 0, 0, 4, 0),
                    0x1101_0011_2111_1111,
                    0xffff_00f0_ff00_ffff,
                ),
                reg(
                    (3, 0, 0, 5, 0),
                    0x0000_00f0_1030_5609,
                    0x0000_00f0_00f0_0f0f,
                ),
                reg(
                    (3, 0, 0, 6, 0),
                    0x0221_1111_1021_2120,
                    0xffff_ffff_f0ff_fff0,
                ),
            ],
            // Its two kinds of core: KVM took MIDR from the second.
            cores: vec![core(0x410f_d851, 0), core(0x410f_d871, 1)],
        }
    }

    fn core(midr: u64, revidr: u64) -> ArmCore {
        ArmCore { midr, revidr }
    }

    fn with(mut a: ArmCpu, name: &str, f: impl Fn(&mut u64)) -> ArmCpu {
        f(&mut a.regs.iter_mut().find(|r| r.name == name).unwrap().value);
        a
    }

    #[test]
    fn the_same_cpu_fits() {
        assert_eq!(fits(&spark(), &spark()), Ok(()));
    }

    #[test]
    fn a_node_offering_more_of_a_lower_safe_field_fits_and_less_doesnt() {
        // ID_AA64ISAR0_EL1 bits 7:4, AES: the VM has 2.
        let aes = |v: u64| move |r: &mut u64| *r = *r & !0xf0 | v << 4;
        let more = with(spark(), "ID_AA64ISAR0_EL1", aes(3));
        assert_eq!(fits(&spark(), &more), Ok(()));
        let less = with(spark(), "ID_AA64ISAR0_EL1", aes(1));
        let e = fits(&spark(), &less).unwrap_err();
        assert_eq!(
            e.to_string(),
            "ID_AA64ISAR0_EL1 bits 7:4: the VM has 2, the node offers 1"
        );
    }

    #[test]
    fn bits_kvm_wont_change_must_be_equal() {
        // ID_AA64PFR0_EL1 bits 47:40 (AMU, MPAM) aren't writable.
        let other = with(spark(), "ID_AA64PFR0_EL1", |r| *r |= 1 << 40);
        let e = fits(&spark(), &other).unwrap_err();
        assert!(
            matches!(
                e,
                ArmMisfit::Fixed {
                    bits: 0x100_0000_0000,
                    ..
                }
            ),
            "{e}"
        );
    }

    #[test]
    fn another_cpu_part_or_revision_doesnt_fit() {
        let other = with(spark(), "MIDR_EL1", |r| *r = 0x410f_d850);
        let e = fits(&spark(), &other).unwrap_err();
        assert_eq!(
            e.to_string(),
            "MIDR_EL1: the VM has 0x410fd871, the node 0x410fd850 (another CPU part or revision)"
        );
    }

    /// Decision 27: where the target's VMM leaves the implementation
    /// registers to the host, another MIDR fits when the node has every
    /// kind of core the VM booted on.
    #[test]
    fn a_vmm_that_skips_midr_compares_kinds_of_core() {
        let other = with(spark(), "MIDR_EL1", |r| *r = 0x410f_d851);
        assert!(fits(&spark(), &other).is_err());
        assert_eq!(fits_with(&spark(), &other, true), Ok(()));

        let mut one_kind = other.clone();
        one_kind.cores.retain(|c| c.midr == 0x410f_d851);
        assert_eq!(
            fits_with(&spark(), &one_kind, true)
                .unwrap_err()
                .to_string(),
            "the VM booted on cores with MIDR 0x410fd871 and REVIDR 0x1, which the node doesn't have"
        );
        // More kinds than the VM booted on fit.
        let mut vm = spark();
        vm.cores.truncate(1);
        assert_eq!(fits_with(&vm, &other, true), Ok(()));
        // Another revision of the same part is another kind of core.
        let mut revised = other.clone();
        revised.cores[0].revidr = 1;
        assert!(matches!(
            fits_with(&spark(), &revised, true),
            Err(ArmMisfit::Core(ArmCore {
                midr: 0x410f_d851,
                revidr: 0
            }))
        ));
        // The other registers still count.
        let less = with(other, "ID_AA64ISAR0_EL1", |r| *r &= !0xf0);
        assert!(matches!(
            fits_with(&spark(), &less, true),
            Err(ArmMisfit::Field { .. })
        ));
    }

    #[test]
    fn without_recorded_cores_a_skipping_vmm_doesnt_fit() {
        let mut old = spark();
        old.cores.clear();
        assert_eq!(fits_with(&old, &spark(), true), Err(ArmMisfit::NoBootCores));
        assert_eq!(fits(&old, &spark()), Ok(()));
        assert_eq!(
            fits_with(&spark(), &old, true),
            Err(ArmMisfit::Missing("kinds of core".into()))
        );
    }

    #[test]
    fn kinds_of_core_from_sysfs() {
        let dir = tempfile::tempdir().unwrap();
        let cpu = |n: &str, midr: &str, revidr: Option<&str>| {
            let id = dir.path().join(n).join("regs/identification");
            std::fs::create_dir_all(&id).unwrap();
            std::fs::write(id.join("midr_el1"), format!("{midr}\n")).unwrap();
            if let Some(r) = revidr {
                std::fs::write(id.join("revidr_el1"), format!("{r}\n")).unwrap();
            }
        };
        cpu("cpu0", "0x00000000410fd871", Some("0x0000000000000001"));
        cpu("cpu1", "0x00000000410fd851", Some("0x0000000000000000"));
        cpu("cpu10", "0x00000000410fd851", Some("0x0000000000000000"));
        cpu("cpu2", "0x00000000410fd851", None);
        cpu("cpufreq", "0x1", Some("0x1"));
        assert_eq!(
            host_cores(dir.path()),
            [core(0x410f_d851, 0), core(0x410f_d871, 1)]
        );
        assert!(host_cores(&dir.path().join("none")).is_empty());
    }

    #[test]
    fn cores_round_trip_as_hex_and_old_records_read() {
        let raw = serde_json::to_string(&spark()).unwrap();
        assert!(raw.contains("\"midr\":\"0x00000000410fd851\""), "{raw}");
        let back: ArmCpu = serde_json::from_str(&raw).unwrap();
        assert_eq!(back, spark());
        let mut old = spark();
        old.cores.clear();
        let raw = serde_json::to_string(&old).unwrap();
        assert!(!raw.contains("cores"), "{raw}");
        assert_eq!(serde_json::from_str::<ArmCpu>(&raw).unwrap(), old);
    }

    #[test]
    fn a_register_the_node_lacks_doesnt_fit() {
        let mut fewer = spark();
        fewer.regs.retain(|r| r.name != "ID_AA64ISAR0_EL1");
        assert_eq!(
            fits(&spark(), &fewer),
            Err(ArmMisfit::Missing("ID_AA64ISAR0_EL1".into()))
        );
        // One the VM lacks, recorded on an older kernel, isn't compared.
        assert_eq!(fits(&fewer, &spark()), Ok(()));
    }

    #[test]
    fn the_vcpus_features() {
        let mut no_pmu = spark();
        no_pmu.pmu = false;
        assert_eq!(fits(&spark(), &no_pmu), Err(ArmMisfit::Feature("a PMU")));
        assert_eq!(fits(&no_pmu, &spark()), Ok(()));
        let mut el2 = spark();
        el2.el2 = true;
        assert!(fits(&el2, &spark()).is_err());
        assert_eq!(fits(&spark(), &el2), Ok(()));
        let mut no_sve = spark();
        no_sve.sve = false;
        no_sve.sve_vqs.clear();
        assert_eq!(fits(&spark(), &no_sve), Err(ArmMisfit::Feature("SVE")));
        assert!(fits(&no_sve, &spark()).is_err());
        let mut longer = spark();
        longer.sve_vqs = vec![1, 2];
        assert_eq!(fits(&spark(), &longer), Ok(()));
        assert!(matches!(
            fits(&longer, &spark()),
            Err(ArmMisfit::SveLengths { .. })
        ));
    }

    #[test]
    fn kvms_overrides_make_pmuver_lower_safe() {
        // ID_AA64DFR0_EL1 bits 11:8, PMUVer, is FTR_EXACT in the host's
        // table, lower-safe in KVM's: a VM with an older PMU fits.
        let older = with(spark(), "ID_AA64DFR0_EL1", |r| *r = *r & !0xf00 | 0x100);
        assert_eq!(fits(&older, &spark()), Ok(()));
        assert!(fits(&spark(), &older).is_err());
    }

    #[test]
    fn values_kvm_refuses_outright() {
        // AArch64 off at EL1 (ID_AA64PFR0_EL1 bits 7:4).
        let off = with(spark(), "ID_AA64PFR0_EL1", |r| *r &= !0xf0);
        assert_eq!(
            fits(&off, &spark()).unwrap_err().to_string(),
            "ID_AA64PFR0_EL1: KVM takes no value with AArch64 off at EL0 or EL1"
        );
        let old_debug = with(spark(), "ID_AA64DFR0_EL1", |r| *r = *r & !0xf | 5);
        assert!(matches!(
            fits(&old_debug, &spark()),
            Err(ArmMisfit::Invalid { .. })
        ));
    }

    #[test]
    fn each_kind_of_field() {
        let f = |kind, signed| Ftr {
            shift: 4,
            width: 4,
            signed,
            kind,
            safe: 0xf,
        };
        let check = |ftr: Ftr, vm: u64, node: u64| {
            check_features(None, &[ftr], vm << 4, node << 4, 0xf0).is_ok()
        };
        use FtrKind::*;
        assert!(check(f(LowerSafe, false), 1, 2));
        assert!(!check(f(LowerSafe, false), 2, 1));
        assert!(check(f(HigherSafe, false), 2, 1));
        assert!(!check(f(HigherSafe, false), 1, 2));
        assert!(check(f(HigherOrZeroSafe, false), 2, 1));
        assert!(check(f(HigherOrZeroSafe, false), 0, 1));
        assert!(!check(f(HigherOrZeroSafe, false), 1, 0));
        // Exact: equal, or the field's safe value.
        assert!(check(f(Exact, false), 3, 3));
        assert!(check(f(Exact, false), 0xf, 3));
        assert!(!check(f(Exact, false), 2, 3));
        // Signed: 0xf is -1, "not implemented", below every other value.
        assert!(check(f(LowerSafe, true), 0xf, 1));
        assert!(!check(f(LowerSafe, true), 1, 0xf));
        // A field not wholly writable must be equal.
        assert!(!check_features(None, &[f(LowerSafe, false)], 1 << 4, 2 << 4, 0x70).is_ok());
    }

    #[test]
    fn values_are_hex_strings() {
        let r = ArmIdReg::new((3, 0, 0, 4, 0), 0x1101_0011_1111_2222, 0xf);
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["id"], "S3_0_C0_C4_0");
        assert_eq!(j["name"], "ID_AA64PFR0_EL1");
        assert_eq!(j["value"], "0x1101001111112222");
        assert_eq!(j["writable"], "0x000000000000000f");
        assert_eq!(serde_json::from_value::<ArmIdReg>(j).unwrap(), r);
    }
}
