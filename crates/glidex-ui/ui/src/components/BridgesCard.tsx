import { useCallback, useEffect, useState } from "react";
import * as api from "../api";
import type { BridgeRecord, Datapath, DcbTrust, EntityRef, RoceSpec, UplinkKind, UplinkResult } from "../types";
import { datapathLabel, formatTimestamp, uplinkKindLabel } from "../types";
import { useAllowed } from "../nodes";
import ConfirmDialog from "./ConfirmDialog";
import Modal from "./Modal";
import { Badge, ErrorBanner, errorMessage, inputClass, primaryButton, secondaryButton, selectClass } from "./ui";

/** Commit a moved address once the API still answers through the new path
 * (09-networking.md §8.5): netd rolls it back by itself otherwise. On another
 * node, the commit itself crosses the node link to its moved address
 * (spec/28-host-page.md §5). */
async function commitWhenReachable(r: UplinkResult, node?: string): Promise<string> {
  if (r.phase !== "UPLINK_PHASE_PENDING_COMMIT" || !r.record.pending) return "Added.";
  // Fresh request through the API: if it answers, the host is reachable.
  if (!node) await api.healthCheck();
  await api.commitUplink(r.record.spec.bridge, r.record.spec.name, r.record.pending.token, node);
  return "The host's address moved to the bridge and was committed.";
}

/** `RoceSpec` as the form has it: the PFC and DSCP lists are text. */
interface RoceForm {
  address: string;
  subnet: string;
  adopt: boolean;
  /** Set the NIC's PFC and trust. */
  nic: boolean;
  trust: DcbTrust;
  pfc: string;
  dscp: string;
}

const noRoce: RoceForm = { address: "", subnet: "", adopt: false, nic: false, trust: "DCB_TRUST_DSCP", pfc: "3", dscp: "26:3" };

function roceForm(s?: RoceSpec): RoceForm {
  if (!s) return noRoce;
  const form = { ...noRoce, address: s.address, subnet: s.subnet, adopt: !!s.adopt };
  if (!s.dcb) return form;
  return {
    ...form,
    nic: true,
    trust: s.dcb.trust,
    pfc: (s.dcb.pfc ?? []).join(","),
    // The API leaves zeros out.
    dscp: (s.dcb.dscp ?? []).map((m) => `${m.dscp ?? 0}:${m.priority ?? 0}`).join(","),
  };
}

/** What the form asks for, or `null` while it isn't complete. */
function roceSpec(f: RoceForm): RoceSpec | null {
  if (!f.address || !f.subnet) return null;
  const spec: RoceSpec = { address: f.address, subnet: f.subnet, adopt: f.adopt };
  if (!f.nic) return spec;
  const list = (text: string) => text.split(",").map((t) => t.trim()).filter(Boolean);
  const pfc = list(f.pfc);
  const dscp = f.trust === "DCB_TRUST_DSCP" ? list(f.dscp) : [];
  if (!pfc.every((p) => /^[0-7]$/.test(p)) || !dscp.every((m) => /^\d{1,2}:[0-7]$/.test(m))) return null;
  if (f.trust === "DCB_TRUST_DSCP" && !dscp.length) return null;
  const mappings = dscp.map((m) => m.split(":").map(Number)).map(([d, priority]) => ({ dscp: d, priority }));
  return { ...spec, dcb: { trust: f.trust, pfc: pfc.map(Number), dscp: mappings } };
}

/** The NIC's PFC and trust (09-networking.md §8.7.4). */
function DcbFields({ value, onChange }: { value: RoceForm; onChange: (v: RoceForm) => void }) {
  return (
    <div className="space-y-2">
      <label className="flex items-start gap-2">
        <input type="checkbox" className="mt-1" checked={value.nic} onChange={(e) => onChange({ ...value, nic: e.target.checked })} />
        <span>
          Set priority flow control (PFC) on the NIC.
          <span className="block text-xs text-gray-500">
            The switch must use the same settings. A change of the lossless priorities takes the NIC's link down for a moment, a bond's NICs one at a time.
          </span>
        </span>
      </label>
      {value.nic && (
        <div className="grid grid-cols-3 gap-3 pl-6">
          <div>
            <label htmlFor="roce-pfc" className="block text-xs text-gray-500">
              Lossless priorities
            </label>
            <input id="roce-pfc" className={inputClass} value={value.pfc} placeholder="3" onChange={(e) => onChange({ ...value, pfc: e.target.value })} />
          </div>
          <div>
            <label htmlFor="roce-trust" className="block text-xs text-gray-500">
              Priority comes from
            </label>
            <select id="roce-trust" className={selectClass} value={value.trust} onChange={(e) => onChange({ ...value, trust: e.target.value as DcbTrust })}>
              <option value="DCB_TRUST_DSCP">DSCP</option>
              <option value="DCB_TRUST_PCP">VLAN tag (PCP)</option>
            </select>
          </div>
          {value.trust === "DCB_TRUST_DSCP" && (
            <div>
              <label htmlFor="roce-dscp" className="block text-xs text-gray-500">
                DSCP:priority
              </label>
              <input id="roce-dscp" className={inputClass} value={value.dscp} placeholder="26:3,48:6" onChange={(e) => onChange({ ...value, dscp: e.target.value })} />
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/** A RoCE address, its subnet, whether to take over one set by hand, and the NIC's PFC. */
function RoceFields({ value, onChange }: { value: RoceForm; onChange: (v: RoceForm) => void }) {
  return (
    <div className="space-y-3">
      <div className="grid grid-cols-2 gap-3">
        <div>
          <label htmlFor="roce-address" className="block text-xs text-gray-500">
            This host's RoCE address
          </label>
          <input id="roce-address" className={inputClass} value={value.address} placeholder="192.0.2.10" onChange={(e) => onChange({ ...value, address: e.target.value.trim() })} />
        </div>
        <div>
          <label htmlFor="roce-subnet" className="block text-xs text-gray-500">
            Subnet of the hosts' RoCE addresses
          </label>
          <input id="roce-subnet" className={inputClass} value={value.subnet} placeholder="192.0.2.0/24" onChange={(e) => onChange({ ...value, subnet: e.target.value.trim() })} />
        </div>
      </div>
      <p className="text-xs text-gray-500">
        Use an address that nothing else has. It carries RDMA only: TCP and ping to it are unreliable. The cluster's other nodes with an address in this subnet become its peers.
      </p>
      <label className="flex items-start gap-2">
        <input type="checkbox" className="mt-1" checked={value.adopt} onChange={(e) => onChange({ ...value, adopt: e.target.checked })} />
        <span>
          Take over this address and neighbour entries set by hand.
          <span className="block text-xs text-gray-500">Remove them from the host's own network configuration first, or they come back at the next boot.</span>
        </span>
      </label>
      <DcbFields value={value} onChange={onChange} />
    </div>
  );
}

/** Set, change or turn off RoCE on an uplink that is there. */
function RoceDialog({ u, node, onClose, onDone }: { u: UplinkResult; node?: string; onClose: () => void; onDone: () => void }) {
  const spec = u.record.spec;
  const [roce, setRoce] = useState(roceForm(spec.roce));
  const wanted = roceSpec(roce);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const save = async (to?: RoceSpec) => {
    setBusy(true);
    setError(null);
    try {
      // The same uplink, so that only `roce` changes.
      const same = { name: spec.name, migrate_ip: !!spec.migrate_ip, confirm: false, accept_dhcp: !!u.record.accept_dhcp };
      const kind = { kind: spec.kind, ifname: spec.ifname, xdp_mode: spec.xdp_mode, n_rxq: spec.n_rxq } as UplinkKind;
      await api.addUplink(spec.bridge, { ...same, ...kind, roce: to }, node);
      onDone();
      onClose();
    } catch (e) {
      setError(errorMessage(e));
      setBusy(false);
    }
  };
  return (
    <Modal title={`RoCE on ${spec.name}`} onClose={busy ? () => {} : onClose}>
      <div className="space-y-4 text-sm">
        <ErrorBanner error={error} onDismiss={() => setError(null)} />
        <RoceFields value={roce} onChange={setRoce} />
        <div className="flex justify-end gap-2">
          {spec.roce && (
            <button className="mr-auto text-red-600 hover:underline disabled:opacity-50" disabled={busy} onClick={() => save()}>
              Turn off RoCE
            </button>
          )}
          <button className={secondaryButton} onClick={onClose} disabled={busy}>
            Cancel
          </button>
          <button className={primaryButton} onClick={() => wanted && save(wanted)} disabled={busy || !wanted}>
            {busy ? "Saving…" : "Save"}
          </button>
        </div>
      </div>
    </Modal>
  );
}

const priorities = (p?: number[]) => (p?.length ? p.join(",") : "none");

function UplinkRow({
  u,
  node,
  canChange,
  canRemove,
  onChanged,
}: {
  u: UplinkResult;
  node?: string;
  canChange: boolean;
  canRemove: boolean;
  onChanged: () => void;
}) {
  const [editingRoce, setEditingRoce] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [removing, setRemoving] = useState(false);
  const r = u.record;
  const nic = r.spec.ifname ?? r.spec.pci;
  const live = u.live ?? {};
  const held = r.boot_rollback;
  const reapply = async () => {
    setBusy(true);
    setError(null);
    try {
      await commitWhenReachable(await api.reapplyUplink(r.spec.bridge, r.spec.name, node), node);
      onChanged();
    } catch (e) {
      setError(`${errorMessage(e)} (if the address had moved, netd puts it back within a minute)`);
    } finally {
      setBusy(false);
    }
  };
  return (
    <li className="py-1">
      <span className="font-mono">{r.spec.name}</span> <span className="text-gray-500">({uplinkKindLabel(r.spec.kind)}{nic && nic !== r.spec.name ? ` ${nic}` : ""})</span>{" "}
      {held ? (
        <Badge kind="denied">held off the bridge</Badge>
      ) : u.phase === "UPLINK_PHASE_PENDING_COMMIT" ? (
        <Badge kind="warn">waiting for commit</Badge>
      ) : (
        <Badge kind={live.error ? "denied" : "ok"}>{live.error ? "error" : (live.link_state ?? "active")}</Badge>
      )}
      {r.spec.migrate_ip && <span className="text-xs text-gray-500"> · carries the host's address</span>}
      {u.roce && (
        <p className="text-xs text-gray-600" data-testid="roce">
          RoCE <span className="font-mono">{u.roce.address}</span>
          {u.roce.gid_v2 === undefined ? "" : ` (GID ${u.roce.gid_v2})`} · {(u.roce.peers ?? []).filter((p) => p.state === "ROCE_STATE_OK").length} of{" "}
          {(u.roce.peers ?? []).length} peers set up
        </p>
      )}
      {(u.roce?.dcb ?? []).map((p) => (
        <p key={p.port} className="text-xs text-gray-600" data-testid="roce-port">
          <span className="font-mono">{p.port}</span> PFC {priorities(p.pfc)} · trusts {p.trust === "DCB_TRUST_DSCP" ? "DSCP" : "PCP"} · switch PFC{" "}
          {p.switch_pfc ? priorities(p.switch_pfc.priorities) : "unknown"}
        </p>
      ))}
      {held && (
        <p className="text-xs text-red-700 mt-1">
          At start {formatTimestamp(held.at)} it was rolled back so the host stayed reachable: {held.reason}. Fix the cause, then re-apply.
        </p>
      )}
      {live.error && <p className="text-xs text-red-700">{live.error}</p>}
      {(live.warnings ?? []).map((w) => (
        <p key={w} className="text-xs text-amber-700">
          {w}
        </p>
      ))}
      {error && <p className="text-xs text-red-700">{error}</p>}
      {(canChange || canRemove) && (
        <span className="ml-2 space-x-3 text-xs">
          {canRemove && held && (
            <button className="text-sky-700 hover:underline disabled:opacity-50" disabled={busy} onClick={reapply}>
              {busy ? "Re-applying…" : "Re-apply"}
            </button>
          )}
          {canChange && !held && u.phase !== "UPLINK_PHASE_PENDING_COMMIT" && r.spec.kind !== "UPLINK_KIND_DPDK" && (
            <button className="text-sky-700 hover:underline" onClick={() => setEditingRoce(true)}>
              RoCE…
            </button>
          )}
          {canRemove && (
            <button className="text-red-600 hover:underline" onClick={() => setRemoving(true)}>
              Remove
            </button>
          )}
        </span>
      )}
      {editingRoce && <RoceDialog u={u} node={node} onClose={() => setEditingRoce(false)} onDone={onChanged} />}
      {removing && (
        <ConfirmDialog
          title={`Remove uplink ${r.spec.name}`}
          consequence={r.spec.migrate_ip ? "The NIC leaves the bridge and gets the host's address back. Networks on this bridge lose their way out." : "The NIC leaves the bridge."}
          actionLabel="Remove"
          onConfirm={async () => {
            await api.deleteUplink(r.spec.bridge, r.spec.name, node);
            onChanged();
          }}
          onClose={() => setRemoving(false)}
        />
      )}
    </li>
  );
}

/** Add a NIC to a bridge, optionally moving the host's address onto it. */
function AddUplinkDialog({ bridge, node, onClose, onDone }: { bridge: string; node?: string; onClose: () => void; onDone: () => void }) {
  const [kind, setKind] = useState<UplinkKind["kind"]>("UPLINK_KIND_KERNEL");
  const [nic, setNic] = useState("");
  const [port, setPort] = useState("");
  const [migrate, setMigrate] = useState(false);
  const [acceptDhcp, setAcceptDhcp] = useState(false);
  const [withRoce, setWithRoce] = useState(false);
  const [roce, setRoce] = useState(noRoce);
  const [step, setStep] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState<string | null>(null);

  const useRoce = withRoce && kind !== "UPLINK_KIND_DPDK";
  const add = async () => {
    setError(null);
    setStep(migrate ? "Moving the host's address to the bridge and checking the gateway…" : "Adding…");
    try {
      const name = kind === "UPLINK_KIND_DPDK" ? port : nic;
      const k: UplinkKind = kind === "UPLINK_KIND_DPDK" ? { kind, pci: nic } : { kind, ifname: nic };
      const r = await api.addUplink(bridge, { name, migrate_ip: migrate, confirm: migrate, accept_dhcp: acceptDhcp, roce: useRoce ? (roceSpec(roce) ?? undefined) : undefined, ...k }, node);
      setStep("Checking the host still answers through the bridge, then committing…");
      setDone(await commitWhenReachable(r, node));
      onDone();
    } catch (e) {
      setError(`${errorMessage(e)}${migrate ? " — if the address had moved, netd put it back (or does within a minute)." : ""}`);
    } finally {
      setStep(null);
    }
  };

  return (
    <Modal title={`Add an uplink to ${bridge}`} onClose={step ? () => {} : onClose}>
      {done ? (
        <div className="space-y-4 text-sm">
          <p className="text-green-700">{done}</p>
          <div className="flex justify-end">
            <button className={primaryButton} onClick={onClose}>
              Done
            </button>
          </div>
        </div>
      ) : (
        <div className="space-y-4 text-sm">
          <ErrorBanner error={error} onDismiss={() => setError(null)} />
          <div className="grid grid-cols-2 gap-3">
            <div>
              <label htmlFor="uplink-kind" className="block text-xs text-gray-500">
                Attach as
              </label>
              <select id="uplink-kind" className={selectClass} value={kind} onChange={(e) => setKind(e.target.value as typeof kind)}>
                <option value="UPLINK_KIND_KERNEL">Kernel NIC</option>
                <option value="UPLINK_KIND_AFXDP">AF_XDP (userspace bridge)</option>
                <option value="UPLINK_KIND_DPDK">DPDK (userspace bridge, takes the NIC from the kernel)</option>
              </select>
            </div>
            <div>
              <label htmlFor="uplink-nic" className="block text-xs text-gray-500">
                {kind === "UPLINK_KIND_DPDK" ? "PCI address" : "Interface"}
              </label>
              <input id="uplink-nic" className={inputClass} value={nic} placeholder={kind === "UPLINK_KIND_DPDK" ? "0000:41:00.0" : "eno1"} onChange={(e) => setNic(e.target.value.trim())} />
            </div>
            {kind === "UPLINK_KIND_DPDK" && (
              <div>
                <label className="block text-xs text-gray-500">Port name</label>
                <input aria-label="Port name" className={inputClass} value={port} placeholder="up0" onChange={(e) => setPort(e.target.value.trim())} />
              </div>
            )}
          </div>
          {kind !== "UPLINK_KIND_DPDK" && (
            <label className="flex items-start gap-2">
              <input type="checkbox" className="mt-1" checked={migrate} onChange={(e) => setMigrate(e.target.checked)} />
              <span>
                The host uses this NIC: move its address and routes to the bridge.
                <span className="block text-xs text-gray-500">
                  glidex checks the default gateway still answers, then waits for this page to confirm; if either fails, the NIC gets its address back
                  within a minute. After a reboot it is moved again the same way, and rolled back if the gateway doesn't answer.
                </span>
              </span>
            </label>
          )}
          {migrate && (
            <label className="flex items-start gap-2">
              <input type="checkbox" className="mt-1" checked={acceptDhcp} onChange={(e) => setAcceptDhcp(e.target.checked)} />
              <span>
                If the address comes from DHCP, move it anyway.
                <span className="block text-xs text-amber-700">The DHCP client stays on the NIC: the address may be lost when its lease ends. Prefer a static address.</span>
              </span>
            </label>
          )}
          {kind !== "UPLINK_KIND_DPDK" && (
            <label className="flex items-start gap-2">
              <input type="checkbox" className="mt-1" checked={withRoce} onChange={(e) => setWithRoce(e.target.checked)} />
              <span>Carry RoCE between the cluster's hosts on this NIC.</span>
            </label>
          )}
          {useRoce && <RoceFields value={roce} onChange={setRoce} />}
          {step && <p className="text-sky-700">{step}</p>}
          <div className="flex justify-end gap-2">
            <button className={secondaryButton} onClick={onClose} disabled={!!step}>
              Cancel
            </button>
            <button className={primaryButton} onClick={add} disabled={!!step || !nic || (kind === "UPLINK_KIND_DPDK" && !port) || (useRoce && !roceSpec(roce))}>
              Add uplink
            </button>
          </div>
        </div>
      )}
    </Modal>
  );
}

/** A host's glidex bridges and their uplinks (09-networking.md §8): `node`'s
 * (spec/28-host-page.md W2), else the host serving the UI. `host` is what
 * the actions are checked on (`hostOf`). */
export default function BridgesCard({
  bridges,
  node,
  host = { type: "Host" },
  onChanged,
}: {
  bridges: BridgeRecord[];
  node?: string;
  host?: EntityRef;
  onChanged: () => void;
}) {
  const [uplinks, setUplinks] = useState<Record<string, UplinkResult[]>>({});
  const [adding, setAdding] = useState<string | null>(null);
  const [newBridge, setNewBridge] = useState(false);
  const [name, setName] = useState("gxbr-up");
  const [datapath, setDatapath] = useState<Datapath>("DATAPATH_SYSTEM");
  const [error, setError] = useState<string | null>(null);
  const allowed = useAllowed(["createBridge", "ensureUplink", "deleteUplink"], [host]);
  const [canBridge, canUplink, canRemove] = ["createBridge", "ensureUplink", "deleteUplink"].map((a) => !!allowed?.(host, a));

  const load = useCallback(async () => {
    const out: Record<string, UplinkResult[]> = {};
    await Promise.all(
      bridges.map(async (b) => {
        out[b.spec.name] = await api.listUplinks(b.spec.name, node).catch(() => []);
      }),
    );
    setUplinks(out);
  }, [bridges, node]);
  useEffect(() => {
    load();
  }, [load]);
  const changed = () => {
    load();
    onChanged();
  };

  return (
    <div className="bg-white rounded-xl shadow-xs border border-gray-200 p-4 text-sm">
      <div className="flex items-center justify-between mb-2">
        <h2 className="font-medium text-gray-700">glidex bridges</h2>
        {canBridge && (
          <button className="text-sky-700 hover:underline" onClick={() => setNewBridge(true)}>
            + New bridge
          </button>
        )}
      </div>
      <ErrorBanner error={error} onDismiss={() => setError(null)} />
      {bridges.length === 0 && <p className="text-gray-500">No glidex bridges yet.</p>}
      <ul className="divide-y divide-gray-100">
        {bridges.map((b) => (
          <li key={b.spec.name} className="py-2">
            <div className="flex items-center justify-between">
              <span>
                <span className="font-mono">{b.spec.name}</span>{" "}
                <span className="text-gray-500">
                  ({datapathLabel(b.spec.datapath)}
                  {b.live ? `, ${b.live.ports?.length ?? 0} ports` : ", missing on host"})
                </span>
              </span>
              {canUplink && (
                <button className="text-sky-700 hover:underline text-xs" onClick={() => setAdding(b.spec.name)}>
                  Add uplink…
                </button>
              )}
            </div>
            {(uplinks[b.spec.name] ?? []).length > 0 && (
              <ul className="ml-4 mt-1">
                {uplinks[b.spec.name].map((u) => (
                  <UplinkRow key={u.record.spec.name} u={u} node={node} canChange={canUplink} canRemove={canRemove} onChanged={changed} />
                ))}
              </ul>
            )}
          </li>
        ))}
      </ul>
      {adding && <AddUplinkDialog bridge={adding} node={node} onClose={() => setAdding(null)} onDone={changed} />}
      {newBridge && (
        <ConfirmDialog
          title="New bridge"
          consequence="An Open vSwitch bridge glidex owns, for uplinks and bridged or provider networks. For an OVN gateway's physical network use the kernel datapath."
          actionLabel="Create"
          danger={false}
          onConfirm={async () => {
            await api.createBridge(name.trim(), datapath, node);
            changed();
          }}
          onClose={() => setNewBridge(false)}
        >
          <div className="grid grid-cols-2 gap-3">
            <div>
              <label className="block text-xs text-gray-500">Name</label>
              <input aria-label="Bridge name" className={inputClass} value={name} onChange={(e) => setName(e.target.value)} />
            </div>
            <div>
              <label className="block text-xs text-gray-500">Datapath</label>
              <select aria-label="Datapath" className={selectClass} value={datapath} onChange={(e) => setDatapath(e.target.value as Datapath)}>
                <option value="DATAPATH_SYSTEM">kernel (system)</option>
                <option value="DATAPATH_NETDEV">userspace (netdev, DPDK)</option>
              </select>
            </div>
          </div>
        </ConfirmDialog>
      )}
    </div>
  );
}
