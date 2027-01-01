//! The NIC's PFC and trust for RoCE (spec §8.7.4, decision 29), with
//! iproute2's `dcb` on each physical port under an uplink.
//!
//! [`observe`] reads a port, [`differences`] compares it with a [`Target`],
//! and [`apply`] changes it. What it changes and how follows mlx5's driver
//! (`en_dcbnl.c`), the NIC this is for:
//! - It has no `apptrust`: the first DSCP mapping makes the port trust DSCP,
//!   and deleting the last goes back to PCP.
//! - It drops a DSCP's old mapping itself when a new one is added, and
//!   deleting that one again fails with `ENOENT`. [`apply`] adds, reads
//!   again, and deletes only what is still there.
//! - After the driver starts, a port that trusts DSCP lists all 64 DSCPs,
//!   the ones never mapped at priority 0.
//! - Changing the PFC priorities stops the link's traffic for a second or
//!   two, and a bond doesn't notice in time to move it. So a bond's members
//!   go one at a time, never the last one that works, and each is set down
//!   for the change, which the bond does notice.
//! - Turning PFC on turns the NIC's link pause off, and turning PFC off
//!   leaves it off. [`apply`] sets it back with `ethtool`, and the NIC then
//!   puts its receive buffers back too.

use crate::OvsError;
use crate::exec::{Cmd, Exec, Output, Program, RecordingExec};
use crate::roce::RoceState;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NET: &str = "/sys/class/net";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// The packet's DSCP gives its priority.
    Dscp,
    /// The VLAN tag's PCP does.
    Pcp,
}

/// An uplink's `roce.dcb` (spec §8.7.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DcbSpec {
    pub trust: Trust,
    /// The lossless priorities, 0-7; PFC goes off on the others.
    #[serde(default)]
    pub pfc: BTreeSet<u8>,
    /// (DSCP, priority), for [`Trust::Dscp`].
    #[serde(default)]
    pub dscp: BTreeSet<(u8, u8)>,
}

impl DcbSpec {
    pub fn validate(&self) -> Result<(), OvsError> {
        if let Some(p) = self.pfc.iter().find(|p| **p > 7) {
            return Err(OvsError::invalid(format!(
                "PFC priority {p} is not between 0 and 7"
            )));
        }
        let mut seen = BTreeSet::new();
        for (dscp, prio) in &self.dscp {
            if *dscp > 63 || *prio > 7 {
                return Err(OvsError::invalid(format!(
                    "DSCP mapping {dscp}:{prio}: a DSCP is 0-63 and a priority 0-7"
                )));
            }
            if !seen.insert(dscp) {
                return Err(OvsError::invalid(format!(
                    "DSCP {dscp} is mapped to two priorities"
                )));
            }
        }
        match self.trust {
            Trust::Dscp if self.dscp.is_empty() => Err(OvsError::invalid(
                "trusting DSCP needs at least one DSCP mapping",
            )),
            Trust::Pcp if !self.dscp.is_empty() => {
                Err(OvsError::invalid("DSCP mappings need trust in DSCP"))
            }
            _ => Ok(()),
        }
    }
}

/// A port's DCB settings, as read; also what `dcb_saved` keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortDcb {
    /// DCBX: the host sets the port, not the NIC's firmware.
    pub host: bool,
    pub cee: bool,
    pub ieee: bool,
    pub pfc: BTreeSet<u8>,
    pub dscp: BTreeSet<(u8, u8)>,
    /// The driver's trust order; `None` when it (or this `dcb`) has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apptrust: Option<Vec<String>>,
    /// Link pause, received and sent; `None` on a NIC without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause: Option<(bool, bool)>,
}

impl PortDcb {
    pub fn trust(&self) -> Trust {
        let dscp = match &self.apptrust {
            Some(order) => order.first().is_some_and(|s| s == "dscp"),
            None => !self.dscp.is_empty(),
        };
        if dscp { Trust::Dscp } else { Trust::Pcp }
    }
}

/// What a port should have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pfc: BTreeSet<u8>,
    dscp: BTreeSet<(u8, u8)>,
    apptrust: Option<Vec<String>>,
    /// Link pause, once no priority has PFC; `None`: as it is.
    pause: Option<(bool, bool)>,
    /// Back to firmware control afterwards, with these versions.
    firmware: Option<(bool, bool)>,
}

impl Target {
    /// `spec` over what the port had before netd changed it.
    pub fn wanted(spec: &DcbSpec, before: &PortDcb) -> Self {
        let mut dscp = spec.dscp.clone();
        if spec.trust == Trust::Dscp {
            let set: BTreeSet<u8> = spec.dscp.iter().map(|(d, _)| *d).collect();
            dscp.extend(before.dscp.iter().filter(|(d, _)| !set.contains(d)));
        }
        let order = match spec.trust {
            Trust::Dscp => "dscp",
            Trust::Pcp => "pcp",
        };
        Self {
            pfc: spec.pfc.clone(),
            dscp,
            apptrust: before.apptrust.as_ref().map(|_| vec![order.to_string()]),
            pause: before.pause.filter(|_| spec.pfc.is_empty()),
            firmware: None,
        }
    }

    /// What the port had before.
    pub fn restored(before: &PortDcb) -> Self {
        Self {
            pfc: before.pfc.clone(),
            dscp: before.dscp.clone(),
            apptrust: before.apptrust.clone(),
            pause: before.pause.filter(|_| before.pfc.is_empty()),
            firmware: (!before.host).then_some((before.cee, before.ieee)),
        }
    }

    fn missing(&self, now: &PortDcb) -> Vec<(u8, u8)> {
        self.dscp.difference(&now.dscp).copied().collect()
    }

    /// Mappings to delete. One at priority 0 that nothing asked for is how
    /// the driver lists a DSCP without a mapping.
    fn stale(&self, now: &PortDcb) -> Vec<(u8, u8)> {
        now.dscp
            .difference(&self.dscp)
            .filter(|(d, prio)| {
                self.dscp.is_empty() || *prio != 0 || self.dscp.iter().any(|(w, _)| w == d)
            })
            .copied()
            .collect()
    }
}

fn list(v: impl IntoIterator<Item = impl std::fmt::Display>) -> String {
    let v: Vec<String> = v.into_iter().map(|x| x.to_string()).collect();
    if v.is_empty() {
        "none".into()
    } else {
        v.join(",")
    }
}

fn pairs(v: &[(u8, u8)]) -> Vec<String> {
    v.iter().map(|(d, p)| format!("{d}:{p}")).collect()
}

/// How `now` differs from `target`, in words; empty when it matches.
pub fn differences(target: &Target, now: &PortDcb) -> Vec<String> {
    let mut out = Vec::new();
    if !now.host {
        out.push("the NIC's firmware controls it, not the host".to_string());
    }
    if target.apptrust.is_some() && target.apptrust != now.apptrust {
        out.push(format!("it trusts {}", list(now.apptrust.iter().flatten())));
    }
    let (missing, stale) = (target.missing(now), target.stale(now));
    if !missing.is_empty() {
        out.push(format!("no DSCP mapping {}", list(pairs(&missing))));
    }
    // A changed mapping shows as missing already.
    let extra: Vec<_> = stale
        .into_iter()
        .filter(|(d, _)| !missing.iter().any(|(m, _)| m == d))
        .collect();
    if !extra.is_empty() {
        out.push(format!("extra DSCP mapping {}", list(pairs(&extra))));
    }
    if target.pfc != now.pfc {
        out.push(format!(
            "PFC is on for {}, not {}",
            list(&now.pfc),
            list(&target.pfc)
        ));
    }
    if target.pause.is_some() && target.pause != now.pause {
        out.push("link pause isn't as it was before PFC".to_string());
    }
    out
}

fn dcb<S: AsRef<str>>(args: &[S]) -> Cmd {
    Cmd::new(Program::Dcb, args.iter().map(|a| a.as_ref().to_string()))
}

/// `dcb -j <what> show dev <port>`; unreadable output is an error, not an
/// empty port, which netd would record as what to restore.
fn show(exec: &dyn Exec, what: &str, port: &str) -> Result<Value, OvsError> {
    let cmd = dcb(&["-j", what, "show", "dev", port]);
    let out = exec.check(&cmd)?;
    serde_json::from_slice(&out.stdout)
        .map_err(|e| OvsError::Io(format!("{}: unreadable output: {e}", cmd.display())))
}

/// Link pause, received and sent; `None` when the NIC has none. Anything
/// else unreadable is an error: PFC would turn it off for good.
fn pause(exec: &dyn Exec, port: &str) -> Result<Option<(bool, bool)>, OvsError> {
    let cmd = Cmd::new(Program::Ethtool, ["--json", "-a", port]);
    let out = exec.run(&cmd)?;
    if out.status != 0 && String::from_utf8_lossy(&out.stderr).contains("not supported") {
        return Ok(None);
    }
    let out = exec.check(&cmd)?;
    let on = |v: &Value, k: &str| v.get(0)?.get(k)?.as_bool();
    serde_json::from_slice::<Value>(&out.stdout)
        .ok()
        .and_then(|v| Some((on(&v, "rx")?, on(&v, "tx")?)))
        .map(Some)
        .ok_or_else(|| OvsError::Io(format!("{}: unexpected output", cmd.display())))
}

fn driver(exec: &dyn Exec, port: &str) -> Option<String> {
    exec.link_name(&Path::new(NET).join(port).join("device/driver"))
}

/// Read a port. A driver whose trust netd can't set is `Unsupported`.
pub fn observe(exec: &dyn Exec, port: &str) -> Result<PortDcb, OvsError> {
    let odd = |what: &str| OvsError::Io(format!("dcb {what} show dev {port}: unexpected output"));
    let dcbx = show(exec, "dcbx", port)?;
    let flag = |k: &str| dcbx.get(k).and_then(Value::as_bool) == Some(true);
    let pfc = show(exec, "pfc", port)?
        .get("prio_pfc")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 8)
        .and_then(|a| a.iter().map(Value::as_bool).collect::<Option<Vec<_>>>())
        .ok_or_else(|| odd("pfc"))?;
    let app = show(exec, "app", port)?;
    let mut dscp = BTreeSet::new();
    if let Some(entries) = app.get("dscp_prio") {
        let small = |v: Option<&Value>| v?.as_u64().and_then(|n| u8::try_from(n).ok());
        for e in entries.as_array().ok_or_else(|| odd("app"))? {
            match (small(e.get(0)), small(e.get(1))) {
                (Some(d), Some(p)) => dscp.insert((d, p)),
                _ => return Err(odd("app")),
            };
        }
    }
    // It fails on a driver without it, and on a `dcb` that is too old.
    let apptrust = show(exec, "apptrust", port).ok().and_then(|v| {
        let order = v.get("order")?.as_array()?;
        order
            .iter()
            .map(|s| s.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
    });
    if apptrust.is_none() && driver(exec, port).as_deref() != Some("mlx5_core") {
        return Err(OvsError::Unsupported {
            missing: vec![format!(
                "setting which priority field {port} trusts (driver {})",
                driver(exec, port).unwrap_or_else(|| "unknown".into())
            )],
        });
    }
    Ok(PortDcb {
        host: flag("host"),
        cee: flag("cee"),
        ieee: flag("ieee"),
        pfc: (0u8..8).filter(|p| pfc[usize::from(*p)]).collect(),
        dscp,
        apptrust,
        pause: pause(exec, port)?,
    })
}

/// The physical ports under `ifname`: itself, a bond's members, the ones
/// under a bridge. Not VFs, whose port is the PF's.
pub fn physical_ports(exec: &dyn Exec, ifname: &str) -> Vec<String> {
    let mut found = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut todo = vec![ifname.to_string()];
    while let Some(dev) = todo.pop() {
        if !seen.insert(dev.clone()) {
            continue;
        }
        let names = exec.list_dir(&Path::new(NET).join(&dev));
        let lower: Vec<String> = names
            .iter()
            .filter_map(|n| n.strip_prefix("lower_"))
            .map(str::to_string)
            .collect();
        if lower.is_empty() {
            let device = Path::new(NET).join(&dev).join("device");
            if names.iter().any(|n| n == "device")
                && !exec.list_dir(&device).iter().any(|n| n == "physfn")
            {
                found.insert(dev);
            }
        }
        todo.extend(lower);
    }
    found.into_iter().collect()
}

fn attr(exec: &dyn Exec, path: PathBuf) -> Option<String> {
    exec.read_file(&path).ok().map(|s| s.trim().to_string())
}

/// The bond a port is a member of.
fn bond_of(exec: &dyn Exec, port: &str) -> Option<String> {
    let dev = Path::new(NET).join(port);
    attr(exec, dev.join("bonding_slave/mii_status"))?;
    exec.link_name(&dev.join("master"))
}

/// Whether a port carries traffic: it has a link, and in an LACP bond the
/// switch has it in the bond's active group.
fn works(exec: &dyn Exec, port: &str) -> bool {
    let dev = Path::new(NET).join(port);
    let Some(bond) = bond_of(exec, port) else {
        return attr(exec, dev.join("carrier")).as_deref() == Some("1");
    };
    let member = |name: &str| attr(exec, dev.join("bonding_slave").join(name));
    if member("mii_status").as_deref() != Some("up") {
        return false;
    }
    let of_bond = |name: &str| attr(exec, Path::new(NET).join(&bond).join("bonding").join(name));
    if !of_bond("mode").is_some_and(|m| m.starts_with("802.3ad")) {
        return true;
    }
    // Collecting and distributing.
    member("ad_actor_oper_port_state")
        .and_then(|s| s.parse::<u16>().ok())
        .is_some_and(|s| s & 0x30 == 0x30)
        && member("ad_aggregator_id").is_some_and(|id| of_bond("ad_aggregator") == Some(id))
}

/// Why `port`'s link can't be taken down now: it is the only member of its
/// bond that works.
fn only_working_member(exec: &dyn Exec, port: &str) -> Option<String> {
    let bond = bond_of(exec, port)?;
    if !works(exec, port) {
        return None;
    }
    let members = attr(exec, Path::new(NET).join(&bond).join("bonding/slaves"))?;
    let others: Vec<&str> = members.split_whitespace().filter(|m| *m != port).collect();
    (!others.is_empty() && !others.iter().any(|m| works(exec, m))).then(|| {
        format!(
            "PFC not changed: that takes the link down, and it is the only working member of {bond}"
        )
    })
}

/// How long to wait for a link that a PFC change took down.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Before the first look: the link takes a moment to go down.
    pub settle: Duration,
    pub every: Duration,
    /// Looks before giving up.
    pub tries: u32,
    /// Between looks at whether the bond has seen a member go down.
    pub poll: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            settle: Duration::from_secs(2),
            every: Duration::from_secs(1),
            tries: 28,
            poll: Duration::from_millis(50),
        }
    }
}

/// Whether `port` works again, seen three times in a row.
fn wait_back(exec: &dyn Exec, port: &str, t: &Timing) -> bool {
    std::thread::sleep(t.settle);
    let mut good = 0;
    for _ in 0..t.tries {
        good = if works(exec, port) { good + 1 } else { 0 };
        if good == 3 {
            return true;
        }
        std::thread::sleep(t.every);
    }
    false
}

/// What [`apply`] did to one port.
#[derive(Debug, Default)]
pub struct Outcome {
    /// The commands that ran.
    pub done: Vec<String>,
    /// Why it isn't, or may not be, as wanted.
    pub error: Option<String>,
    /// The PFC priorities changed, so the link went down.
    pub flapped: bool,
    /// The link didn't come back: leave the other ports alone.
    pub down: bool,
    /// The port was set down for the change and isn't up again.
    pub link_out: bool,
}

/// Bring `port` to `target`; a bond member is out of use meanwhile. PFC isn't
/// changed when `hold_pfc` says why.
pub fn apply(
    exec: &dyn Exec,
    port: &str,
    target: &Target,
    now: PortDcb,
    hold_pfc: Option<String>,
    timing: &Timing,
) -> Outcome {
    let mut out = Outcome::default();
    if let Err(e) = try_apply(exec, port, target, now, hold_pfc, timing, &mut out) {
        out.error = Some(e);
    }
    out
}

/// Whether [`apply`] changes what stops `port`'s traffic for a second or two:
/// its PFC priorities or its trust.
pub fn stops_traffic(target: &Target, now: &PortDcb) -> bool {
    target.pfc != now.pfc
        || target.dscp.is_empty() != now.dscp.is_empty()
        || (target.apptrust.is_some() && target.apptrust != now.apptrust)
}

/// Whether `port` can be taken out of its bond's use for a change: the bond
/// watches its links, and another member works.
fn can_take_out(exec: &dyn Exec, port: &str) -> bool {
    let Some(bond) = bond_of(exec, port) else {
        return false;
    };
    let of_bond = |name: &str| attr(exec, Path::new(NET).join(&bond).join("bonding").join(name));
    of_bond("miimon").is_some_and(|ms| ms != "0")
        && works(exec, port)
        && of_bond("slaves")
            .is_some_and(|all| all.split_whitespace().any(|m| m != port && works(exec, m)))
}

fn set_link(port: &str, to: &str) -> Cmd {
    Cmd::new(Program::Ip, ["link", "set", "dev", port, to])
}

/// Bring back a bond member that [`apply`] took out and netd then stopped.
pub fn link_up(exec: &dyn Exec, port: &str) -> Result<String, OvsError> {
    let cmd = set_link(port, "up");
    exec.check(&cmd)?;
    Ok(cmd.display())
}

/// Looks at the bond, [`Timing::poll`] apart, until it has seen that a
/// member is down.
const OUT_TRIES: u32 = 40;

fn try_apply(
    exec: &dyn Exec,
    port: &str,
    target: &Target,
    now: PortDcb,
    hold_pfc: Option<String>,
    timing: &Timing,
    out: &mut Outcome,
) -> Result<(), String> {
    let hold_pfc = if now.pfc == target.pfc {
        None
    } else {
        hold_pfc.or_else(|| only_working_member(exec, port))
    };
    let worked = works(exec, port);
    // The bond moves the traffic to the other members before the change
    // stops it here.
    if hold_pfc.is_none() && stops_traffic(target, &now) && can_take_out(exec, port) {
        let cmd = set_link(port, "down");
        exec.check(&cmd).map_err(|e| e.to_string())?;
        out.done.push(cmd.display());
        out.link_out = true;
        for _ in 0..OUT_TRIES {
            if !works(exec, port) {
                break;
            }
            std::thread::sleep(timing.poll);
        }
    }
    let changed = change(exec, port, target, now, hold_pfc, out);
    if out.link_out {
        match link_up(exec, port) {
            Ok(cmd) => {
                out.done.push(cmd);
                out.link_out = false;
            }
            Err(e) => {
                out.down = true;
                return Err(format!(
                    "its link was taken down for the change, and bringing it up failed: {e}"
                ));
            }
        }
    } else if !out.flapped {
        return changed;
    }
    if worked && !wait_back(exec, port, timing) {
        out.down = true;
        return Err("its link didn't come back after PFC was changed".into());
    }
    changed
}

/// The changes themselves. `hold_pfc` is why PFC can't be changed now; the
/// rest still is.
fn change(
    exec: &dyn Exec,
    port: &str,
    target: &Target,
    mut now: PortDcb,
    hold_pfc: Option<String>,
    out: &mut Outcome,
) -> Result<(), String> {
    let run = |out: &mut Outcome, cmd: Cmd| -> Result<(), String> {
        exec.check(&cmd).map_err(|e| e.to_string())?;
        out.done.push(cmd.display());
        Ok(())
    };
    if !now.host {
        // mlx5 keeps exactly the versions it is given.
        let mut args = vec!["dcbx", "set", "dev", port, "host"];
        args.extend(now.cee.then_some("cee"));
        args.extend(now.ieee.then_some("ieee"));
        run(out, dcb(&args))?;
    }
    if let Some(order) = target.apptrust.as_ref()
        && now.apptrust.as_ref() != Some(order)
    {
        let mut args = vec!["apptrust", "set", "dev", port, "order"];
        args.extend(order.iter().map(String::as_str));
        run(out, dcb(&args))?;
    }
    let app = |verb: &str, entries: &[(u8, u8)]| {
        let mut args: Vec<String> = ["app", verb, "dev", port, "dscp-prio"]
            .map(String::from)
            .into();
        args.extend(pairs(entries));
        dcb(&args)
    };
    let missing = target.missing(&now);
    if !missing.is_empty() {
        run(out, app("add", &missing))?;
        now = observe(exec, port).map_err(|e| e.to_string())?;
    }
    let stale = target.stale(&now);
    if !stale.is_empty() {
        run(out, app("del", &stale))?;
    }
    if now.pfc != target.pfc {
        if let Some(why) = hold_pfc {
            return Err(why);
        }
        let mut args: Vec<String> = ["pfc", "set", "dev", port, "prio-pfc"]
            .map(String::from)
            .into();
        args.extend((0u8..8).map(|p| {
            let on = if target.pfc.contains(&p) { "on" } else { "off" };
            format!("{p}:{on}")
        }));
        out.flapped = true;
        run(out, dcb(&args))?;
    }
    if let Some((rx, tx)) = target.pause {
        let now = observe(exec, port).map_err(|e| e.to_string())?;
        if now.pause != target.pause {
            let on = |b: bool| if b { "on" } else { "off" };
            let args = ["-A", port, "rx", on(rx), "tx", on(tx)];
            run(out, Cmd::new(Program::Ethtool, args))?;
        }
    }
    let left = differences(target, &observe(exec, port).map_err(|e| e.to_string())?);
    if !left.is_empty() {
        return Err(format!("set, but it didn't stay: {}", left.join("; ")));
    }
    if let Some((cee, ieee)) = target.firmware {
        if driver(exec, port).as_deref() == Some("mlx5_core") {
            // The driver takes only mode 0 for this, which `dcb` can't send.
            run(out, Cmd::new(Program::MlnxQos, ["-i", port, "-d", "fw"]))?;
        } else {
            let mut args = vec!["dcbx", "set", "dev", port];
            args.extend(cee.then_some("cee"));
            args.extend(ieee.then_some("ieee"));
            if args.len() > 4 {
                run(out, dcb(&args))?;
            }
        }
    }
    Ok(())
}

/// The priorities the switch has PFC on for, from the IEEE DCBX PFC TLV
/// (802.1Q's OUI, subtype 11) that `lldpd` got on `port`; `None` without
/// `lldpd` or the TLV.
pub fn switch_pfc(exec: &dyn Exec, port: &str) -> Option<BTreeSet<u8>> {
    let cmd = Cmd::new(Program::Lldpctl, ["-f", "json", port]).timeout(Duration::from_secs(5));
    let out = exec.check(&cmd).ok()?;
    let enabled = pfc_tlv(&serde_json::from_slice(&out.stdout).ok()?)?;
    Some((0u8..8).filter(|p| enabled & (1 << p) != 0).collect())
}

/// `lldpctl` prints one TLV as an object and several as a list, so look for
/// it anywhere in the port's output.
fn pfc_tlv(v: &Value) -> Option<u8> {
    match v {
        Value::Array(a) => a.iter().find_map(pfc_tlv),
        Value::Object(o) => {
            let text = |k: &str| o.get(k).and_then(Value::as_str);
            if text("oui").is_some_and(|s| s.eq_ignore_ascii_case("00,80,C2"))
                && text("subtype") == Some("11")
            {
                return u8::from_str_radix(text("value")?.split(',').nth(1)?.trim(), 16).ok();
            }
            o.values().find_map(pfc_tlv)
        }
        _ => None,
    }
}

/// One physical port's DCB side as it is (spec §8.7.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortReport {
    pub port: String,
    pub state: RoceState,
    /// Why it isn't `ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What it has now; `None` when it can't be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<Trust>,
    #[serde(default)]
    pub pfc: BTreeSet<u8>,
    /// The priorities the switch has PFC on for; `None`: unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_pfc: Option<BTreeSet<u8>>,
}

/// How `port` is against `spec`; changes nothing. `before` is what it had
/// before netd changed it, `error` why the last pass couldn't.
pub fn report(
    exec: &dyn Exec,
    port: &str,
    spec: &DcbSpec,
    before: Option<&PortDcb>,
    error: Option<&str>,
) -> PortReport {
    let mut r = PortReport {
        port: port.to_string(),
        state: RoceState::Missing,
        detail: None,
        host_mode: None,
        trust: None,
        pfc: BTreeSet::new(),
        switch_pfc: switch_pfc(exec, port),
    };
    match observe(exec, port) {
        Err(e) => r.detail = Some(e.to_string()),
        Ok(now) => {
            let diff = differences(&Target::wanted(spec, before.unwrap_or(&now)), &now);
            if diff.is_empty() {
                r.state = RoceState::Ok;
            } else {
                r.detail = Some(match error {
                    Some(e) => e.to_string(),
                    None => format!("being set: {}", diff.join("; ")),
                });
            }
            r.host_mode = Some(now.host);
            r.trust = Some(now.trust());
            r.pfc = now.pfc;
        }
    }
    r
}

/// What to warn about on the uplink's ports, the same thing on several once.
pub fn warnings(ifname: &str, tagged: bool, spec: &DcbSpec, ports: &[PortReport]) -> Vec<String> {
    let mut by_text: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for p in ports {
        if p.state != RoceState::Ok {
            by_text
                .entry(p.detail.clone().unwrap_or_default())
                .or_default()
                .push(&p.port);
        }
        if let Some(on) = &p.switch_pfc {
            let off: Vec<_> = spec.pfc.difference(on).collect();
            if !off.is_empty() {
                by_text
                    .entry(format!(
                        "the switch doesn't have PFC on for priority {}: RoCE isn't lossless until it does",
                        list(off)
                    ))
                    .or_default()
                    .push(&p.port);
            }
        }
    }
    let mut out: Vec<String> = by_text
        .into_iter()
        .map(|(text, ports)| format!("PFC and trust on {}: {text}", ports.join(", ")))
        .collect();
    if ports.is_empty() {
        out.push(format!("PFC and trust: no physical port under {ifname}"));
    }
    if spec.trust == Trust::Pcp && !tagged {
        out.push(format!(
            "{ifname} is untagged, so there is no PCP to trust: RoCE there needs trust in DSCP"
        ));
    }
    let unmapped: Vec<_> = spec
        .pfc
        .iter()
        .filter(|p| spec.trust == Trust::Dscp && !spec.dscp.iter().any(|(_, to)| to == *p))
        .collect();
    if !unmapped.is_empty() {
        out.push(format!(
            "PFC is on for priority {}, but no DSCP is mapped to it",
            list(unmapped)
        ));
    }
    out
}

/// Test double: mlx5 ports as their driver behaves (`en_dcbnl.c`), over a
/// [`RecordingExec`] for everything else.
pub struct FakeMlx5 {
    pub rest: Arc<RecordingExec>,
    ports: Mutex<BTreeMap<String, FakePort>>,
    bond: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FakePort {
    pub host: bool,
    pub pfc: u8,
    /// The NIC's table, and the entries the kernel lists.
    pub map: BTreeMap<u8, u8>,
    pub listed: BTreeSet<(u8, u8)>,
    pub trusts_dscp: bool,
    /// Link pause, received and sent.
    pub pause: (bool, bool),
    /// Times the link went down.
    pub flaps: u32,
    /// Times a change stopped traffic that another bond member could have
    /// carried.
    pub stalls: u32,
    /// Set down with `ip link`.
    pub admin_down: bool,
    /// Looks at the link until it is back; `u32::MAX` never.
    pub down_for: u32,
    /// `down_for` after the next flap.
    pub comes_back_after: u32,
}

impl FakePort {
    fn works(&self) -> bool {
        self.down_for == 0 && !self.admin_down
    }
}

impl FakeMlx5 {
    /// Ports in host mode with PCP trust and no PFC; members of LACP bond
    /// `bond`, if given, else each on its own.
    pub fn new(ports: &[&str], bond: Option<&str>) -> Self {
        Self::over(Arc::default(), ports, bond)
    }

    /// The same, with `rest` answering everything else.
    pub fn over(rest: Arc<RecordingExec>, ports: &[&str], bond: Option<&str>) -> Self {
        for p in ports {
            let dev = format!("{NET}/{p}");
            rest.file(&dev, "").file(&format!("{dev}/device/x"), "");
            rest.link(&format!("{dev}/device/driver"), "mlx5_core");
            if let Some(b) = bond {
                rest.link(&format!("{dev}/master"), b);
                rest.link(&format!("{NET}/{b}/lower_{p}"), p);
            }
        }
        if let Some(b) = bond {
            let of_bond = |name: &str, v: &str| {
                rest.file(&format!("{NET}/{b}/bonding/{name}"), v);
            };
            of_bond("mode", "802.3ad 4\n");
            of_bond("miimon", "100\n");
            of_bond("ad_aggregator", "2\n");
            of_bond("slaves", &format!("{}\n", ports.join(" ")));
        }
        let port = FakePort {
            host: true,
            pause: (true, true),
            comes_back_after: 3,
            ..Default::default()
        };
        Self {
            rest,
            ports: Mutex::new(
                ports
                    .iter()
                    .map(|p| (p.to_string(), port.clone()))
                    .collect(),
            ),
            bond: bond.map(str::to_string),
        }
    }

    pub fn port(&self, name: &str) -> FakePort {
        self.ports.lock().unwrap()[name].clone()
    }

    pub fn change(&self, name: &str, f: impl FnOnce(&mut FakePort)) {
        f(self.ports.lock().unwrap().get_mut(name).unwrap());
    }

    /// The driver starts again: the NIC keeps its settings, and a port that
    /// trusts DSCP now lists all 64.
    pub fn restart_driver(&self) {
        for p in self.ports.lock().unwrap().values_mut() {
            p.listed.clear();
            if p.trusts_dscp {
                p.listed = (0..64)
                    .map(|d| (d, p.map.get(&d).copied().unwrap_or(0)))
                    .collect();
            }
        }
    }

    /// The commands that changed a port.
    pub fn changes(&self) -> Vec<String> {
        let mut calls = self.rest.calls();
        calls.retain(|c| {
            (c.starts_with("dcb ") && !c.contains(" show "))
                || c.contains("mlnx_qos")
                || c.contains("ethtool -A")
                || c.starts_with("ip link set dev ")
        });
        calls
    }

    fn dcb(&self, args: &[&str]) -> Result<String, String> {
        let mut ports = self.ports.lock().unwrap();
        let of = |name: &str| format!("Cannot find device \"{name}\"");
        match args {
            ["-j", what, "show", "dev", port] => {
                let p = ports.get(*port).ok_or_else(|| of(port))?;
                Ok(match *what {
                    "dcbx" if p.host => r#"{"host":true,"cee":true,"ieee":true}"#.into(),
                    "dcbx" => r#"{"cee":true,"ieee":true}"#.into(),
                    "pfc" => {
                        let on: Vec<bool> = (0..8).map(|i| p.pfc & (1 << i) != 0).collect();
                        format!(
                            r#"{{"pfc_cap":8,"macsec_bypass":false,"delay":7,"prio_pfc":{on:?}}}"#
                        )
                    }
                    "app" if p.listed.is_empty() => "{}".into(),
                    // dcb 6.1 prints `[26,3]` and 7.0 `[26,3," "]`: some of
                    // each here, so both are read.
                    "app" => {
                        let entry = |(d, x): &(u8, u8)| match d % 2 {
                            0 => format!(r#"[{d},{x}," "]"#),
                            _ => format!("[{d},{x}]"),
                        };
                        let all: Vec<String> = p.listed.iter().map(entry).collect();
                        format!(r#"{{"dscp_prio":[{}]}}"#, all.join(","))
                    }
                    _ => return Err("Attribute not found: Success".into()),
                })
            }
            ["dcbx", "set", "dev", port, mode @ ..] => {
                let p = ports.get_mut(*port).ok_or_else(|| of(port))?;
                if !mode.contains(&"host") {
                    return Err("dcbx set: refused".into());
                }
                p.host = true;
                Ok(String::new())
            }
            ["app", verb, "dev", port, "dscp-prio", entries @ ..] => {
                let moves =
                    self.bond.is_some() && ports.iter().any(|(n, p)| n != port && p.works());
                let p = ports.get_mut(*port).ok_or_else(|| of(port))?;
                let (trusted, worked) = (p.trusts_dscp, p.works());
                for e in entries {
                    let (d, x) = e.split_once(':').unwrap();
                    let (d, x): (u8, u8) = (d.parse().unwrap(), x.parse().unwrap());
                    let had = p.map.get(&d).copied().unwrap_or(0);
                    match *verb {
                        "add" => {
                            p.trusts_dscp = true;
                            p.map.insert(d, x);
                            p.listed.remove(&(d, had));
                            p.listed.insert((d, x));
                        }
                        "del" => {
                            if had != x || !p.listed.remove(&(d, x)) {
                                return Err("RTNETLINK answers: No such file or directory".into());
                            }
                            p.map.remove(&d);
                            p.trusts_dscp = !p.listed.is_empty();
                        }
                        other => panic!("dcb app {other}"),
                    }
                }
                p.stalls += u32::from(moves && worked && trusted != p.trusts_dscp);
                Ok(String::new())
            }
            ["pfc", "set", "dev", port, "prio-pfc", prios @ ..] => {
                let others_work = ports.iter().any(|(n, p)| n != port && p.works());
                let alone = ports.len() == 1 || self.bond.is_none();
                let p = ports.get_mut(*port).ok_or_else(|| of(port))?;
                let mut on = p.pfc;
                for e in prios {
                    let (prio, v) = e.split_once(':').unwrap();
                    let bit = 1u8 << prio.parse::<u8>().unwrap();
                    on = if v == "on" { on | bit } else { on & !bit };
                }
                if on != p.pfc {
                    assert!(
                        alone || others_work || !p.works(),
                        "took the bond's last link down"
                    );
                    p.pfc = on;
                    if on != 0 {
                        p.pause = (false, false);
                    }
                    if !p.admin_down {
                        p.stalls += u32::from(!alone && others_work && p.works());
                        p.flaps += 1;
                        p.down_for = p.comes_back_after;
                    }
                }
                Ok(String::new())
            }
            other => panic!("dcb {other:?}"),
        }
    }
}

impl Exec for FakeMlx5 {
    fn run(&self, cmd: &Cmd) -> Result<Output, OvsError> {
        let out = self.rest.run(cmd)?;
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        match cmd.program {
            Program::Dcb => Ok(match self.dcb(&args) {
                Ok(s) => Output::ok(s),
                Err(e) => Output::failed(1, e),
            }),
            Program::MlnxQos => {
                self.change(args[1], |p| p.host = args[3] != "fw");
                Ok(out)
            }
            Program::Ip if out.status == 0 => {
                if let ["link", "set", "dev", port, to] = args[..]
                    && let Some(p) = self.ports.lock().unwrap().get_mut(port)
                {
                    if to == "down" {
                        p.admin_down = true;
                    } else if std::mem::take(&mut p.admin_down) {
                        p.flaps += 1;
                        p.down_for = p.comes_back_after;
                    }
                }
                Ok(out)
            }
            Program::Ethtool if args[0] == "-A" => {
                self.change(args[1], |p| {
                    assert_eq!(p.pfc, 0, "PFC and link pause together");
                    p.pause = (args[3] == "on", args[5] == "on");
                });
                Ok(out)
            }
            Program::Ethtool => {
                let (rx, tx) = self.port(args[2]).pause;
                Ok(Output::ok(format!(
                    r#"[ {{"ifname": "{}", "autonegotiate": false, "rx": {rx}, "tx": {tx}}} ]"#,
                    args[2]
                )))
            }
            // Not installed, unless a test says otherwise.
            Program::Lldpctl if out == Output::default() => {
                Err(OvsError::Io("lldpctl: No such file or directory".into()))
            }
            _ => Ok(out),
        }
    }

    fn read_file(&self, path: &Path) -> Result<String, OvsError> {
        let mut ports = self.ports.lock().unwrap();
        for (name, p) in ports.iter_mut() {
            let Ok(rest) = path.strip_prefix(Path::new(NET).join(name)) else {
                continue;
            };
            let up = p.works();
            return match (rest.to_str().unwrap(), &self.bond) {
                ("carrier", _) | ("bonding_slave/mii_status", Some(_)) => {
                    if !up && !p.admin_down && p.down_for != u32::MAX {
                        p.down_for -= 1;
                    }
                    Ok(match (rest.starts_with("carrier"), up) {
                        (true, up) => u8::from(up).to_string(),
                        (false, true) => "up\n".into(),
                        (false, false) => "down\n".into(),
                    })
                }
                ("bonding_slave/ad_actor_oper_port_state", Some(_)) => Ok("63\n".into()),
                ("bonding_slave/ad_aggregator_id", Some(_)) => Ok("2\n".into()),
                _ => Err(OvsError::Io(format!("{}: not found", path.display()))),
            };
        }
        drop(ports);
        self.rest.read_file(path)
    }

    fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), OvsError> {
        self.rest.write_file(path, data)
    }
    fn remove_file(&self, path: &Path) -> Result<(), OvsError> {
        self.rest.remove_file(path)
    }
    fn create_dir(&self, path: &Path, mode: u32) -> Result<(), OvsError> {
        self.rest.create_dir(path, mode)
    }
    fn exists(&self, path: &Path) -> bool {
        self.rest.exists(path)
    }
    fn list_dir(&self, path: &Path) -> Vec<String> {
        self.rest.list_dir(path)
    }
    fn link_name(&self, path: &Path) -> Option<String> {
        self.rest.link_name(path)
    }
    fn read_link(&self, path: &Path) -> Option<String> {
        self.rest.read_link(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Timing = Timing {
        settle: Duration::ZERO,
        every: Duration::ZERO,
        tries: 20,
        poll: Duration::ZERO,
    };

    fn spec(pfc: &[u8], dscp: &[(u8, u8)]) -> DcbSpec {
        DcbSpec {
            trust: if dscp.is_empty() {
                Trust::Pcp
            } else {
                Trust::Dscp
            },
            pfc: pfc.iter().copied().collect(),
            dscp: dscp.iter().copied().collect(),
        }
    }

    fn set(nic: &FakeMlx5, port: &str, target: &Target) -> Outcome {
        apply(nic, port, target, observe(nic, port).unwrap(), None, &NOW)
    }

    #[test]
    fn settings_that_mean_nothing_are_refused() {
        assert!(spec(&[3], &[(26, 3)]).validate().is_ok());
        assert!(spec(&[3], &[]).validate().is_ok());
        for bad in [
            spec(&[8], &[(26, 3)]),
            spec(&[3], &[(64, 3)]),
            spec(&[3], &[(26, 8)]),
            spec(&[3], &[(26, 3), (26, 4)]),
            DcbSpec {
                trust: Trust::Dscp,
                ..spec(&[3], &[])
            },
            DcbSpec {
                trust: Trust::Pcp,
                ..spec(&[3], &[(26, 3)])
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        let json = r#"{"trust":"dscp","pfc":[3],"dscp":[[26,3]]}"#;
        let s: DcbSpec = serde_json::from_str(json).unwrap();
        assert_eq!(s, spec(&[3], &[(26, 3)]));
        assert_eq!(serde_json::to_string(&s).unwrap(), json);
    }

    #[test]
    fn a_port_is_set_and_put_back() {
        let nic = FakeMlx5::new(&["p0"], None);
        nic.change("p0", |p| p.host = false);
        let before = observe(&nic, "p0").unwrap();
        let want = Target::wanted(&spec(&[3], &[(26, 3), (48, 6)]), &before);
        let out = set(&nic, "p0", &want);
        assert_eq!(out.error, None);
        assert_eq!(
            nic.changes(),
            [
                "dcb dcbx set dev p0 host cee ieee",
                "dcb app add dev p0 dscp-prio 26:3 48:6",
                "dcb pfc set dev p0 prio-pfc 0:off 1:off 2:off 3:on 4:off 5:off 6:off 7:off",
            ]
        );
        assert!(out.flapped && nic.port("p0").trusts_dscp);
        assert_eq!(nic.port("p0").pause, (false, false));
        // All 64 listed after a driver restart is the same thing.
        nic.restart_driver();
        let now = observe(&nic, "p0").unwrap();
        assert_eq!(now.dscp.len(), 64);
        assert_eq!(differences(&want, &now), Vec::<String>::new());

        let out = set(&nic, "p0", &Target::restored(&before));
        assert_eq!(out.error, None);
        assert_eq!(
            out.done[out.done.len() - 2..],
            ["ethtool -A p0 rx on tx on", "mlnx_qos -i p0 -d fw"]
        );
        assert_eq!(observe(&nic, "p0").unwrap(), before);
        assert!(!nic.port("p0").trusts_dscp);
    }

    #[test]
    fn link_pause_that_can_t_be_read_stops_pfc() {
        let nic = FakeMlx5::new(&["p0"], None);
        let read = |stderr: &str| {
            let exec = RecordingExec::default();
            exec.set("ethtool --json -a p0", Output::failed(1, stderr));
            pause(&exec, "p0")
        };
        assert_eq!(
            read("netlink error: Operation not supported").unwrap(),
            None
        );
        assert!(read("bad command line argument(s)").is_err());
        assert_eq!(pause(&nic, "p0").unwrap(), Some((true, true)));
    }

    #[test]
    fn a_changed_mapping_goes_through_and_the_host_s_own_stay() {
        let nic = FakeMlx5::new(&["p0"], None);
        nic.change("p0", |p| {
            p.trusts_dscp = true;
            p.map = [(10, 1), (26, 5)].into();
            p.listed = [(10, 1), (26, 5)].into();
        });
        let before = observe(&nic, "p0").unwrap();
        let out = set(&nic, "p0", &Target::wanted(&spec(&[], &[(26, 3)]), &before));
        assert_eq!(out.error, None);
        assert!(!out.flapped, "PFC was right already");
        assert_eq!(nic.port("p0").map, [(10, 1), (26, 3)].into());
        // Then another DSCP: 26 goes back to the host's own.
        set(&nic, "p0", &Target::wanted(&spec(&[], &[(27, 3)]), &before));
        assert_eq!(nic.port("p0").map, [(10, 1), (26, 5), (27, 3)].into());
    }

    #[test]
    fn a_bond_keeps_a_working_member() {
        let nic = FakeMlx5::new(&["p0", "p1"], Some("bond0"));
        assert_eq!(physical_ports(&nic, "bond0"), ["p0", "p1"]);
        nic.rest.link(&format!("{NET}/br0/lower_bond0"), "bond0");
        assert_eq!(physical_ports(&nic, "br0"), ["p0", "p1"]);
        let want = |p: &str| Target::wanted(&spec(&[3], &[(26, 3)]), &observe(&nic, p).unwrap());
        // p1 is down: p0 gets everything but PFC, and p1 all of it.
        nic.change("p1", |p| p.down_for = u32::MAX);
        let out = set(&nic, "p0", &want("p0"));
        assert!(out.error.unwrap().contains("only working member of bond0"));
        assert!(!out.flapped && nic.port("p0").trusts_dscp);
        let out = set(&nic, "p1", &want("p1"));
        assert_eq!((out.error, out.down), (None, false));

        // p1 is back, and carries p0's traffic while p0 changes.
        nic.change("p1", |p| p.down_for = 0);
        let (stalls, n) = (nic.port("p0").stalls, nic.changes().len());
        let out = set(&nic, "p0", &want("p0"));
        assert_eq!((out.error, out.link_out), (None, false));
        assert_eq!(nic.port("p0").stalls, stalls);
        assert_eq!(
            nic.changes()[n..],
            [
                "ip link set dev p0 down",
                "dcb pfc set dev p0 prio-pfc 0:off 1:off 2:off 3:on 4:off 5:off 6:off 7:off",
                "ip link set dev p0 up",
            ]
        );
        // A bond that doesn't watch its links would keep using it.
        let miimon = |ms: &str| {
            let _ = nic.rest.file(&format!("{NET}/bond0/bonding/miimon"), ms);
            nic.change("p0", |p| p.pfc = 0);
        };
        miimon("0\n");
        let out = set(&nic, "p0", &want("p0"));
        assert!(!out.done.iter().any(|c| c.starts_with("ip ")), "{out:?}");
        miimon("100\n");

        // p0's link then doesn't come back.
        nic.change("p0", |p| p.comes_back_after = u32::MAX);
        let out = set(&nic, "p0", &want("p0"));
        assert!(out.down && out.error.unwrap().contains("didn't come back"));
    }

    #[test]
    fn vfs_and_other_drivers_are_left_alone() {
        let nic = FakeMlx5::new(&["p0"], None);
        nic.rest.file(&format!("{NET}/p0/device/physfn/x"), "");
        assert!(physical_ports(&nic, "p0").is_empty());
        nic.rest.link(&format!("{NET}/p0/device/driver"), "ixgbe");
        let e = observe(&nic, "p0").unwrap_err();
        assert!(matches!(e, OvsError::Unsupported { .. }), "{e}");
    }

    #[test]
    fn the_switch_s_pfc_is_read_from_lldp() {
        let nic = FakeMlx5::new(&["p0"], None);
        assert_eq!(switch_pfc(&nic, "p0"), None, "no lldpd");
        let tlv = |sub: &str, value: &str| {
            format!(r#"{{"oui":"00,80,C2","subtype":"{sub}","len":"2","value":"{value}"}}"#)
        };
        let show = |tlvs: &str| {
            nic.rest.set(
                "lldpctl -f json p0",
                Output::ok(format!(
                    r#"{{"lldp":{{"interface":{{"p0":{{"unknown-tlvs":{{"unknown-tlv":{tlvs}}}}}}}}}}}"#
                )),
            );
            switch_pfc(&nic, "p0")
        };
        assert_eq!(show(&tlv("11", "08,00")), Some(BTreeSet::new()));
        let two = format!("[{},{}]", tlv("9", "00,01"), tlv("11", "08,48"));
        assert_eq!(show(&two), Some([3, 6].into()));
        assert_eq!(show(&tlv("9", "00,01")), None);
    }

    #[test]
    fn warnings_name_what_keeps_roce_from_being_lossless() {
        let nic = FakeMlx5::new(&["p0", "p1"], Some("bond0"));
        for p in ["p0", "p1"] {
            nic.rest.set(
                &format!("lldpctl -f json {p}"),
                Output::ok(r#"{"oui":"00,80,C2","subtype":"11","value":"08,00"}"#),
            );
        }
        let s = spec(&[3], &[(26, 3)]);
        let read = || ["p0", "p1"].map(|p| report(&nic, p, &s, None, None));
        let w = warnings("bond0", false, &s, &read());
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].starts_with("PFC and trust on p0, p1: being set: no DSCP mapping 26:3"));
        assert!(w[1].contains("the switch doesn't have PFC on for priority 3"));
        for p in ["p0", "p1"] {
            let out = set(&nic, p, &Target::wanted(&s, &observe(&nic, p).unwrap()));
            assert_eq!(out.error, None);
        }
        let r = read();
        assert_eq!((r[0].state, r[0].trust), (RoceState::Ok, Some(Trust::Dscp)));
        assert_eq!(warnings("bond0", false, &s, &r).len(), 1);
        assert!(warnings("bond0", false, &spec(&[3], &[]), &r)[1].contains("untagged"));
        assert!(warnings("bond0", false, &spec(&[3], &[(26, 4)]), &r)[1].contains("no DSCP"));
        assert!(warnings("br0", true, &s, &[])[0].contains("no physical port"));
    }

    /// Any run of settings, with driver restarts and changes by others in
    /// between, ends as asked, and clearing them gives the port back as it
    /// was.
    #[test]
    fn random_settings_end_as_asked_and_go_back() {
        // xorshift64: the same runs each time.
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..500 {
            let nic = FakeMlx5::new(&["p0", "p1"], Some("bond0"));
            for _ in 0..rnd(4) {
                let (d, x) = (rnd(64) as u8, rnd(8) as u8);
                nic.run(&dcb(&[
                    "app",
                    "add",
                    "dev",
                    "p0",
                    "dscp-prio",
                    &format!("{d}:{x}"),
                ]))
                .unwrap();
            }
            nic.change("p0", |p| {
                p.pfc = (rnd(2) * rnd(256)) as u8;
                p.pause = (p.pfc == 0 && rnd(2) == 0, p.pfc == 0 && rnd(2) == 0);
                p.host = rnd(2) == 0;
            });
            if rnd(2) == 0 {
                nic.restart_driver();
            }
            let first = nic.port("p0");
            let before = observe(&nic, "p0").unwrap();
            for _ in 0..rnd(5) {
                let dscp: BTreeMap<u8, u8> =
                    (0..rnd(5)).map(|_| (rnd(64) as u8, rnd(8) as u8)).collect();
                let pfc: Vec<u8> = (0..rnd(3)).map(|_| rnd(8) as u8).collect();
                let s = spec(&pfc, &dscp.clone().into_iter().collect::<Vec<_>>());
                s.validate().unwrap();
                let out = set(&nic, "p0", &Target::wanted(&s, &before));
                assert_eq!(out.error, None);
                let now = nic.port("p0");
                assert_eq!(now.trusts_dscp, !dscp.is_empty());
                for (d, x) in &dscp {
                    assert_eq!(now.map.get(d).copied().unwrap_or(0), *x);
                }
                assert_eq!(
                    (0u8..8)
                        .filter(|p| now.pfc & (1 << p) != 0)
                        .collect::<BTreeSet<_>>(),
                    s.pfc
                );
                // Again changes nothing.
                assert_eq!(set(&nic, "p0", &Target::wanted(&s, &before)).done.len(), 0);
                match rnd(4) {
                    0 => nic.restart_driver(),
                    1 => nic.change("p0", |p| {
                        p.pfc = rnd(256) as u8;
                        p.pause = (false, false);
                    }),
                    2 => nic.change("p0", |p| p.host = false),
                    _ => {}
                }
            }
            let out = set(&nic, "p0", &Target::restored(&before));
            assert_eq!(out.error, None);
            let last = nic.port("p0");
            assert_eq!((last.stalls, last.admin_down), (first.stalls, false));
            let used = |p: &FakePort| -> BTreeMap<u8, u8> {
                p.map
                    .iter()
                    .filter(|(_, x)| **x != 0)
                    .map(|(d, x)| (*d, *x))
                    .collect()
            };
            assert_eq!(
                (
                    used(&last),
                    last.pfc,
                    last.pause,
                    last.trusts_dscp,
                    last.host
                ),
                (
                    used(&first),
                    first.pfc,
                    first.pause,
                    first.trusts_dscp,
                    first.host
                )
            );
        }
    }
}
