//! 1 GiB hugepages reserved for VMs at boot, per NUMA node
//! (spec/22-host-topology.md H37). The installer writes them to a GRUB
//! drop-in (`--vm-hugepages`); the kernel reserves them at the next boot,
//! before memory fragments. Nothing here changes the pool at run time.

use std::collections::BTreeMap;

pub const GRUB_DROPIN: &str = "/etc/default/grub.d/glidex-hugepages.cfg";
/// The first kernel with `hugepages=<node>:<count>`.
pub const MIN_KERNEL: (u32, u32) = (5, 16);

/// 1 GiB pages by NUMA node.
pub type Counts = BTreeMap<u32, u64>;

/// `1G=5:32,7:32`, the value of `--vm-hugepages`.
pub fn parse_arg(v: &str) -> Result<Counts, String> {
    match v.split_once('=') {
        Some(("1G", counts)) => parse_counts(counts),
        Some((size, _)) => Err(format!("page size '{size}': only 1G is reserved this way")),
        None => Err("give 1G=NODE:COUNT[,NODE:COUNT...], or none".into()),
    }
}

/// `5:32,7:32`, as the kernel takes it too.
fn parse_counts(v: &str) -> Result<Counts, String> {
    let mut counts = Counts::new();
    for part in v.split(',') {
        let parsed = part
            .split_once(':')
            .and_then(|(node, n)| Some((node.trim().parse().ok()?, n.trim().parse().ok()?)));
        let Some((node, n)) = parsed else {
            return Err(format!("'{part}' is not NODE:COUNT, e.g. 1G=5:32"));
        };
        if n == 0 {
            return Err(format!(
                "NUMA node {node}: a count of 0; leave the node out (or none for no pages)"
            ));
        }
        if counts.insert(node, n).is_some() {
            return Err(format!("NUMA node {node} is given twice"));
        }
    }
    Ok(counts)
}

/// Whether the host can reserve `counts`: each node there, with more memory
/// than its pages take. `memory_kib` is each NUMA node's memory. How much to
/// reserve is otherwise the operator's.
pub fn check(counts: &Counts, memory_kib: &BTreeMap<u32, u64>) -> Result<(), String> {
    for (node, n) in counts {
        let Some(kib) = memory_kib.get(node) else {
            return Err(format!("this host has no NUMA node {node}"));
        };
        let gib = kib / (1024 * 1024);
        if *n >= gib {
            return Err(format!(
                "NUMA node {node}: {n} pages of 1 GiB, and it has {gib} GiB of memory"
            ));
        }
    }
    Ok(())
}

/// Whether `release` (`uname -r`) takes a count per NUMA node.
pub fn kernel_supports(release: &str) -> bool {
    let mut parts = release
        .split(|c: char| !c.is_ascii_digit())
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= MIN_KERNEL
}

/// `MemTotal` of `/sys/devices/system/node/node<n>/meminfo`, in KiB.
pub fn node_memory_kib(meminfo: &str) -> Option<u64> {
    meminfo
        .lines()
        .find_map(|l| l.split_once("MemTotal:"))
        .and_then(|(_, v)| v.split_whitespace().next()?.parse().ok())
}

/// The drop-in's text. In `GRUB_CMDLINE_LINUX_DEFAULT`, which GRUB puts
/// last: a `hugepages=` with no size of its own, meant for the default size,
/// would count 1 GiB pages if it came after this `hugepagesz=`.
pub fn render_dropin(counts: &Counts) -> String {
    let list: Vec<String> = counts.iter().map(|(k, n)| format!("{k}:{n}")).collect();
    format!(
        "# Managed by glidex-install (--vm-hugepages): 1 GiB pages for VMs, reserved\n\
         # at boot per NUMA node. Remove with `glidex-install --vm-hugepages none`.\n\
         GRUB_CMDLINE_LINUX_DEFAULT=\"$GRUB_CMDLINE_LINUX_DEFAULT hugepagesz=1G hugepages={}\"\n",
        list.join(",")
    )
}

/// The counts a drop-in asks for; `None` when it asks for none that can be
/// read.
pub fn parse_dropin(text: &str) -> Option<Counts> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .find_map(|l| l.split_once("hugepagesz=1G hugepages="))
        .and_then(|(_, v)| {
            let v = v.split(|c: char| c == '"' || c.is_whitespace()).next()?;
            parse_counts(v).ok()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_argument_is_counts_by_numa_node() {
        assert_eq!(
            parse_arg("1G=5:32,7:16").unwrap(),
            [(5, 32), (7, 16)].into()
        );
        for (bad, why) in [
            ("", "give 1G="),
            ("32", "give 1G="),
            ("2M=0:512", "only 1G"),
            ("1G=", "not NODE:COUNT"),
            ("1G=32", "not NODE:COUNT"),
            ("1G=0:-1", "not NODE:COUNT"),
            ("1G=0:4,", "not NODE:COUNT"),
            ("1G=0:0", "count of 0"),
            ("1G=0:4,0:8", "twice"),
        ] {
            let e = parse_arg(bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    #[test]
    fn the_dropin_reads_back() {
        let counts: Counts = [(5, 32), (7, 16)].into();
        let text = render_dropin(&counts);
        assert!(
            text.ends_with(
                "\nGRUB_CMDLINE_LINUX_DEFAULT=\"$GRUB_CMDLINE_LINUX_DEFAULT \
                 hugepagesz=1G hugepages=5:32,7:16\"\n"
            ),
            "{text}"
        );
        assert_eq!(parse_dropin(&text), Some(counts));
        assert_eq!(parse_dropin("# hugepagesz=1G hugepages=5:32\n"), None);
        assert_eq!(parse_dropin("GRUB_TIMEOUT=5\n"), None);
    }

    #[test]
    fn counts_fit_the_hosts_numa_nodes() {
        let gib64 = 64 * 1024 * 1024;
        let memory = [(0, gib64), (1, gib64)].into();
        assert_eq!(check(&[(0, 32), (1, 63)].into(), &memory), Ok(()));
        let e = check(&[(2, 1)].into(), &memory).unwrap_err();
        assert!(e.contains("no NUMA node 2"), "{e}");
        let e = check(&[(1, 64)].into(), &memory).unwrap_err();
        assert!(e.contains("it has 64 GiB"), "{e}");
        assert_eq!(
            node_memory_kib("Node 5 MemTotal:       131939908 kB\nNode 5 MemFree: 1 kB\n"),
            Some(131_939_908)
        );
    }

    #[test]
    fn per_node_counts_need_linux_5_16() {
        for ok in ["5.16.0", "6.8.0-138-generic", "7.0"] {
            assert!(kernel_supports(ok), "{ok}");
        }
        for old in ["5.15.0-91-generic", "4.18.0", ""] {
            assert!(!kernel_supports(old), "{old}");
        }
    }
}
