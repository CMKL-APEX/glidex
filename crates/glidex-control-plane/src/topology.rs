//! A host's NUMA topology as the scheduler needs it (spec/22-host-topology.md
//! §3.1): NUMA nodes with their cores, memory and hugepages, the CPUs no VM
//! gets, and the NUMA node of each device a VM could be given. It goes in
//! the node's replicated status, so it stays small: no PCIe tree here.

use glidex_ovs::acs::{AcsReport, Support};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// The PCIe tree's reading and places, shared with hyperstor.
pub use glidex_topology::pci::{
    AerCounts, PciKind, PciPower, PcieLink, RawPci, Sriov, aer_total, is_bridge, read_aer,
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologySummary {
    pub numa_nodes: Vec<NumaNode>,
    /// CPUs the kernel keeps tasks off (`isolcpus`, `nohz_full`): preferred
    /// for dedicated vCPUs (H7).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub isolated: Vec<u32>,
    /// CPUs no VM gets, and why: `pmd` and `dpdk_lcore` (OVS-DPDK), `config`
    /// (`cluster.node_reserved.cpu_list`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reserved_cpus: BTreeMap<u32, String>,
    /// `cluster.node_reserved.cpu_list` is set: it replaces the default
    /// host core per NUMA node that dedicated VMs leave free (H7).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reserved_by_config: bool,
    /// The NUMA node of each PCI device a VM could be given (by address);
    /// devices whose firmware gives none (`-1`) are left out (H4).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub device_numa: BTreeMap<String, u32>,
    /// The devices a VM could be given, for pools (§9): ids, place and
    /// readiness.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<SummaryDevice>,
}

/// A device a VM could be given, as the scheduler needs it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryDevice {
    pub address: String,
    pub vendor_id: String,
    pub device_id: String,
    pub class_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numa_node: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<String>,
    /// Every switch above it, nearest first; empty from an older node
    /// (spec/22-host-topology.md H29).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ready: bool,
    /// A virtual function: its physical function (§10.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physfn: Option<PhysFn>,
    /// A physical function: its VFs, as counts (§4.1, §10.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sriov: Option<Sriov>,
    /// Its host keeps it (`pci.exclude`, H23): in no pool, and no VM gets
    /// it there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub excluded: bool,
    /// Kept at D0: never runtime-suspended, and D3cold disallowed on it and
    /// the bridges above it (H28, §5.3a).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept_on: bool,
}

/// A VF's physical function, as pools match it (`match.vf_of`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysFn {
    pub address: String,
    pub vendor_id: String,
    pub device_id: String,
    pub class_id: String,
}

impl TopologyTree {
    /// Devices of `pools` that binding to `vfio-pci` would make ready:
    /// not ready, in an IOMMU group, not an OVS-DPDK uplink, and not one
    /// the host keeps (`exclude`, spec/22-host-topology.md H23); each with
    /// the smallest `bar_mib` of its pools (spec/27-gpu-vms.md G19).
    pub fn to_prepare(
        &self,
        pools: &[crate::config::PciPool],
        exclude: &[crate::config::PoolMatch],
    ) -> Vec<(String, Option<u64>)> {
        self.devices
            .iter()
            .filter(|d| d.assignable && !d.ready)
            .filter(|d| {
                !d.not_ready.iter().any(|w| {
                    w.starts_with("no IOMMU group")
                        || w.contains("OVS-DPDK uplink")
                        || w.contains("virtual functions")
                })
            })
            .filter_map(|d| {
                let s = self.summary_of(d);
                if exclude.iter().any(|m| m.matches_device(&s)) {
                    return None;
                }
                let of: Vec<_> = pools
                    .iter()
                    .filter(|p| p.matches.matches_device(&s))
                    .collect();
                (!of.is_empty())
                    .then(|| (d.address.clone(), of.iter().filter_map(|p| p.bar_mib).min()))
            })
            .collect()
    }

    /// The devices to keep at D0 (H28, §5.3a): on `vfio-pci`, of a pool
    /// with `power_save: false` or `switch_p2p` (H33; `pools` as this host
    /// has them), and not one the host keeps.
    pub fn to_keep_on(
        &self,
        pools: &[crate::config::PciPool],
        exclude: &[crate::config::PoolMatch],
    ) -> Vec<String> {
        let keep: Vec<_> = pools
            .iter()
            .filter(|p| !p.power_save || p.switch_p2p)
            .collect();
        if keep.is_empty() {
            return Vec::new();
        }
        self.devices
            .iter()
            .filter(|d| d.assignable && d.driver.as_deref() == Some("vfio-pci"))
            .filter(|d| {
                let s = self.summary_of(d);
                !exclude.iter().any(|m| m.matches_device(&s))
                    && keep.iter().any(|p| p.matches.matches_device(&s))
            })
            .map(|d| d.address.clone())
            .collect()
    }

    /// The devices whose ATS the operator trusts (H33, §5.3b): on
    /// `vfio-pci`, of a pool with `switch_p2p` (`pools` as this host has
    /// them), and not one the host keeps.
    pub fn to_trust(
        &self,
        pools: &[crate::config::PciPool],
        exclude: &[crate::config::PoolMatch],
    ) -> BTreeSet<String> {
        let trusted: Vec<_> = pools.iter().filter(|p| p.switch_p2p).collect();
        if trusted.is_empty() {
            return BTreeSet::new();
        }
        self.devices
            .iter()
            .filter(|d| d.assignable && d.driver.as_deref() == Some("vfio-pci"))
            .filter(|d| {
                let s = self.summary_of(d);
                !exclude.iter().any(|m| m.matches_device(&s))
                    && trusted.iter().any(|p| p.matches.matches_device(&s))
            })
            .map(|d| d.address.clone())
            .collect()
    }

    /// Warn `power_save_on` (§5.2) for each of `keep` that isn't kept at
    /// D0, or reads D3cold.
    pub fn warn_power_save(&mut self, keep: &[String]) {
        for a in keep {
            let Some(d) = self.devices.iter().find(|d| d.address == *a) else {
                continue;
            };
            let state = d.power.as_ref().and_then(|p| p.state.as_deref());
            let detail = if state == Some("D3cold") {
                format!("{a} is in D3cold although its pool has power_save: false")
            } else if !d.kept_on {
                format!(
                    "{a} still allows power saving (power/control, or d3cold_allowed on it or a bridge above it) although its pool has power_save: false"
                )
            } else {
                continue;
            };
            self.warnings.push(TopologyWarning {
                kind: "power_save_on".into(),
                detail,
            });
        }
    }

    /// The functions bound to `vfio-pci`, whose ports' ACS matters (H30).
    pub fn on_vfio(&self) -> Vec<String> {
        self.devices
            .iter()
            .filter(|d| d.driver.as_deref() == Some("vfio-pci"))
            .map(|d| d.address.clone())
            .collect()
    }

    /// Warn `acs_off` (§5.2, H30) for each function on `vfio-pci` below
    /// one of `ports`, the ports netd found with ACS off: once per device
    /// and port, from the nearest port up.
    pub fn warn_acs(&mut self, ports: &[glidex_ovs::acs::PortAcs]) {
        if ports.is_empty() {
            return;
        }
        let by_address: BTreeMap<&str, &PciFunction> = self
            .devices
            .iter()
            .map(|d| (d.address.as_str(), d))
            .collect();
        let mut warnings = Vec::new();
        for d in self
            .devices
            .iter()
            .filter(|d| d.driver.as_deref() == Some("vfio-pci"))
        {
            let mut seen = BTreeSet::new();
            let mut above = by_address.get(d.parent.as_str());
            while let Some(b) = above {
                if !seen.insert(b.address.as_str()) {
                    break;
                }
                if let Some(p) = ports.iter().find(|p| p.address == b.address) {
                    let off: Vec<_> = p.off.iter().map(|b| b.words()).collect();
                    warnings.push(TopologyWarning {
                        kind: "acs_off".into(),
                        detail: format!(
                            "{} is on vfio-pci below {}, whose ACS is off ({}): devices under it reach each other without the IOMMU",
                            d.address,
                            p.address,
                            off.join(", ")
                        ),
                    });
                }
                above = by_address.get(b.parent.as_str());
            }
        }
        self.warnings.extend(warnings);
    }

    /// Fill in ATS and Direct Translated P2P from netd's `acs_above` answer,
    /// and list the switch-local pairs (H31, §5.2a). An answer without any
    /// (netd older than the fields, or none) leaves both out.
    pub fn apply_p2p(&mut self, report: &AcsReport) {
        if report.ports.is_empty() && report.devices.is_empty() {
            return;
        }
        for d in &mut self.devices {
            if let Some(a) = report.devices.iter().find(|a| a.address == d.address) {
                d.ats = Some(a.ats);
            }
            if let Some(p) = report.ports.iter().find(|p| p.address == d.address) {
                d.direct_translated = Some(p.direct_translated);
                d.translation_blocking = p.translation_blocking;
            }
        }
        let by_address: BTreeMap<&str, &PciFunction> = self
            .devices
            .iter()
            .map(|d| (d.address.as_str(), d))
            .collect();
        let above = |d: &PciFunction| bridges_above(&by_address, d);
        let acs_off: BTreeSet<&str> = report.off.iter().map(|p| p.address.as_str()).collect();
        // A translated request from `from` up to `switch`.
        let path = |from: &PciFunction, up: &[&PciFunction], switch: &str| {
            let unknown = |a: &str| P2pPath {
                route: P2pRoute::Unknown,
                reason: format!("{a} couldn't be read"),
                set_for: None,
            };
            let via = |reason: String| P2pPath {
                route: P2pRoute::ViaRoot,
                reason,
                set_for: None,
            };
            match from.ats {
                None => return unknown(&from.address),
                Some(Support::Unsupported) => {
                    return via(format!("{} has no ATS", from.address));
                }
                Some(Support::Off) => return via(format!("{} has ATS off", from.address)),
                Some(Support::On) => {}
            }
            let ports: Vec<&PciFunction> = up
                .iter()
                .take_while(|b| b.address != switch)
                .filter(|b| b.kind == PciKind::SwitchDownstream)
                .copied()
                .collect();
            for p in &ports {
                match p.direct_translated {
                    // netd answers for every port it read.
                    None => return unknown(&p.address),
                    Some(Support::Unsupported) => {
                        return via(format!("{} has no Direct Translated P2P", p.address));
                    }
                    Some(Support::Off) => {
                        return via(format!("{} has Direct Translated P2P off", p.address));
                    }
                    Some(Support::On) if p.translation_blocking => {
                        return via(format!("{} has Translation Blocking on", p.address));
                    }
                    Some(Support::On) => {}
                }
            }
            if let Some(p) = ports.iter().find(|p| acs_off.contains(p.address.as_str())) {
                return via(format!(
                    "{} has ACS off: requests cross it without the IOMMU (acs_off)",
                    p.address
                ));
            }
            P2pPath {
                route: P2pRoute::Direct,
                reason: String::new(),
                set_for: None,
            }
        };
        let on_vfio: Vec<&PciFunction> = self
            .devices
            .iter()
            .filter(|d| d.driver.as_deref() == Some("vfio-pci"))
            .collect();
        let mut pairs = Vec::new();
        for (i, a) in on_vfio.iter().enumerate() {
            let up_a = above(a);
            for b in &on_vfio[i + 1..] {
                let up_b = above(b);
                let Some(common) = up_a
                    .iter()
                    .find(|x| up_b.iter().any(|y| y.address == x.address))
                else {
                    continue;
                };
                if common.kind != PciKind::SwitchUpstream {
                    continue;
                }
                pairs.push(P2pPair {
                    a: a.address.clone(),
                    b: b.address.clone(),
                    switch: common.address.clone(),
                    a_to_b: path(a, &up_a, &common.address),
                    b_to_a: path(b, &up_b, &common.address),
                });
            }
        }
        self.p2p = pairs;
    }

    /// spec/22-host-topology.md §5.3b: the ports that get Direct Translated
    /// P2P, from `held` (each VM on this node launching or running, with the
    /// addresses of its VFIO devices), `trusted` (the devices in a
    /// `switch_p2p` pool) and `acs_off` (the ports whose ACS is off, H30).
    /// Reads the ATS and Direct Translated P2P [`Self::apply_p2p`] put on
    /// the functions.
    pub fn switch_p2p_plan(
        &self,
        held: &[(String, Vec<String>)],
        trusted: &BTreeSet<String>,
        acs_off: &BTreeSet<String>,
    ) -> SwitchP2pPlan {
        let mut plan = SwitchP2pPlan::default();
        if trusted.is_empty() {
            return plan;
        }
        let by_address: BTreeMap<&str, &PciFunction> = self
            .devices
            .iter()
            .map(|d| (d.address.as_str(), d))
            .collect();
        for (vm, addresses) in held {
            let devs: Vec<&PciFunction> = addresses
                .iter()
                .filter_map(|a| by_address.get(a.as_str()).copied())
                .filter(|d| d.driver.as_deref() == Some("vfio-pci"))
                .collect();
            let ours =
                |x: &PciFunction| addresses.contains(&x.address) && trusted.contains(&x.address);
            for a in devs.iter().filter(|a| trusted.contains(&a.address)) {
                let up_a = bridges_above(&by_address, a);
                for b in devs.iter().filter(|b| b.address != a.address) {
                    let up_b = bridges_above(&by_address, b);
                    let Some(common) = up_a
                        .iter()
                        .find(|x| up_b.iter().any(|y| y.address == x.address))
                    else {
                        continue;
                    };
                    if common.kind != PciKind::SwitchUpstream {
                        continue;
                    }
                    let mut block = |reason: String| {
                        plan.blocked.push(Blocked {
                            from: a.address.clone(),
                            to: b.address.clone(),
                            vm: vm.clone(),
                            reason,
                        })
                    };
                    let why_not = match a.ats {
                        Some(Support::On) => None,
                        Some(Support::Off) => Some(format!(
                            "{} has ATS off: the IOMMU didn't enable it (prepare-device --rescan)",
                            a.address
                        )),
                        Some(Support::Unsupported) => Some(format!(
                            "{} has no ATS: turn it on in its firmware",
                            a.address
                        )),
                        None => Some(format!("{}'s ATS couldn't be read", a.address)),
                    };
                    if let Some(why) = why_not {
                        block(why);
                        continue;
                    }
                    let ports: Vec<&PciFunction> = up_a
                        .iter()
                        .take_while(|x| x.address != common.address)
                        .filter(|x| x.kind == PciKind::SwitchDownstream)
                        .copied()
                        .collect();
                    let refused = ports.iter().find_map(|p| {
                        let why = match p.direct_translated {
                            None => Some("couldn't be read".to_string()),
                            Some(Support::Unsupported) => {
                                Some("has no Direct Translated P2P".to_string())
                            }
                            _ if p.translation_blocking => {
                                Some("has Translation Blocking on".to_string())
                            }
                            _ if acs_off.contains(&p.address) => {
                                Some("has ACS off (acs_off)".to_string())
                            }
                            _ => self
                                .devices
                                .iter()
                                .filter(|x| x.ats == Some(Support::On) && !ours(x))
                                .find(|x| {
                                    bridges_above(&by_address, x)
                                        .iter()
                                        .any(|y| y.address == p.address)
                                })
                                .map(|x| {
                                    format!(
                                        "has {} below it too, with ATS on, which isn't a trusted device of this VM",
                                        x.address
                                    )
                                }),
                        };
                        why.map(|w| format!("{} {w}", p.address))
                    });
                    match refused {
                        Some(why) => block(why),
                        None => {
                            for p in ports {
                                plan.ports
                                    .entry(p.address.clone())
                                    .or_insert_with(|| vm.clone());
                            }
                        }
                    }
                }
            }
        }
        plan
    }

    /// Show `plan` (§5.3b): `direct_translated_set` on the ports it set
    /// that read on, `set_for` on the direct directions that cross one, and
    /// a `switch_p2p_blocked` warning for each direction it couldn't make
    /// direct. After [`Self::apply_p2p`].
    pub fn apply_switch_p2p(&mut self, plan: &SwitchP2pPlan) {
        for d in &mut self.devices {
            d.direct_translated_set =
                plan.ports.contains_key(&d.address) && d.direct_translated == Some(Support::On);
        }
        let by_address: BTreeMap<String, Vec<String>> = {
            let m: BTreeMap<&str, &PciFunction> = self
                .devices
                .iter()
                .map(|d| (d.address.as_str(), d))
                .collect();
            self.devices
                .iter()
                .map(|d| {
                    let up = bridges_above(&m, d)
                        .iter()
                        .map(|b| b.address.clone())
                        .collect();
                    (d.address.clone(), up)
                })
                .collect()
        };
        let set_for = |from: &str, switch: &str| {
            by_address
                .get(from)?
                .iter()
                .take_while(|b| b.as_str() != switch)
                .find_map(|b| plan.ports.get(b).cloned())
        };
        for pair in &mut self.p2p {
            for (from, path) in [(&pair.a, &mut pair.a_to_b), (&pair.b, &mut pair.b_to_a)] {
                if path.route == P2pRoute::Direct {
                    path.set_for = set_for(from, &pair.switch);
                }
            }
        }
        for b in &plan.blocked {
            self.warnings.push(TopologyWarning {
                kind: "switch_p2p_blocked".into(),
                detail: format!(
                    "{} to {} in VM {} can't go across the switch: {}",
                    b.from, b.to, b.vm, b.reason
                ),
            });
        }
    }

    /// `d` as the summary has it.
    fn summary_of(&self, d: &PciFunction) -> SummaryDevice {
        SummaryDevice {
            address: d.address.clone(),
            vendor_id: d.vendor_id.clone(),
            device_id: d.device_id.clone(),
            class_id: d.class_id.clone(),
            numa_node: d.numa_node,
            switch: d.switch.clone(),
            switches: d.switches.clone(),
            ready: d.ready,
            physfn: d.physfn.as_ref().map(|pf| {
                let f = self.devices.iter().find(|x| x.address == *pf);
                PhysFn {
                    address: pf.clone(),
                    vendor_id: f.map(|f| f.vendor_id.clone()).unwrap_or_default(),
                    device_id: f.map(|f| f.device_id.clone()).unwrap_or_default(),
                    class_id: f.map(|f| f.class_id.clone()).unwrap_or_default(),
                }
            }),
            sriov: d.sriov.clone(),
            excluded: false,
            kept_on: d.kept_on,
        }
    }

    /// The assignable devices, for the summary. VFs only once ready (a
    /// host may have hundreds; the rest are counts on their PF, §4.1).
    pub fn summary_devices(&self) -> Vec<SummaryDevice> {
        self.devices
            .iter()
            .filter(|d| d.assignable && (d.physfn.is_none() || d.ready))
            .map(|d| self.summary_of(d))
            .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NumaNode {
    pub id: u32,
    /// Its physical cores, each as its hyperthreads, lowest first.
    pub cores: Vec<Vec<u32>>,
    /// Memory VMs may take here: the node's memory less its hugepage pool.
    pub memory_mib: u64,
    /// Hugepages VMs may take here, by page size in KiB: the node's pool
    /// less what OVS-DPDK takes on it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hugepages: BTreeMap<String, u64>,
}

impl NumaNode {
    /// Its online CPUs.
    pub fn cpus(&self) -> impl Iterator<Item = u32> + '_ {
        self.cores.iter().flatten().copied()
    }

    pub fn pages(&self, page_kib: u64) -> u64 {
        self.hugepages
            .get(&page_kib.to_string())
            .copied()
            .unwrap_or(0)
    }
}

impl TopologySummary {
    pub fn node(&self, id: u32) -> Option<&NumaNode> {
        self.numa_nodes.iter().find(|n| n.id == id)
    }

    /// The NUMA node a CPU is on.
    pub fn node_of_cpu(&self, cpu: u32) -> Option<u32> {
        self.numa_nodes
            .iter()
            .find(|n| n.cpus().any(|c| c == cpu))
            .map(|n| n.id)
    }

    /// Take OVS-DPDK's share out of each node's hugepages: `socket_mem` is
    /// MiB per NUMA node in node order (`1024,1024`), in pages of
    /// `page_kib`.
    pub fn deduct_dpdk(&mut self, socket_mem: &str, page_kib: u64) {
        let page_mib = (page_kib / 1024).max(1);
        for (i, mib) in socket_mem.split(',').enumerate() {
            let Ok(mib) = mib.trim().parse::<u64>() else {
                continue;
            };
            if let Some(n) = self.numa_nodes.iter_mut().find(|n| n.id == i as u32)
                && let Some(p) = n.hugepages.get_mut(&page_kib.to_string())
            {
                *p = p.saturating_sub(mib.div_ceil(page_mib));
            }
        }
    }

    pub fn reserve(&mut self, cpus: impl IntoIterator<Item = u32>, why: &str) {
        for c in cpus {
            self.reserved_cpus
                .entry(c)
                .or_insert_with(|| why.to_string());
        }
    }

    /// Reserve the host cores for pylond (Plane 1 control thread on Core 0 and
    /// Plane 2 polling engine on Core 1 / first sibling-free core; spec/30-pylon.md §2 P8 & §8.2).
    pub fn reserve_pylon_cores(&mut self) {
        let mut pylon_cpus = Vec::new();
        let mut cores_reserved = 0;
        for node in &self.numa_nodes {
            for core in &node.cores {
                pylon_cpus.extend(core.iter().copied());
                cores_reserved += 1;
                if cores_reserved >= 2 {
                    break;
                }
            }
            if cores_reserved >= 2 {
                break;
            }
        }
        if pylon_cpus.is_empty() {
            pylon_cpus.extend([0, 1]);
        }
        self.reserve(pylon_cpus, "pylon");
    }
}

/// The CPUs of an OVS CPU mask (`0x6`, `6`, any length).
pub fn cpus_of_mask(mask: &str) -> Vec<u32> {
    let hex = mask
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    let mut out = Vec::new();
    for (i, ch) in hex.chars().rev().enumerate() {
        let Some(d) = ch.to_digit(16) else {
            return Vec::new();
        };
        for bit in 0..4 {
            if d & (1 << bit) != 0 {
                out.push(i as u32 * 4 + bit);
            }
        }
    }
    out
}

/// PCI classes of devices a VM could be given (§3.3): display, network,
/// NVMe, processing accelerators, coprocessors.
fn assignable_class(class: &str) -> bool {
    let c = class.trim_start_matches("0x").to_ascii_lowercase();
    c.starts_with("03")
        || c.starts_with("02")
        || c.starts_with("0108")
        || c.starts_with("12")
        || c.starts_with("0b40")
}

/// Build the summary from what sysfs says (`read_topology`'s CPUs, each
/// node's memory and hugepage pool, the PCI devices). Pure, for tests.
pub fn build(
    cpus: &glidex_ovs::tuning::Topology,
    node_memory_mib: &BTreeMap<u32, u64>,
    node_hugepages: &BTreeMap<u32, BTreeMap<String, u64>>,
    devices: &[crate::pci::PciDeviceInfo],
) -> TopologySummary {
    // A core is its set of hyperthreads; every thread names the same set.
    let mut cores: BTreeMap<u32, BTreeSet<Vec<u32>>> = BTreeMap::new();
    for c in &cpus.cpus {
        let mut threads = if c.siblings.contains(&c.id) {
            c.siblings.clone()
        } else {
            vec![c.id]
        };
        threads.sort_unstable();
        cores.entry(c.node).or_default().insert(threads);
    }
    let mut nodes: BTreeMap<u32, NumaNode> = cores
        .into_iter()
        .map(|(id, cores)| {
            (
                id,
                NumaNode {
                    id,
                    cores: cores.into_iter().collect(),
                    ..Default::default()
                },
            )
        })
        .collect();
    for n in nodes.values_mut() {
        let hp = node_hugepages.get(&n.id).cloned().unwrap_or_default();
        let pool = crate::node::hugepage_pool_mib(&hp);
        n.memory_mib = node_memory_mib
            .get(&n.id)
            .copied()
            .unwrap_or(0)
            .saturating_sub(pool);
        n.hugepages = hp.into_iter().filter(|(_, p)| *p > 0).collect();
    }
    TopologySummary {
        numa_nodes: nodes.into_values().collect(),
        isolated: cpus.isolated.iter().copied().collect(),
        device_numa: devices
            .iter()
            .filter(|d| assignable_class(&d.class_id) || d.driver.as_deref() == Some("vfio-pci"))
            .filter_map(|d| d.numa_node.map(|n| (d.address.to_ascii_lowercase(), n)))
            .collect(),
        ..Default::default()
    }
}

/// Read this host's summary from sysfs; `None` without readable CPU
/// topology.
pub fn read() -> Option<TopologySummary> {
    let exec = glidex_ovs::exec::SystemExec::default();
    let cpus = glidex_ovs::tuning::read_topology(&exec);
    if cpus.cpus.is_empty() {
        return None;
    }
    let nodes: BTreeSet<u32> = cpus.cpus.iter().map(|c| c.node).collect();
    let mut memory = BTreeMap::new();
    let mut hugepages = BTreeMap::new();
    for n in nodes {
        let dir = format!("/sys/devices/system/node/node{n}");
        // "Node 0 MemTotal:       131072 kB"
        if let Some(kib) = std::fs::read_to_string(format!("{dir}/meminfo"))
            .ok()
            .and_then(|m| {
                m.lines()
                    .find(|l| l.contains("MemTotal:"))
                    .and_then(|l| l.split_whitespace().rev().nth(1)?.parse::<u64>().ok())
            })
        {
            memory.insert(n, kib / 1024);
        }
        let mut hp = BTreeMap::new();
        if let Ok(rd) = std::fs::read_dir(format!("{dir}/hugepages")) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some(kib) = name
                    .strip_prefix("hugepages-")
                    .and_then(|s| s.strip_suffix("kB"))
                    && let Some(pages) = std::fs::read_to_string(e.path().join("nr_hugepages"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                {
                    hp.insert(kib.to_string(), pages);
                }
            }
        }
        hugepages.insert(n, hp);
    }
    // One NUMA node and no `node0` directory (a kernel without NUMA): all
    // memory is node 0's.
    if memory.is_empty() {
        let total = std::fs::read_to_string("/proc/meminfo").ok().and_then(|m| {
            m.lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))
                .and_then(|r| r.split_whitespace().next()?.parse::<u64>().ok())
        });
        if let Some(kib) = total {
            memory.insert(0, kib / 1024);
        }
    }
    Some(build(
        &cpus,
        &memory,
        &hugepages,
        &crate::pci::scan_pci_devices(),
    ))
}

// ---- the full tree (spec/22-host-topology.md §3.2, §5) -------------------------

/// One PCI function in the tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PciFunction {
    pub address: String,
    pub vendor_id: String,
    pub device_id: String,
    pub class_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iommu_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numa_node: Option<u32>,
    /// The bridge above it, or its root complex (`pci0000:80`).
    pub parent: String,
    pub kind: PciKind,
    /// Its root port, and the upstream port of the nearest switch above it:
    /// devices under one switch can talk peer to peer without the root
    /// complex (§3.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_port: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<String>,
    /// Every switch above it, nearest first (spec/22-host-topology.md H29).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<PcieLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sriov: Option<Sriov>,
    /// A virtual function's physical function.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physfn: Option<String>,
    /// A device a VM could be given (§3.3).
    pub assignable: bool,
    /// Part of the host's NVLink fabric: an NVIDIA NVSwitch. Never given to
    /// a tenant VM; Fabric Manager, on the host or in a service VM, owns it
    /// (spec/27-gpu-vms.md §7, §11).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fabric: bool,
    /// For an assignable device: ready for passthrough (§5.1), else why not.
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_ready: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aer: Option<AerCounts>,
    /// Its power state and settings (§5.3a).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<PciPower>,
    /// Kept at D0: its own settings, and D3cold disallowed on each bridge
    /// above it up to its root port (H28).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept_on: bool,
    /// A function on vfio-pci: its ATS, as netd read it (H31).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ats: Option<Support>,
    /// A root or downstream port above one: its ACS Direct Translated P2P
    /// and Translation Blocking, as netd read them (H31).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_translated: Option<Support>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub translation_blocking: bool,
    /// Glidex turned this port's Direct Translated P2P on for a VM (H33,
    /// §5.3b).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct_translated_set: bool,
}

/// Where a translated request from one device to another goes (§5.2a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum P2pRoute {
    Direct,
    ViaRoot,
    Unknown,
}

/// One direction of a [`P2pPair`], and the first condition that failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct P2pPath {
    pub route: P2pRoute,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// The VM glidex turned this direction's Direct Translated P2P on for
    /// (§5.3b).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_for: Option<String>,
}

/// Two functions on vfio-pci whose nearest common bridge is a switch's
/// upstream port (§5.2a).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct P2pPair {
    pub a: String,
    pub b: String,
    pub switch: String,
    pub a_to_b: P2pPath,
    pub b_to_a: P2pPath,
}

/// A gap the node reports, never acts on (§5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyWarning {
    /// `iommu_off`, `numa_unknown`, `group_shared`, `link_degraded`,
    /// `hugepages_unbalanced`, `hugepages_short`, `power_save_on`,
    /// `acs_off`, `switch_p2p_blocked`.
    pub kind: String,
    pub detail: String,
}

/// What a node turns on for switch-local P2P (§5.3b).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SwitchP2pPlan {
    /// Each port to have Direct Translated P2P on, and the VM it is for.
    pub ports: BTreeMap<String, String>,
    /// The directions of trusted devices that can't be made direct.
    pub blocked: Vec<Blocked>,
}

/// A direction of a pair one VM holds that can't be made direct (§5.3b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    pub from: String,
    pub to: String,
    pub vm: String,
    pub reason: String,
}

/// Each bridge above `d` in `by_address`, nearest first.
fn bridges_above<'a>(
    by_address: &BTreeMap<&str, &'a PciFunction>,
    d: &PciFunction,
) -> Vec<&'a PciFunction> {
    let mut out: Vec<&PciFunction> = Vec::new();
    let mut at = by_address.get(d.parent.as_str());
    while let Some(b) = at {
        if out.iter().any(|o| o.address == b.address) {
            break;
        }
        out.push(b);
        at = by_address.get(b.parent.as_str());
    }
    out
}

/// A host's full topology (`GET /host/topology`): the summary, every PCI
/// function, and the warnings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyTree {
    pub summary: TopologySummary,
    pub devices: Vec<PciFunction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<TopologyWarning>,
    /// Switch-local pairs of devices on vfio-pci (§5.2a, H31).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub p2p: Vec<P2pPair>,
}

/// What readiness depends on besides the device.
#[derive(Debug, Clone, Default)]
pub struct ReadyContext {
    /// The host has an IOMMU.
    pub iommu: bool,
    /// IOMMU groups whose `/dev/vfio/<group>` this user can't open.
    pub closed_groups: BTreeSet<String>,
    /// Addresses that are OVS-DPDK uplinks of glidex bridges.
    pub dpdk_uplinks: BTreeSet<String>,
    /// IOMMU groups another process (not this host's glidex VMs) has open,
    /// with who: libvirt's QEMU, say (§5.1).
    pub held_groups: BTreeMap<String, String>,
}

/// Host, PCI and other bridges (class `0x06…`): they stay with the host
/// when the rest of their IOMMU group is passed through.
fn is_bridge_class(class: &str) -> bool {
    class.trim_start_matches("0x").starts_with("06")
}

/// An NVIDIA NVSwitch: vendor 0x10de, class 0x0680 ("other bridge").
fn is_nvswitch(vendor: &str, class: &str) -> bool {
    vendor.trim_start_matches("0x").eq_ignore_ascii_case("10de")
        && class.trim_start_matches("0x").starts_with("0680")
}

fn is_gpu(class: &str) -> bool {
    class.trim_start_matches("0x").starts_with("03")
}

/// The tree from raw sysfs entries (pure, for tests): kinds, root ports,
/// switches, which devices are assignable and ready, and the warnings.
pub fn build_tree(summary: TopologySummary, raw: &[RawPci], ctx: &ReadyContext) -> TopologyTree {
    let places = glidex_topology::pci::places(raw);
    let mut groups: BTreeMap<&str, Vec<&RawPci>> = BTreeMap::new();
    for r in raw {
        if let Some(g) = &r.iommu_group {
            groups.entry(g.as_str()).or_default().push(r);
        }
    }
    let multi_numa = summary.numa_nodes.len() > 1;
    let by_address: BTreeMap<&str, &RawPci> = raw.iter().map(|r| (r.address.as_str(), r)).collect();
    // Its own settings, and no bridge above it (the path's PCI functions
    // but itself) allowing D3cold.
    let kept_on = |r: &RawPci| {
        r.power.as_ref().is_some_and(PciPower::held_on)
            && r.path
                .iter()
                .filter(|c| **c != r.address)
                .filter_map(|c| by_address.get(c.as_str()))
                .all(|b| b.power.as_ref().and_then(|p| p.d3cold_allowed) == Some(false))
    };
    let mut warnings = Vec::new();
    if !ctx.iommu {
        warnings.push(TopologyWarning {
            kind: "iommu_off".into(),
            detail: "no IOMMU groups: turn on VT-d / AMD-Vi and intel_iommu=on or amd_iommu=on (on aarch64, the SMMU in firmware)"
                .into(),
        });
    }
    let mut devices = Vec::new();
    for r in raw {
        let place = places.get(&r.address).cloned().unwrap_or_default();
        let (kind, root_port, switch, switches) =
            (place.kind, place.root_port, place.switch, place.switches);
        let assignable = kind == PciKind::Endpoint
            && (assignable_class(&r.class_id) || r.driver.as_deref() == Some("vfio-pci"));
        let mut not_ready = Vec::new();
        if assignable {
            match &r.iommu_group {
                None => not_ready.push("no IOMMU group (the IOMMU is off)".to_string()),
                Some(g) => {
                    if r.driver.as_deref() != Some("vfio-pci") {
                        not_ready.push(format!(
                            "not bound to vfio-pci (driver: {})",
                            r.driver.as_deref().unwrap_or("none")
                        ));
                    }
                    for peer in groups.get(g.as_str()).into_iter().flatten() {
                        if peer.address == r.address || is_bridge_class(&peer.class_id) {
                            continue;
                        }
                        if let Some(d) = peer.driver.as_deref().filter(|d| *d != "vfio-pci") {
                            not_ready.push(format!(
                                "IOMMU group {g} also holds {} on {d}",
                                peer.address
                            ));
                        }
                        let class4 = |c: &str| {
                            c.trim_start_matches("0x")
                                .chars()
                                .take(4)
                                .collect::<String>()
                        };
                        if class4(&peer.class_id) != class4(&r.class_id) {
                            warnings.push(TopologyWarning {
                                kind: "group_shared".into(),
                                detail: format!(
                                    "{} shares IOMMU group {g} with {} of another class",
                                    r.address, peer.address
                                ),
                            });
                        }
                    }
                    if r.driver.as_deref() == Some("vfio-pci") && ctx.closed_groups.contains(g) {
                        not_ready.push(format!("/dev/vfio/{g} can't be opened by this user"));
                    }
                    if let Some(who) = ctx.held_groups.get(g) {
                        not_ready.push(format!("in use by {who}"));
                    }
                }
            }
            if ctx.dpdk_uplinks.contains(&r.address) {
                not_ready.push("it is an OVS-DPDK uplink".to_string());
            }
            if let Some(s) = r.sriov.as_ref().filter(|s| s.enabled_vfs > 0) {
                not_ready.push(format!(
                    "its {} virtual functions are enabled: pass those through instead",
                    s.enabled_vfs
                ));
            }
            if r.numa_node.is_none() && multi_numa {
                warnings.push(TopologyWarning {
                    kind: "numa_unknown".into(),
                    detail: format!("{} has no NUMA node (firmware reports -1)", r.address),
                });
            }
            if let Some(l) = &r.link
                && l.degraded()
                && !is_gpu(&r.class_id)
            {
                warnings.push(TopologyWarning {
                    kind: "link_degraded".into(),
                    detail: format!(
                        "{} runs at {} x{} of {} x{}",
                        r.address, l.current_speed, l.current_width, l.max_speed, l.max_width
                    ),
                });
            }
            if let Some(n) = r.numa_node
                && summary.numa_nodes.iter().any(|k| !k.hugepages.is_empty())
                && summary.node(n).is_some_and(|k| k.hugepages.is_empty())
            {
                warnings.push(TopologyWarning {
                    kind: "hugepages_unbalanced".into(),
                    detail: format!("{} is on NUMA node {n}, which has no hugepages", r.address),
                });
            }
        }
        devices.push(PciFunction {
            address: r.address.clone(),
            vendor_id: r.vendor_id.clone(),
            device_id: r.device_id.clone(),
            class_id: r.class_id.clone(),
            driver: r.driver.clone(),
            iommu_group: r.iommu_group.clone(),
            numa_node: r.numa_node,
            parent: r.path.iter().rev().nth(1).cloned().unwrap_or_default(),
            kind,
            root_port,
            switch,
            switches,
            link: r.link.clone(),
            sriov: r.sriov.clone(),
            physfn: r.physfn.clone(),
            assignable,
            fabric: is_nvswitch(&r.vendor_id, &r.class_id),
            ready: assignable && not_ready.is_empty(),
            not_ready,
            aer: r.aer,
            power: r.power.clone(),
            kept_on: kept_on(r),
            ats: None,
            direct_translated: None,
            translation_blocking: false,
            direct_translated_set: false,
        });
    }
    devices.sort_by(|a, b| a.address.cmp(&b.address));
    // Each PF's VFs that may be passed through.
    let ready_vfs: BTreeMap<String, u32> = devices
        .iter()
        .filter(|d| d.ready)
        .filter_map(|d| d.physfn.clone())
        .fold(BTreeMap::new(), |mut m, pf| {
            *m.entry(pf).or_default() += 1;
            m
        });
    for d in &mut devices {
        if let Some(s) = d.sriov.as_mut() {
            s.ready_vfs = ready_vfs.get(&d.address).copied().unwrap_or(0);
        }
    }
    warnings.dedup();
    TopologyTree {
        summary,
        devices,
        warnings,
        p2p: Vec::new(),
    }
}

/// Read this host's tree from sysfs. `dpdk_uplinks`: addresses netd has as
/// DPDK uplinks.
/// `held`: given the IOMMU groups of vfio-bound devices, those another
/// process has open and by whom (glidex-netd's `device_holders`, which can
/// read other users' processes).
pub fn read_tree(
    summary: TopologySummary,
    dpdk_uplinks: BTreeSet<String>,
    held: impl FnOnce(&[String]) -> BTreeMap<String, String>,
) -> TopologyTree {
    let raw = glidex_topology::pci::read_raw(std::path::Path::new("/sys"));
    let groups: BTreeSet<String> = raw.iter().filter_map(|r| r.iommu_group.clone()).collect();
    let closed_groups = groups
        .into_iter()
        .filter(|g| !crate::devaccess::vm_can_open(std::path::Path::new(&format!("/dev/vfio/{g}"))))
        .collect();
    let vfio_groups: Vec<String> = raw
        .iter()
        .filter(|r| r.driver.as_deref() == Some("vfio-pci"))
        .filter_map(|r| r.iommu_group.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let ctx = ReadyContext {
        iommu: std::path::Path::new("/sys/kernel/iommu_groups/0").exists(),
        closed_groups,
        dpdk_uplinks,
        held_groups: held(&vfio_groups),
    };
    let mut tree = build_tree(summary, &raw, &ctx);
    let asked = std::fs::read_to_string(glidex_ovs::vm_hugepages::GRUB_DROPIN)
        .ok()
        .and_then(|t| glidex_ovs::vm_hugepages::parse_dropin(&t));
    if let Some(asked) = asked {
        let short = hugepages_short(&tree.summary, &asked);
        tree.warnings.extend(short);
    }
    tree
}

/// Warn `hugepages_short` (§5.2, H38) for each NUMA node with fewer 1 GiB
/// pages than glidex-install's reservation asks for: the host hasn't
/// rebooted since, or the kernel couldn't reserve them all.
fn hugepages_short(
    summary: &TopologySummary,
    asked: &glidex_ovs::vm_hugepages::Counts,
) -> Vec<TopologyWarning> {
    asked
        .iter()
        .filter_map(|(n, want)| {
            // A NUMA node without CPUs isn't in the summary: its pages
            // aren't known.
            let have = summary.node(*n)?.hugepages.get("1048576").unwrap_or(&0);
            (have < want).then(|| TopologyWarning {
                kind: "hugepages_short".into(),
                detail: format!("NUMA node {n}: 1G {have} of {want}"),
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use glidex_ovs::tuning::{Cpu, Topology};

    /// Two nodes of two cores with two threads each: node 0 CPUs 0,1 and
    /// 4,5 as siblings (0/4, 1/5), node 1 CPUs 2,3,6,7.
    fn host() -> Topology {
        let mut t = Topology::default();
        for (id, node, core) in [
            (0, 0, 0),
            (1, 0, 1),
            (2, 1, 0),
            (3, 1, 1),
            (4, 0, 0),
            (5, 0, 1),
            (6, 1, 0),
            (7, 1, 1),
        ] {
            let sib = if id < 4 { id + 4 } else { id - 4 };
            t.cpus.push(Cpu {
                id,
                package: node,
                core,
                node,
                siblings: vec![id.min(sib), id.max(sib)],
            });
        }
        t.isolated = [3, 7].into();
        t
    }

    fn dev(
        address: &str,
        class: &str,
        driver: Option<&str>,
        numa: Option<u32>,
    ) -> crate::pci::PciDeviceInfo {
        crate::pci::PciDeviceInfo {
            address: address.into(),
            vendor_id: "0x10de".into(),
            device_id: "0x20b0".into(),
            class_id: class.into(),
            driver: driver.map(Into::into),
            iommu_group: None,
            numa_node: numa,
            sysfs_path: String::new(),
        }
    }

    #[test]
    fn nodes_get_their_cores_memory_less_the_pool_and_devices() {
        let mem = [(0, 65536), (1, 65536)].into();
        let hp: BTreeMap<u32, BTreeMap<String, u64>> = [
            (0, [("2048".to_string(), 2048)].into()),
            (1, [("2048".to_string(), 0)].into()),
        ]
        .into();
        let t = build(
            &host(),
            &mem,
            &hp,
            &[
                dev("0000:47:00.0", "0x030200", Some("vfio-pci"), Some(1)),
                dev("0000:09:00.0", "0x010802", Some("nvme"), Some(0)),
                dev("0000:00:01.0", "0x060400", Some("pcieport"), Some(0)),
                dev("0000:63:00.0", "0x030000", Some("ast"), None),
            ],
        );
        assert_eq!(t.numa_nodes.len(), 2);
        let n0 = t.node(0).unwrap();
        assert_eq!(n0.cores, vec![vec![0, 4], vec![1, 5]]);
        assert_eq!(
            n0.memory_mib,
            65536 - 4096,
            "the 2M pool is not ordinary memory"
        );
        assert_eq!(n0.pages(2048), 2048);
        assert!(t.node(1).unwrap().hugepages.is_empty());
        assert_eq!(t.node_of_cpu(6), Some(1));
        assert_eq!(t.isolated, vec![3, 7]);
        assert_eq!(
            t.device_numa.into_iter().collect::<Vec<_>>(),
            [("0000:09:00.0".into(), 0), ("0000:47:00.0".into(), 1)],
            "bridges and devices without a NUMA node are left out"
        );
    }

    #[test]
    fn dpdk_takes_its_socket_memory_per_node() {
        let mut t = TopologySummary {
            numa_nodes: (0..2)
                .map(|id| NumaNode {
                    id,
                    hugepages: [("2048".to_string(), 1024)].into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        t.deduct_dpdk("1024,512", 2048);
        assert_eq!(t.node(0).unwrap().pages(2048), 512);
        assert_eq!(t.node(1).unwrap().pages(2048), 768);
    }

    #[test]
    fn masks_and_lists() {
        assert_eq!(cpus_of_mask("0x6"), vec![1, 2]);
        assert_eq!(cpus_of_mask("1"), vec![0]);
        assert_eq!(
            cpus_of_mask("0x10000000000000000000000000000000001"),
            vec![0, 136]
        );
        assert!(cpus_of_mask("zz").is_empty());
    }

    /// On a real host: `cargo test -p glidex-control-plane --lib
    /// reads_this_host -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn reads_this_host() {
        let t = read().expect("a CPU topology");
        for n in &t.numa_nodes {
            let cpus: Vec<u32> = n.cpus().collect();
            println!(
                "node {}: {} cores, cpus {}, {} MiB, hugepages {:?}",
                n.id,
                n.cores.len(),
                glidex_topology::numa::format_list(&cpus),
                n.memory_mib,
                n.hugepages
            );
        }
        println!("isolated {:?}; devices {:?}", t.isolated, t.device_numa);
        assert!(!t.numa_nodes.is_empty());
        let tree = read_tree(t, Default::default(), |_| Default::default());
        for d in tree.devices.iter().filter(|d| d.assignable) {
            println!(
                "{} {} numa {:?} switch {:?} ready {} {:?}",
                d.address, d.class_id, d.numa_node, d.switch, d.ready, d.not_ready
            );
        }
        for w in &tree.warnings {
            println!("warning {}: {}", w.kind, w.detail);
        }
    }

    fn raw(
        path: &str,
        class: &str,
        driver: Option<&str>,
        group: Option<&str>,
        numa: Option<u32>,
    ) -> RawPci {
        let path: Vec<String> = path.split('/').map(String::from).collect();
        RawPci {
            address: path.last().cloned().unwrap(),
            vendor_id: "0x10de".into(),
            device_id: "0x20b0".into(),
            class_id: class.into(),
            driver: driver.map(Into::into),
            iommu_group: group.map(Into::into),
            numa_node: numa,
            path,
            ..Default::default()
        }
    }

    /// A root port, a switch with a GPU and a NIC under it, a GPU on its
    /// own root port, and a GPU sharing its group with an audio function.
    fn tree() -> TopologyTree {
        tree_with(Default::default())
    }

    /// [`tree`], with some IOMMU groups held by another process.
    fn tree_with(held_groups: BTreeMap<String, String>) -> TopologyTree {
        let summary = TopologySummary {
            numa_nodes: (0..2)
                .map(|id| NumaNode {
                    id,
                    hugepages: if id == 0 {
                        [("2048".to_string(), 512)].into()
                    } else {
                        Default::default()
                    },
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mut nic = raw(
            "pci0000:80/0000:80:01.1/0000:81:00.0/0000:82:00.0/0000:88:00.0",
            "0x020700",
            Some("mlx5_core"),
            Some("21"),
            Some(1),
        );
        nic.link = Some(PcieLink {
            current_speed: "8.0 GT/s PCIe".into(),
            current_width: 8,
            max_speed: "16.0 GT/s PCIe".into(),
            max_width: 16,
        });
        nic.sriov = Some(Sriov {
            total_vfs: 16,
            enabled_vfs: 0,
            ..Default::default()
        });
        let raw = vec![
            raw(
                "pci0000:80/0000:80:01.1",
                "0x060400",
                Some("pcieport"),
                Some("1"),
                Some(1),
            ),
            raw(
                "pci0000:80/0000:80:01.1/0000:81:00.0",
                "0x060400",
                Some("pcieport"),
                Some("2"),
                Some(1),
            ),
            raw(
                "pci0000:80/0000:80:01.1/0000:81:00.0/0000:82:00.0",
                "0x060400",
                Some("pcieport"),
                Some("3"),
                Some(1),
            ),
            raw(
                "pci0000:80/0000:80:01.1/0000:81:00.0/0000:82:00.0/0000:87:00.0",
                "0x030200",
                Some("vfio-pci"),
                Some("20"),
                Some(1),
            ),
            nic,
            raw(
                "pci0000:00/0000:00:03.1",
                "0x060400",
                Some("pcieport"),
                Some("4"),
                Some(0),
            ),
            raw(
                "pci0000:00/0000:00:03.1/0000:07:00.0",
                "0x030200",
                Some("nvidia"),
                Some("30"),
                Some(0),
            ),
            raw(
                "pci0000:00/0000:00:03.1/0000:07:00.1",
                "0x040300",
                Some("snd_hda_intel"),
                Some("30"),
                Some(0),
            ),
            raw(
                "pci0000:00/0000:00:05.1/0000:09:00.0",
                "0x030200",
                Some("vfio-pci"),
                Some("31"),
                None,
            ),
        ];
        let ctx = ReadyContext {
            iommu: true,
            closed_groups: ["31".to_string()].into(),
            dpdk_uplinks: Default::default(),
            held_groups,
        };
        build_tree(summary, &raw, &ctx)
    }

    /// A switch with a GPU on `vfio-pci` below a root port, and a GPU on its
    /// host driver: each function's `power/control` and `d3cold_allowed`
    /// from `on` (the addresses kept on), the GPU at 87:00.0 in `state`.
    fn power_tree(on: &[&str], state: &str) -> TopologyTree {
        let mut raw = vec![
            raw(
                "pci0000:80/0000:80:01.1",
                "0x060400",
                Some("pcieport"),
                Some("1"),
                Some(0),
            ),
            raw(
                "pci0000:80/0000:80:01.1/0000:81:00.0",
                "0x060400",
                Some("pcieport"),
                Some("2"),
                Some(0),
            ),
            raw(
                "pci0000:80/0000:80:01.1/0000:81:00.0/0000:82:00.0",
                "0x060400",
                Some("pcieport"),
                Some("3"),
                Some(0),
            ),
            raw(
                "pci0000:80/0000:80:01.1/0000:81:00.0/0000:82:00.0/0000:87:00.0",
                "0x030200",
                Some("vfio-pci"),
                Some("20"),
                Some(0),
            ),
            raw(
                "pci0000:00/0000:00:03.1/0000:07:00.0",
                "0x030200",
                Some("nvidia"),
                Some("30"),
                Some(0),
            ),
        ];
        for r in &mut raw {
            let kept = on.contains(&r.address.as_str());
            r.power = Some(PciPower {
                state: Some(
                    if r.address == "0000:87:00.0" {
                        state
                    } else {
                        "D0"
                    }
                    .into(),
                ),
                control: Some(if kept { "on" } else { "auto" }.into()),
                d3cold_allowed: Some(!kept),
            });
        }
        let ctx = ReadyContext {
            iommu: true,
            ..Default::default()
        };
        build_tree(TopologySummary::default(), &raw, &ctx)
    }

    #[test]
    fn devices_kept_on_need_their_bridges_and_are_warned_when_not() {
        let gpus = |power_save| crate::config::PciPool {
            name: "a100".into(),
            class: None,
            matches: crate::config::PoolMatch {
                class_code: Some("0x0302".into()),
                ..Default::default()
            },
            nodes: vec![],
            prepare: false,
            per_device: None,
            bar_mib: None,
            power_save,
            switch_p2p: false,
        };
        let t = power_tree(&[], "D3hot");
        // Only the GPU on vfio-pci, of a pool that says so, and not kept
        // by the host.
        assert_eq!(t.to_keep_on(&[gpus(false)], &[]), ["0000:87:00.0"]);
        assert!(t.to_keep_on(&[gpus(true)], &[]).is_empty());
        // H33: a trusted pool is kept at D0 whatever its power_save.
        let trusted = crate::config::PciPool {
            switch_p2p: true,
            ..gpus(true)
        };
        assert_eq!(t.to_keep_on(&[trusted], &[]), ["0000:87:00.0"]);
        let keep = crate::config::PoolMatch {
            addresses: vec!["0000:87:00.0".into()],
            ..Default::default()
        };
        assert!(t.to_keep_on(&[gpus(false)], &[keep]).is_empty());

        let mut t = power_tree(&[], "D3hot");
        assert!(!func(&t, "0000:87:00.0").kept_on);
        t.warn_power_save(&["0000:87:00.0".into()]);
        assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
        assert_eq!(t.warnings[0].kind, "power_save_on");
        assert!(t.warnings[0].detail.contains("still allows power saving"));

        let all = [
            "0000:80:01.1",
            "0000:81:00.0",
            "0000:82:00.0",
            "0000:87:00.0",
        ];
        let mut t = power_tree(&all, "D0");
        assert!(func(&t, "0000:87:00.0").kept_on);
        let s = t.summary_devices();
        assert!(s.iter().any(|d| d.address == "0000:87:00.0" && d.kept_on));
        t.warn_power_save(&["0000:87:00.0".into()]);
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);

        // A bridge that still allows D3cold: not kept on.
        let t = power_tree(&all[1..], "D0");
        assert!(!func(&t, "0000:87:00.0").kept_on);

        let mut t = power_tree(&all, "D3cold");
        t.warn_power_save(&["0000:87:00.0".into()]);
        assert!(
            t.warnings[0].detail.contains("is in D3cold"),
            "{:?}",
            t.warnings
        );
    }

    #[test]
    fn devices_on_vfio_below_a_port_with_acs_off_are_warned() {
        use glidex_ovs::acs::{AcsBit, PortAcs};
        let mut t = power_tree(&[], "D0");
        // Only the GPU on vfio-pci is asked about, not the one on nvidia.
        assert_eq!(t.on_vfio(), ["0000:87:00.0"]);
        t.warn_acs(&[]);
        assert!(t.warnings.is_empty());
        t.warn_acs(&[
            PortAcs {
                address: "0000:82:00.0".into(),
                off: vec![AcsBit::RequestRedirect, AcsBit::CompletionRedirect],
            },
            PortAcs {
                address: "0000:80:01.1".into(),
                off: vec![AcsBit::SourceValidation],
            },
            // A port above no device on vfio-pci.
            PortAcs {
                address: "0000:00:03.1".into(),
                off: vec![AcsBit::UpstreamForwarding],
            },
        ]);
        let got: Vec<_> = t
            .warnings
            .iter()
            .map(|w| (w.kind.as_str(), w.detail.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (
                    "acs_off",
                    "0000:87:00.0 is on vfio-pci below 0000:82:00.0, whose ACS is off (request redirect, completion redirect): devices under it reach each other without the IOMMU"
                ),
                (
                    "acs_off",
                    "0000:87:00.0 is on vfio-pci below 0000:80:01.1, whose ACS is off (source validation): devices under it reach each other without the IOMMU"
                ),
            ]
        );
    }

    /// A switch with a GPU and a NIC on vfio-pci below two of its
    /// downstream ports and, below a third, a nested switch with a second
    /// NIC; and a GPU on vfio-pci on its own root port.
    fn p2p_tree() -> TopologyTree {
        let sw = "pci0000:80/0000:80:01.1/0000:81:00.0";
        let bridge = |path: String, group: &str| {
            raw(&path, "0x060400", Some("pcieport"), Some(group), Some(0))
        };
        let dev = |path: String, class: &str, group: &str| {
            raw(&path, class, Some("vfio-pci"), Some(group), Some(0))
        };
        let raw = vec![
            bridge("pci0000:80/0000:80:01.1".into(), "1"),
            bridge(sw.into(), "2"),
            bridge(format!("{sw}/0000:82:00.0"), "3"),
            bridge(format!("{sw}/0000:82:01.0"), "4"),
            bridge(format!("{sw}/0000:82:02.0"), "5"),
            dev(format!("{sw}/0000:82:00.0/0000:87:00.0"), "0x030200", "20"),
            dev(format!("{sw}/0000:82:01.0/0000:88:00.0"), "0x020000", "21"),
            bridge(format!("{sw}/0000:82:02.0/0000:89:00.0"), "6"),
            bridge(format!("{sw}/0000:82:02.0/0000:89:00.0/0000:8a:00.0"), "7"),
            dev(
                format!("{sw}/0000:82:02.0/0000:89:00.0/0000:8a:00.0/0000:8b:00.0"),
                "0x020000",
                "22",
            ),
            bridge("pci0000:00/0000:00:03.1".into(), "8"),
            dev(
                "pci0000:00/0000:00:03.1/0000:07:00.0".into(),
                "0x030200",
                "30",
            ),
        ];
        let ctx = ReadyContext {
            iommu: true,
            ..Default::default()
        };
        build_tree(TopologySummary::default(), &raw, &ctx)
    }

    /// netd's answer for [`p2p_tree`]: ATS on every device, Direct
    /// Translated P2P on every downstream port, ACS on everywhere.
    fn p2p_report() -> AcsReport {
        use glidex_ovs::acs::{DeviceAts, PortP2p};
        let port = |a: &str, dt: Support| PortP2p {
            address: a.into(),
            direct_translated: dt,
            translation_blocking: false,
        };
        AcsReport {
            ports: vec![
                port("0000:80:01.1", Support::Unsupported),
                port("0000:82:00.0", Support::On),
                port("0000:82:01.0", Support::On),
                port("0000:82:02.0", Support::On),
                port("0000:8a:00.0", Support::On),
                port("0000:00:03.1", Support::Unsupported),
            ],
            devices: [
                "0000:07:00.0",
                "0000:87:00.0",
                "0000:88:00.0",
                "0000:8b:00.0",
            ]
            .into_iter()
            .map(|a| DeviceAts {
                address: a.into(),
                ats: Support::On,
            })
            .collect(),
            ..Default::default()
        }
    }

    /// Each pair as `a b switch a_to_b b_to_a`, with the reasons.
    fn pairs(t: &TopologyTree) -> Vec<String> {
        let path = |p: &P2pPath| match p.route {
            P2pRoute::Direct => "direct".to_string(),
            P2pRoute::ViaRoot => format!("via_root ({})", p.reason),
            P2pRoute::Unknown => format!("unknown ({})", p.reason),
        };
        t.p2p
            .iter()
            .map(|p| {
                format!(
                    "{} {} {}: {} / {}",
                    p.a,
                    p.b,
                    p.switch,
                    path(&p.a_to_b),
                    path(&p.b_to_a)
                )
            })
            .collect()
    }

    #[test]
    fn switch_local_pairs_go_direct_when_all_is_on() {
        let mut t = p2p_tree();
        assert_eq!(func(&t, "0000:81:00.0").kind, PciKind::SwitchUpstream);
        assert_eq!(func(&t, "0000:89:00.0").kind, PciKind::SwitchUpstream);
        t.apply_p2p(&p2p_report());
        // The GPU on its own root port pairs with nothing; the nested
        // switch's NIC pairs through the outer switch.
        assert_eq!(
            pairs(&t),
            [
                "0000:87:00.0 0000:88:00.0 0000:81:00.0: direct / direct",
                "0000:87:00.0 0000:8b:00.0 0000:81:00.0: direct / direct",
                "0000:88:00.0 0000:8b:00.0 0000:81:00.0: direct / direct",
            ]
        );
        assert_eq!(func(&t, "0000:88:00.0").ats, Some(Support::On));
        assert_eq!(
            func(&t, "0000:82:01.0").direct_translated,
            Some(Support::On)
        );
        assert_eq!(func(&t, "0000:81:00.0").direct_translated, None);
    }

    #[test]
    fn the_first_condition_that_fails_is_the_reason() {
        use glidex_ovs::acs::{AcsBit, PortAcs};
        let at = |r: &mut AcsReport, a: &str| r.ports.iter().position(|p| p.address == a).unwrap();
        let first = |r: AcsReport| {
            let mut t = p2p_tree();
            t.apply_p2p(&r);
            pairs(&t).remove(0)
        };
        // ATS off on the GPU: only its direction goes up.
        let mut r = p2p_report();
        r.devices[1].ats = Support::Off;
        assert_eq!(
            first(r),
            "0000:87:00.0 0000:88:00.0 0000:81:00.0: via_root (0000:87:00.0 has ATS off) / direct"
        );
        let mut r = p2p_report();
        r.devices[1].ats = Support::Unsupported;
        assert!(first(r).contains("via_root (0000:87:00.0 has no ATS) / direct"));
        // Direct Translated P2P off on the NIC's port.
        let mut r = p2p_report();
        let i = at(&mut r, "0000:82:01.0");
        r.ports[i].direct_translated = Support::Off;
        assert_eq!(
            first(r),
            "0000:87:00.0 0000:88:00.0 0000:81:00.0: direct / via_root (0000:82:01.0 has Direct Translated P2P off)"
        );
        // Translation Blocking on.
        let mut r = p2p_report();
        let i = at(&mut r, "0000:82:00.0");
        r.ports[i].translation_blocking = true;
        assert!(first(r).contains("via_root (0000:82:00.0 has Translation Blocking on) / direct"));
        // ACS off: not direct, whatever the rest.
        let mut r = p2p_report();
        r.off.push(PortAcs {
            address: "0000:82:00.0".into(),
            off: vec![AcsBit::RequestRedirect],
        });
        assert!(first(r).contains("via_root (0000:82:00.0 has ACS off: requests cross it without the IOMMU (acs_off)) / direct"));
        // The nested switch's own downstream port counts too.
        let mut r = p2p_report();
        let i = at(&mut r, "0000:8a:00.0");
        r.ports[i].direct_translated = Support::Unsupported;
        let mut t = p2p_tree();
        t.apply_p2p(&r);
        assert!(
            pairs(&t)[1].ends_with("direct / via_root (0000:8a:00.0 has no Direct Translated P2P)"),
            "{:?}",
            pairs(&t)
        );
    }

    #[test]
    fn what_netd_couldnt_read_is_unknown() {
        let mut r = p2p_report();
        r.devices.retain(|d| d.address != "0000:87:00.0");
        r.failed.push(("0000:87:00.0".into(), "short read".into()));
        let i = r
            .ports
            .iter()
            .position(|p| p.address == "0000:82:01.0")
            .unwrap();
        r.ports.remove(i);
        let mut t = p2p_tree();
        t.apply_p2p(&r);
        assert_eq!(
            pairs(&t)[0],
            "0000:87:00.0 0000:88:00.0 0000:81:00.0: unknown (0000:87:00.0 couldn't be read) / unknown (0000:82:01.0 couldn't be read)"
        );
        assert_eq!(func(&t, "0000:87:00.0").ats, None);
    }

    #[test]
    fn an_older_netd_gives_no_fields_and_no_pairs() {
        let mut t = p2p_tree();
        t.apply_p2p(&AcsReport::default());
        assert!(t.p2p.is_empty());
        assert!(
            t.devices
                .iter()
                .all(|d| d.ats.is_none() && d.direct_translated.is_none())
        );
    }

    fn func<'a>(t: &'a TopologyTree, a: &str) -> &'a PciFunction {
        t.devices.iter().find(|d| d.address == a).unwrap()
    }

    #[test]
    fn the_tree_knows_root_ports_switches_and_peers() {
        let t = tree();
        assert_eq!(func(&t, "0000:80:01.1").kind, PciKind::RootPort);
        assert_eq!(func(&t, "0000:81:00.0").kind, PciKind::SwitchUpstream);
        assert_eq!(func(&t, "0000:82:00.0").kind, PciKind::SwitchDownstream);
        let gpu = func(&t, "0000:87:00.0");
        let nic = func(&t, "0000:88:00.0");
        assert_eq!(gpu.kind, PciKind::Endpoint);
        assert_eq!(gpu.parent, "0000:82:00.0");
        assert_eq!(
            (gpu.root_port.as_deref(), gpu.switch.as_deref()),
            (Some("0000:80:01.1"), Some("0000:81:00.0"))
        );
        assert_eq!(nic.switch, gpu.switch, "peer-close: one switch");
        assert_eq!(func(&t, "0000:07:00.0").switch, None);
        assert!(!func(&t, "0000:81:00.0").assignable, "bridges aren't");
    }

    /// A ConnectX PF with two VFs: one on vfio-pci, one on its NIC driver.
    fn sriov_tree() -> TopologyTree {
        let mut pf = raw(
            "pci0000:60/0000:60:01.1/0000:61:00.0",
            "0x020000",
            Some("mlx5_core"),
            Some("50"),
            Some(0),
        );
        pf.vendor_id = "0x15b3".into();
        pf.device_id = "0x1021".into();
        pf.sriov = Some(Sriov {
            total_vfs: 16,
            enabled_vfs: 2,
            vf_driver: Some("vfio-pci".into()),
            ready_vfs: 0,
        });
        let vf = |a: &str, driver: &str, group: &str| {
            let mut v = raw(
                &format!("pci0000:60/0000:60:01.1/{a}"),
                "0x020000",
                Some(driver),
                Some(group),
                Some(0),
            );
            v.vendor_id = "0x15b3".into();
            v.device_id = "0x101e".into();
            v.physfn = Some("0000:61:00.0".into());
            v
        };
        let raw = vec![
            raw(
                "pci0000:60/0000:60:01.1",
                "0x060400",
                Some("pcieport"),
                Some("49"),
                Some(0),
            ),
            pf,
            vf("0000:61:00.2", "vfio-pci", "51"),
            vf("0000:61:00.3", "mlx5_core", "52"),
        ];
        let ctx = ReadyContext {
            iommu: true,
            ..Default::default()
        };
        build_tree(TopologySummary::default(), &raw, &ctx)
    }

    #[test]
    fn vfs_are_devices_and_their_pf_is_counted_not_offered() {
        let t = sriov_tree();
        let pf = func(&t, "0000:61:00.0");
        assert!(!pf.ready);
        assert!(
            pf.not_ready
                .iter()
                .any(|w| w.contains("2 virtual functions")),
            "{:?}",
            pf.not_ready
        );
        assert_eq!(pf.sriov.as_ref().unwrap().ready_vfs, 1);
        assert!(func(&t, "0000:61:00.2").ready);
        // The summary: the PF (with its counts) and the ready VF only.
        let s = t.summary_devices();
        let addrs: Vec<&str> = s.iter().map(|d| d.address.as_str()).collect();
        assert_eq!(addrs, ["0000:61:00.0", "0000:61:00.2"]);
        let vf = &s[1];
        assert_eq!(vf.physfn.as_ref().unwrap().device_id, "0x1021");
        // A pool of the PF's VFs takes the VF, not the PF.
        let vfs = crate::config::PoolMatch {
            vf_of: Some(Box::new(crate::config::PoolMatch {
                vendor_id: Some("0x15b3".into()),
                device_id: Some("0x1021".into()),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert!(vfs.matches_device(vf));
        assert!(!vfs.matches_device(&s[0]));
        // prepare: true binds the other VF, never the PF.
        let pool = crate::config::PciPool {
            name: "cx7-vfs".into(),
            class: Some("nic".into()),
            matches: vfs,
            nodes: vec![],
            prepare: true,
            per_device: None,
            bar_mib: None,
            power_save: true,
            switch_p2p: false,
        };
        assert_eq!(
            t.to_prepare(std::slice::from_ref(&pool), &[]),
            [("0000:61:00.3".to_string(), None)]
        );
    }

    #[test]
    fn a_group_another_process_holds_is_not_ready() {
        assert!(func(&tree(), "0000:87:00.0").ready);
        // libvirt's QEMU holds group 20.
        let held = tree_with([("20".to_string(), "qemu-kvm-one (pid 37226)".to_string())].into());
        let d = func(&held, "0000:87:00.0");
        assert!(!d.ready);
        assert_eq!(d.not_ready, ["in use by qemu-kvm-one (pid 37226)"]);
        assert!(
            held.summary_devices()
                .iter()
                .any(|s| s.address == "0000:87:00.0" && !s.ready),
            "pools see it as not ready"
        );
    }

    #[test]
    fn nvswitches_are_the_fabric_not_devices_for_vms() {
        let raw = vec![
            raw(
                "pci0000:c0/0000:c0:01.1",
                "0x060400",
                Some("pcieport"),
                Some("177"),
                Some(5),
            ),
            raw(
                "pci0000:c0/0000:c0:01.1/0000:c4:00.0",
                "0x068000",
                Some("nvidia-nvswitch"),
                Some("178"),
                Some(5),
            ),
            raw(
                "pci0000:c0/0000:c0:01.1/0000:c5:00.0",
                "0x030200",
                Some("vfio-pci"),
                Some("179"),
                Some(5),
            ),
        ];
        let t = build_tree(
            TopologySummary::default(),
            &raw,
            &ReadyContext {
                iommu: true,
                ..Default::default()
            },
        );
        let sw = func(&t, "0000:c4:00.0");
        assert!(sw.fabric && !sw.assignable, "{sw:?}");
        assert!(
            !t.summary_devices()
                .iter()
                .any(|d| d.address == "0000:c4:00.0")
        );
        let gpu = func(&t, "0000:c5:00.0");
        assert!(!gpu.fabric && gpu.assignable);
        assert!(!func(&t, "0000:c0:01.1").fabric, "a root port isn't");
    }

    #[test]
    fn readiness_says_why_not() {
        let t = tree();
        assert!(func(&t, "0000:87:00.0").ready);
        assert_eq!(
            func(&t, "0000:07:00.0").not_ready,
            vec![
                "not bound to vfio-pci (driver: nvidia)".to_string(),
                "IOMMU group 30 also holds 0000:07:00.1 on snd_hda_intel".to_string(),
            ]
        );
        assert_eq!(
            func(&t, "0000:09:00.0").not_ready,
            vec!["/dev/vfio/31 can't be opened by this user".to_string()]
        );
        assert!(!func(&t, "0000:88:00.0").ready, "the NIC is on mlx5_core");
    }

    #[test]
    fn a_prepare_pool_takes_its_devices_that_binding_makes_ready() {
        let t = tree();
        let gpus = crate::config::PciPool {
            name: "a100".into(),
            class: None,
            matches: crate::config::PoolMatch {
                class_code: Some("0x0302".into()),
                ..Default::default()
            },
            nodes: vec![],
            prepare: true,
            per_device: None,
            bar_mib: None,
            power_save: true,
            switch_p2p: false,
        };
        // 87:00.0 is ready; the NIC isn't the pool's.
        assert_eq!(
            t.to_prepare(std::slice::from_ref(&gpus), &[]),
            [
                ("0000:07:00.0".to_string(), None),
                ("0000:09:00.0".to_string(), None)
            ]
        );
        // With a window size, the smallest of the device's pools
        // (spec/27-gpu-vms.md G19).
        let sized = |name: &str, mib| crate::config::PciPool {
            name: name.into(),
            bar_mib: Some(mib),
            ..gpus.clone()
        };
        assert_eq!(
            t.to_prepare(&[sized("big", 16384), sized("small", 8192)], &[])[0],
            ("0000:07:00.0".to_string(), Some(8192))
        );
        assert!(t.to_prepare(&[], &[]).is_empty());
        // A device the host keeps isn't prepared (spec/22-host-topology.md H23).
        let keep = crate::config::PoolMatch {
            addresses: vec!["0000:07:00.0".into()],
            ..Default::default()
        };
        assert_eq!(
            t.to_prepare(std::slice::from_ref(&gpus), std::slice::from_ref(&keep)),
            [("0000:09:00.0".to_string(), None)]
        );
        // Without an IOMMU there is nothing binding can fix.
        let mut off = t.clone();
        for d in &mut off.devices {
            d.not_ready = vec!["no IOMMU group (the IOMMU is off)".into()];
            d.ready = false;
        }
        assert!(off.to_prepare(std::slice::from_ref(&gpus), &[]).is_empty());
    }

    #[test]
    fn aer_totals_are_read_from_their_last_line() {
        let text = "Undefined 0\nDLP 0\nTLP 2\nTOTAL_ERR_FATAL 3\n";
        assert_eq!(aer_total(text), Some(3));
        assert_eq!(aer_total("nothing"), None);
        let c = AerCounts {
            correctable: 9,
            nonfatal: 1,
            fatal: 2,
        };
        assert_eq!(c.uncorrectable(), 3);
    }

    #[test]
    fn warnings_are_reported() {
        let t = tree();
        let kinds: Vec<&str> = t.warnings.iter().map(|w| w.kind.as_str()).collect();
        for k in [
            "group_shared",
            "numa_unknown",
            "link_degraded",
            "hugepages_unbalanced",
        ] {
            assert!(kinds.contains(&k), "{k} in {:?}", t.warnings);
        }
        assert!(!kinds.contains(&"iommu_off"));
        // A GPU idling at a slower link is not a warning.
        assert!(
            t.warnings
                .iter()
                .filter(|w| w.kind == "link_degraded")
                .all(|w| w.detail.starts_with("0000:88:00.0")),
            "{:?}",
            t.warnings
        );
    }

    #[test]
    fn a_numa_node_short_of_its_reserved_pages_is_warned() {
        let node = |id, pages: &[(&str, u64)]| NumaNode {
            id,
            hugepages: pages.iter().map(|(k, n)| (k.to_string(), *n)).collect(),
            ..Default::default()
        };
        let summary = TopologySummary {
            numa_nodes: vec![
                node(0, &[("1048576", 32)]),
                node(1, &[("1048576", 20), ("2048", 512)]),
                node(2, &[("2048", 512)]),
                node(3, &[]),
            ],
            ..Default::default()
        };
        let details: Vec<String> =
            hugepages_short(&summary, &[(0, 32), (1, 32), (2, 8), (9, 4)].into())
                .into_iter()
                .map(|w| {
                    assert_eq!(w.kind, "hugepages_short");
                    w.detail
                })
                .collect();
        assert_eq!(
            details,
            ["NUMA node 1: 1G 20 of 32", "NUMA node 2: 1G 0 of 8"]
        );
        // More than asked, added at run time, is no gap.
        assert!(hugepages_short(&summary, &[(0, 16)].into()).is_empty());
    }

    #[test]
    fn pylon_cores_reservation() {
        let mut t = TopologySummary {
            numa_nodes: vec![NumaNode {
                id: 0,
                cores: vec![vec![0, 64], vec![1, 65], vec![2, 66]],
                memory_mib: 16384,
                hugepages: Default::default(),
            }],
            ..Default::default()
        };
        t.reserve_pylon_cores();
        assert_eq!(t.reserved_cpus.get(&0).map(String::as_str), Some("pylon"));
        assert_eq!(t.reserved_cpus.get(&64).map(String::as_str), Some("pylon"));
        assert_eq!(t.reserved_cpus.get(&1).map(String::as_str), Some("pylon"));
        assert_eq!(t.reserved_cpus.get(&65).map(String::as_str), Some("pylon"));
        assert!(!t.reserved_cpus.contains_key(&2));
        assert!(!t.reserved_cpus.contains_key(&66));
    }

    /// netd's answer for [`p2p_tree`] before glidex sets any Direct
    /// Translated P2P: every downstream port's supported and off.
    pub(crate) fn dt_off_report() -> AcsReport {
        let mut r = p2p_report();
        for p in &mut r.ports {
            if p.direct_translated == Support::On {
                p.direct_translated = Support::Off;
            }
        }
        r
    }

    /// [`p2p_tree`] with [`dt_off_report`].
    pub(crate) fn dt_off_tree() -> TopologyTree {
        let mut t = p2p_tree();
        t.apply_p2p(&dt_off_report());
        t
    }

    fn held(vms: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
        vms.iter()
            .map(|(vm, a)| (vm.to_string(), a.iter().map(|s| s.to_string()).collect()))
            .collect()
    }

    fn set(a: &[&str]) -> BTreeSet<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    const GPU: &str = "0000:87:00.0";
    const NIC: &str = "0000:88:00.0";
    const DEEP: &str = "0000:8b:00.0";

    #[test]
    fn a_trusted_device_in_a_pair_one_vm_holds_gets_its_ports() {
        let t = dt_off_tree();
        let vm = held(&[("v", &[GPU, NIC])]);
        let plan = t.switch_p2p_plan(&vm, &set(&[NIC]), &BTreeSet::new());
        assert_eq!(
            plan.ports,
            BTreeMap::from([("0000:82:01.0".to_string(), "v".to_string())]),
            "the NIC's port only: the GPU isn't trusted"
        );
        assert!(plan.blocked.is_empty(), "{:?}", plan.blocked);
        let both = t.switch_p2p_plan(&vm, &set(&[GPU, NIC]), &BTreeSet::new());
        assert_eq!(
            both.ports.keys().cloned().collect::<Vec<_>>(),
            ["0000:82:00.0", "0000:82:01.0"]
        );
        // Nothing trusted: nothing to do.
        assert_eq!(
            t.switch_p2p_plan(&vm, &BTreeSet::new(), &BTreeSet::new()),
            SwitchP2pPlan::default()
        );
    }

    #[test]
    fn devices_two_vms_hold_get_nothing() {
        let t = dt_off_tree();
        let vms = held(&[("v1", &[GPU]), ("v2", &[NIC])]);
        let plan = t.switch_p2p_plan(&vms, &set(&[GPU, NIC]), &BTreeSet::new());
        assert_eq!(plan, SwitchP2pPlan::default());
        // A device under a root port only has no switch-local peer.
        let vm = held(&[("v", &[NIC, "0000:07:00.0"])]);
        let plan = t.switch_p2p_plan(&vm, &set(&[NIC]), &BTreeSet::new());
        assert_eq!(plan, SwitchP2pPlan::default());
    }

    #[test]
    fn nested_switches_get_each_downstream_port_on_the_way() {
        let t = dt_off_tree();
        let vm = held(&[("v", &[DEEP, GPU])]);
        let plan = t.switch_p2p_plan(&vm, &set(&[DEEP]), &BTreeSet::new());
        assert_eq!(
            plan.ports.keys().cloned().collect::<Vec<_>>(),
            ["0000:82:02.0", "0000:8a:00.0"],
            "not the inner switch's upstream port, nor the root port"
        );
    }

    #[test]
    fn what_keeps_a_trusted_direction_from_going_direct_is_reported() {
        let vm = held(&[("v", &[GPU, NIC])]);
        let reason = |t: &TopologyTree, off: &[&str]| {
            let plan = t.switch_p2p_plan(&vm, &set(&[NIC]), &set(off));
            assert!(plan.ports.is_empty(), "{plan:?}");
            assert_eq!(plan.blocked.len(), 1, "{plan:?}");
            assert_eq!(
                (plan.blocked[0].from.as_str(), plan.blocked[0].vm.as_str()),
                (NIC, "v")
            );
            plan.blocked[0].reason.clone()
        };
        let mut t = dt_off_tree();
        fn dev<'a>(t: &'a mut TopologyTree, a: &str) -> &'a mut PciFunction {
            t.devices.iter_mut().find(|d| d.address == a).unwrap()
        }
        dev(&mut t, NIC).ats = Some(Support::Unsupported);
        assert!(reason(&t, &[]).contains("has no ATS: turn it on in its firmware"));
        dev(&mut t, NIC).ats = Some(Support::Off);
        assert!(reason(&t, &[]).contains("prepare-device --rescan"));
        dev(&mut t, NIC).ats = Some(Support::On);
        assert!(reason(&t, &["0000:82:01.0"]).contains("0000:82:01.0 has ACS off"));
        dev(&mut t, "0000:82:01.0").translation_blocking = true;
        assert!(reason(&t, &[]).contains("has Translation Blocking on"));
        dev(&mut t, "0000:82:01.0").translation_blocking = false;
        dev(&mut t, "0000:82:01.0").direct_translated = Some(Support::Unsupported);
        assert!(reason(&t, &[]).contains("has no Direct Translated P2P"));
    }

    #[test]
    fn a_port_with_another_ats_function_below_is_left_off() {
        let mut t = p2p_tree();
        let mut other = t
            .devices
            .iter()
            .find(|d| d.address == DEEP)
            .unwrap()
            .clone();
        other.address = "0000:8b:00.1".into();
        t.devices.push(other);
        let mut r = p2p_report();
        r.devices.push(glidex_ovs::acs::DeviceAts {
            address: "0000:8b:00.1".into(),
            ats: Support::On,
        });
        t.apply_p2p(&r);
        let vm = held(&[("v", &[DEEP, GPU])]);
        let plan = t.switch_p2p_plan(&vm, &set(&[DEEP]), &BTreeSet::new());
        assert!(plan.ports.is_empty(), "{plan:?}");
        assert!(
            plan.blocked[0]
                .reason
                .contains("has 0000:8b:00.1 below it too"),
            "{plan:?}"
        );
        // Both functions trusted and in the VM: the port is theirs.
        let vm = held(&[("v", &[DEEP, "0000:8b:00.1", GPU])]);
        let plan = t.switch_p2p_plan(&vm, &set(&[DEEP, "0000:8b:00.1"]), &BTreeSet::new());
        assert!(plan.blocked.is_empty(), "{plan:?}");
        assert!(plan.ports.contains_key("0000:8a:00.0"));
    }

    #[test]
    fn the_plan_is_shown_on_ports_pairs_and_warnings() {
        let mut t = p2p_tree();
        let mut r = p2p_report();
        // The GPU has no ATS: its direction is blocked; the NIC's port is set.
        r.devices.retain(|d| d.address != GPU);
        r.devices.push(glidex_ovs::acs::DeviceAts {
            address: GPU.into(),
            ats: Support::Unsupported,
        });
        t.apply_p2p(&r);
        let vm = held(&[("v", &[GPU, NIC])]);
        let plan = t.switch_p2p_plan(&vm, &set(&[GPU, NIC]), &BTreeSet::new());
        t.apply_switch_p2p(&plan);
        let port = |a: &str| t.devices.iter().find(|d| d.address == a).unwrap();
        assert!(port("0000:82:01.0").direct_translated_set);
        assert!(!port("0000:82:00.0").direct_translated_set);
        let pair = t
            .p2p
            .iter()
            .find(|p| p.a == GPU && p.b == NIC)
            .expect("the pair");
        assert_eq!(pair.b_to_a.route, P2pRoute::Direct);
        assert_eq!(pair.b_to_a.set_for.as_deref(), Some("v"));
        assert_eq!(pair.a_to_b.set_for, None);
        let warned: Vec<_> = t
            .warnings
            .iter()
            .filter(|w| w.kind == "switch_p2p_blocked")
            .collect();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0]
                .detail
                .contains("0000:87:00.0 to 0000:88:00.0 in VM v")
        );
    }
}
