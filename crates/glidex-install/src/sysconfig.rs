//! Persistent host settings glidex needs, as drop-in files it owns:
//!
//! - `/etc/sysctl.d/90-glidex.conf`: `net.ipv4.ip_forward=1` (NAT) and, for
//!   OVS-DPDK, `vm.nr_hugepages`. Each setting records the value it had
//!   before glidex (`# glidex-previous: key=value`), so the uninstaller can
//!   put it back. Re-running the installer keeps the *original* value.
//! - `/etc/modules-load.d/glidex.conf`: `vfio-pci` for DPDK NIC uplinks.

use std::collections::BTreeMap;
use std::path::PathBuf;

pub const SYSCTL_DROPIN: &str = "/etc/sysctl.d/90-glidex.conf";
pub const MODULES_DROPIN: &str = "/etc/modules-load.d/glidex.conf";
pub const IP_FORWARD: &str = "net.ipv4.ip_forward";
pub const NR_HUGEPAGES: &str = "vm.nr_hugepages";
const PREVIOUS: &str = "# glidex-previous: ";

/// Hugepage memory (MiB): 4 GiB for OVS-DPDK's mempools plus 8 GiB for
/// hugepage-backed vhost-user guests. At MTU 9000 OVS allocates a second,
/// fixed 262144-mbuf mempool of about 2.5 GiB next to the ~0.8 GiB one for
/// MTU 1500; a 4 GiB pool ran out as soon as a second guest started.
/// Counted in MiB, not pages: the default hugepage size is 2 MiB on x86_64
/// and 4K-page aarch64 kernels, 512 MiB on 64K-page ones.
pub const DEFAULT_HUGEPAGE_MIB: u64 = 12288;
/// Below this the pool can't hold OVS's jumbo-frame mempools (about
/// 3.3 GiB at MTU 9000) and a few guests; the installer warns.
pub const JUMBO_HUGEPAGE_MIB: u64 = 6144;
/// DPDK socket memory ceiling (MiB), enough to pre-allocate both mempools.
pub const MAX_SOCKET_MEM_MB: u64 = 4096;
/// Below this OVS-DPDK's default mempool doesn't fit.
pub const MIN_HUGEPAGE_MIB: u64 = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    pub key: String,
    pub value: String,
    /// Value before glidex changed it; `None` if unknown.
    pub previous: Option<String>,
}

/// `/proc/sys/net/ipv4/ip_forward` for `net.ipv4.ip_forward`.
pub fn proc_path(key: &str) -> PathBuf {
    PathBuf::from(format!("/proc/sys/{}", key.replace('.', "/")))
}

pub fn render(settings: &[Setting]) -> String {
    let mut s = String::from(
        "# Managed by glidex-install; removed (and previous values restored)\n\
         # by `glidex-install uninstall`.\n",
    );
    for st in settings {
        if let Some(prev) = &st.previous {
            s.push_str(&format!("{}{}={}\n", PREVIOUS, st.key, prev));
        }
        s.push_str(&format!("{} = {}\n", st.key, st.value));
    }
    s
}

pub fn parse(contents: &str) -> Vec<Setting> {
    let mut previous: BTreeMap<String, String> = BTreeMap::new();
    let mut out = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix(PREVIOUS) {
            if let Some((k, v)) = rest.split_once('=') {
                previous.insert(k.trim().to_string(), v.trim().to_string());
            }
        } else if !line.is_empty()
            && !line.starts_with('#')
            && let Some((k, v)) = line.split_once('=')
        {
            let key = k.trim().to_string();
            out.push(Setting {
                previous: previous.get(&key).cloned(),
                key,
                value: v.trim().to_string(),
            });
        }
    }
    out
}

/// Combine an existing drop-in with the settings wanted now. Previous
/// values come from the existing file when it has one for the key (so a
/// re-run never records glidex's own value as "previous"), else from the
/// live value. Settings only in the existing file are kept.
pub fn merge(
    existing: Option<&str>,
    wanted: &[(&str, String)],
    current: impl Fn(&str) -> Option<String>,
) -> Vec<Setting> {
    let mut settings = existing.map(parse).unwrap_or_default();
    for (key, value) in wanted {
        match settings.iter_mut().find(|s| s.key == *key) {
            Some(s) => s.value = value.clone(),
            None => settings.push(Setting {
                key: key.to_string(),
                value: value.clone(),
                previous: current(key),
            }),
        }
    }
    settings
}

/// Hugepages of `page_kib` to reserve given total RAM: the default pool,
/// capped at a third of RAM, never lowering what's already reserved.
pub fn hugepages_for(mem_total_kb: u64, already_reserved: u64, page_kib: u64) -> u64 {
    let want = (DEFAULT_HUGEPAGE_MIB * 1024).div_ceil(page_kib);
    let third = mem_total_kb / 3 / page_kib;
    want.min(third).max(already_reserved)
}

/// MiB held by `pages` hugepages of `page_kib`.
pub fn pool_mib(pages: u64, page_kib: u64) -> u64 {
    pages * page_kib / 1024
}

/// DPDK socket memory (MiB) for a hugepage pool of `pool_mib`: half the
/// pool, up to [`MAX_SOCKET_MEM_MB`], in whole pages; the rest stays free
/// for guests.
pub fn socket_mem_mb(pool_mib: u64, page_kib: u64) -> u64 {
    let page_mib = (page_kib / 1024).max(1);
    let mb = (pool_mib / 2).min(MAX_SOCKET_MEM_MB);
    (mb / page_mib * page_mib).max(page_mib)
}

/// Uninstall: which settings to restore now, and which to keep in the
/// drop-in. Hugepages are kept while OVS-DPDK stays configured (it would
/// fail to start without them).
pub fn split_for_uninstall(
    settings: &[Setting],
    keep_hugepages: bool,
) -> (Vec<Setting>, Vec<Setting>) {
    settings
        .iter()
        .cloned()
        .partition(|s| !(keep_hugepages && s.key == NR_HUGEPAGES))
}

/// `--release-hugepages`: the hugepage count to go back to (the value
/// before glidex reserved them, else 0) and the drop-in's other settings.
/// `None` when the drop-in reserves none.
pub fn release_hugepages(settings: &[Setting]) -> (Option<String>, Vec<Setting>) {
    let (hugepages, rest): (Vec<Setting>, Vec<Setting>) = settings
        .iter()
        .cloned()
        .partition(|s| s.key == NR_HUGEPAGES);
    let value = hugepages
        .first()
        .map(|s| s.previous.clone().unwrap_or_else(|| "0".into()));
    (value, rest)
}

pub fn mem_total_kb(meminfo: &str) -> Option<u64> {
    meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_and_parse_round_trip() {
        let settings = vec![
            Setting {
                key: IP_FORWARD.into(),
                value: "1".into(),
                previous: Some("0".into()),
            },
            Setting {
                key: NR_HUGEPAGES.into(),
                value: "2048".into(),
                previous: Some("0".into()),
            },
        ];
        let text = render(&settings);
        assert!(
            text.contains("# glidex-previous: net.ipv4.ip_forward=0\nnet.ipv4.ip_forward = 1\n")
        );
        assert_eq!(parse(&text), settings);
    }

    #[test]
    fn rerun_keeps_the_original_previous_value() {
        // First install recorded ip_forward's original 0; it's 1 now because of glidex.
        let first = render(&[Setting {
            key: IP_FORWARD.into(),
            value: "1".into(),
            previous: Some("0".into()),
        }]);
        let merged = merge(
            Some(&first),
            &[(IP_FORWARD, "1".into()), (NR_HUGEPAGES, "2048".into())],
            |k| {
                Some(if k == IP_FORWARD {
                    "1".into()
                } else {
                    "0".into()
                })
            },
        );
        assert_eq!(
            merged[0].previous.as_deref(),
            Some("0"),
            "not glidex's own 1"
        );
        assert_eq!(
            merged[1],
            Setting {
                key: NR_HUGEPAGES.into(),
                value: "2048".into(),
                previous: Some("0".into())
            }
        );
        // A kernel-profile re-run keeps the earlier hugepage setting.
        let second = render(&merged);
        let again = merge(Some(&second), &[(IP_FORWARD, "1".into())], |_| None);
        assert!(again.iter().any(|s| s.key == NR_HUGEPAGES));
    }

    #[test]
    fn hugepage_sizing() {
        assert_eq!(
            hugepages_for(64 * 1024 * 1024, 0, 2048),
            6144,
            "64 GiB host: 12 GiB of hugepages"
        );
        assert_eq!(
            hugepages_for(31_293 * 1024, 0, 2048),
            5215,
            "31 GiB host: capped at a third"
        );
        assert_eq!(
            hugepages_for(4 * 1024 * 1024, 0, 2048),
            682,
            "4 GiB host: capped at a third"
        );
        assert_eq!(
            hugepages_for(64 * 1024 * 1024, 8192, 2048),
            8192,
            "never lower an existing reservation"
        );
        // A 64K-page aarch64 kernel: 512 MiB pages, the same 12 GiB.
        assert_eq!(hugepages_for(64 * 1024 * 1024, 0, 524_288), 24);
        assert_eq!(pool_mib(24, 524_288), 12288);
        assert_eq!(pool_mib(6144, 2048), 12288);
        assert_eq!(socket_mem_mb(12288, 2048), 4096);
        assert_eq!(socket_mem_mb(10430, 2048), 4096);
        assert_eq!(socket_mem_mb(2048, 2048), 1024);
        assert_eq!(socket_mem_mb(12288, 524_288), 4096);
        assert_eq!(socket_mem_mb(2560, 524_288), 1024, "whole 512 MiB pages");
        assert_eq!(
            mem_total_kb("MemTotal:       42082304 kB\nMemFree: 1 kB\n"),
            Some(42_082_304)
        );
        assert_eq!(
            proc_path(IP_FORWARD),
            PathBuf::from("/proc/sys/net/ipv4/ip_forward")
        );
    }

    #[test]
    fn released_hugepages_go_back_to_their_previous_value() {
        let setting = |key: &str, value: &str, previous: Option<&str>| Setting {
            key: key.into(),
            value: value.into(),
            previous: previous.map(String::from),
        };
        let settings = [
            setting(IP_FORWARD, "1", Some("0")),
            setting(NR_HUGEPAGES, "6144", Some("0")),
        ];
        let (value, rest) = release_hugepages(&settings);
        assert_eq!(value.as_deref(), Some("0"));
        assert_eq!(rest, vec![setting(IP_FORWARD, "1", Some("0"))]);
        // Unknown previous value: none reserved.
        let (value, _) = release_hugepages(&[setting(NR_HUGEPAGES, "2048", None)]);
        assert_eq!(value.as_deref(), Some("0"));
        // Nothing reserved by glidex: nothing to release.
        let (value, rest) = release_hugepages(&[setting(IP_FORWARD, "1", None)]);
        assert_eq!((value, rest.len()), (None, 1));
    }

    #[test]
    fn uninstall_keeps_hugepages_while_ovs_dpdk_stays() {
        let settings = vec![
            Setting {
                key: IP_FORWARD.into(),
                value: "1".into(),
                previous: Some("0".into()),
            },
            Setting {
                key: NR_HUGEPAGES.into(),
                value: "2048".into(),
                previous: Some("0".into()),
            },
        ];
        let (restore, keep) = split_for_uninstall(&settings, true);
        assert_eq!(restore.len(), 1);
        assert_eq!(keep[0].key, NR_HUGEPAGES);
        let (restore, keep) = split_for_uninstall(&settings, false);
        assert_eq!((restore.len(), keep.len()), (2, 0));
    }
}
