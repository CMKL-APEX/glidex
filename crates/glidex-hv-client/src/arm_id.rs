//! aarch64: the ID registers a VM's vCPU gets from KVM
//! (spec/32-live-migration.md decision 24).
//!
//! There is no CPUID on aarch64. What a guest may use is in its ID
//! registers, and KVM's limit for each is what a new vCPU reads (§0 #13).
//! The boot step (`glidex-vm-shim --kvm-cpuid`, as root) makes a
//! throwaway VM and vCPU with the features Cloud Hypervisor v55.0 gives
//! its vCPUs (§0 #12), and reads the registers KVM keeps per VM, their
//! writable masks and the SVE vector lengths into [`ArmCpu`].

use serde::{Deserialize, Serialize};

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
#[expect(dead_code, reason = "the fit check reads them (spec/32 LM7 task 2)")]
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
    #[expect(dead_code, reason = "the fit check reads them (spec/32 LM7 task 2)")]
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

const CTR_EL0: Enc = (3, 3, 0, 0, 1);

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

/// The quadword lengths set in KVM's SVE vector-length bitmap
/// (`KVM_REG_ARM64_SVE_VLS`: bit `vq - 1`).
pub(crate) fn vqs_of(bitmap: &[u64; 8]) -> Vec<u32> {
    (1..=512u32)
        .filter(|vq| bitmap[((vq - 1) / 64) as usize] >> ((vq - 1) % 64) & 1 == 1)
        .collect()
}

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

    /// Ask KVM what a VM's vCPU gets here, with Cloud Hypervisor v55.0's
    /// features (spec/32 §0 #12). Needs read and write access to
    /// `/dev/kvm`.
    pub(crate) fn read_kvm(kvm: &Path) -> io::Result<ArmCpu> {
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
        })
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
