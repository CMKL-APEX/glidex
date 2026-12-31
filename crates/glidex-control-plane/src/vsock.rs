//! Each VM's virtio-vsock device, the metadata endpoint's second channel
//! (spec/29-workload-identity.md W12, §7.2).
//!
//! Cloud Hypervisor's vsock is hybrid: the host side is a Unix socket in
//! the VM's directory, and the guest's CID is never registered with the
//! host kernel, so every Cloud Hypervisor (and Pylon) VM has the same CID
//! and keeps it through a live migration or a fork's restore. QEMU's
//! `vhost-vsock` registers the CID with the host kernel: it must be unique
//! on the host, so each QEMU instance gets one of its own.

use std::collections::{BTreeSet, HashMap};

/// The guest's CID under Cloud Hypervisor: the first a guest may have
/// (0–2 are the hypervisor, local and host).
pub const HYBRID_GUEST_CID: u32 = 3;

/// The feature level of the first release whose nodes relay a received
/// VM's vsock (v0.0.10): a VM with vsock migrates only to such a node
/// (#928). Development builds between v0.0.9 and v0.0.10 that report it
/// without the relay aren't told apart.
pub const RELAY_FEATURE_LEVEL: u32 = 7;

/// The vsock port metad answers on, on the host's side (W15).
pub const METADATA_PORT: u32 = 8775;

/// glidex-metad's relay socket, where Cloud Hypervisor VMs' shims pass
/// their guests' connections (`glidex_metad::RELAY_SOCKET`).
pub const METAD_RELAY: &str = "/run/glidex-metad/relay.sock";

/// The relay a Cloud Hypervisor VM's shim runs.
pub fn relay() -> glidex_vm_shim::launch::VsockRelay {
    glidex_vm_shim::launch::VsockRelay {
        port: METADATA_PORT,
        to: METAD_RELAY.into(),
    }
}

/// `glidex-meta`, the guest helper, as the installer puts it on a host
/// (static, the host's architecture, which is the guest's): the control
/// plane puts it on the seeds it generates (W16).
pub const GUEST_HELPER: &str = "/usr/local/share/glidex/glidex-meta";

/// `glidex-agent`, the guest agent, as the installer puts it on a host
/// beside `glidex-meta`: the control plane puts it on the seeds it
/// generates (spec/33-agent-sandboxes.md D26).
pub const GUEST_AGENT: &str = "/usr/local/share/glidex/glidex-agent";

/// The device QEMU's vsock opens.
pub const VHOST_VSOCK: &str = "/dev/vhost-vsock";

/// The lowest CID not in `used`, from 3; `u32::MAX` (`VMADDR_CID_ANY`) is
/// never given.
pub fn allocate(used: &BTreeSet<u32>) -> Option<u32> {
    let mut next = HYBRID_GUEST_CID;
    for &c in used.range(HYBRID_GUEST_CID..) {
        if c != next {
            break;
        }
        next = next.checked_add(1)?;
    }
    (next < u32::MAX).then_some(next)
}

/// A QEMU CID for `vm`: the lowest held neither by an instance record
/// (`recorded`: every VM's id and its instance's CID) nor by another
/// launch in `taken`, the CIDs this node gave out that no record holds yet.
/// `taken` forgets a VM once it is gone or its record holds the CID, so a
/// deleted VM's CID is free again.
pub fn assign(
    vm: &str,
    recorded: &HashMap<&str, Option<u32>>,
    taken: &mut HashMap<String, u32>,
) -> Option<u32> {
    taken.retain(|id, _| matches!(recorded.get(id.as_str()), Some(None)));
    let used: BTreeSet<u32> = recorded
        .iter()
        .filter(|(id, _)| **id != vm)
        .filter_map(|(_, c)| *c)
        .chain(taken.iter().filter(|(id, _)| *id != vm).map(|(_, c)| *c))
        .collect();
    let cid = allocate(&used)?;
    taken.insert(vm.to_string(), cid);
    Some(cid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cid_is_the_lowest_free_one_from_3() {
        assert_eq!(allocate(&BTreeSet::new()), Some(3));
        assert_eq!(allocate(&[0, 1, 2].into()), Some(3));
        assert_eq!(allocate(&[3, 4, 6].into()), Some(5));
        assert_eq!(allocate(&[3, 4, 5].into()), Some(6));
        assert_eq!(allocate(&[u32::MAX - 1].into()), Some(3));
    }

    #[test]
    fn a_deleted_vms_cid_is_given_again() {
        let mut taken = HashMap::new();
        let mut recorded: HashMap<&str, Option<u32>> = [("a", None), ("b", None)].into();
        // Two launches before either record holds its CID.
        assert_eq!(assign("a", &recorded, &mut taken), Some(3));
        assert_eq!(assign("b", &recorded, &mut taken), Some(4));
        // A retried launch of `a` keeps no second CID.
        assert_eq!(assign("a", &recorded, &mut taken), Some(3));
        // `a`'s record holds 3; then `a` is deleted.
        recorded.insert("a", Some(3));
        recorded.insert("c", None);
        assert_eq!(assign("c", &recorded, &mut taken), Some(5));
        assert!(!taken.contains_key("a"));
        recorded.remove("a");
        recorded.insert("d", None);
        assert_eq!(assign("d", &recorded, &mut taken), Some(3));
        // A VM gone before its record held a CID frees it too.
        recorded.remove("b");
        recorded.insert("e", None);
        assert_eq!(assign("e", &recorded, &mut taken), Some(4));
        assert_eq!(taken.len(), 3, "{taken:?}");
    }
}
