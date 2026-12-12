import { useCallback, useEffect, useState } from "react";
import { Link } from "react-router-dom";
import * as api from "../api";
import type { ClusterStatus } from "../api";
import type { Departure, NodeRecord, VmResponse } from "../types";
import { departureStateLabel, formatTimestamp, isTombstone, nodeLabel, nodePhaseLabel, nodeReady, nodeRoleLabel, num, raftStateLabel, tsSecs } from "../types";
import { useLive, useLiveCluster, useLiveRefresh } from "../live";
import { useNodes } from "../nodes";
import { useSession } from "../session";
import { LoadingCard } from "../components/Loading";
import NodeActions from "../components/NodeActions";
import AddNodeDialog from "../components/AddNodeDialog";
import { Badge, Card, ErrorBanner, PageHeader, errorMessage, primaryButton } from "../components/ui";
import { PHASE_KIND } from "./HostDetail";
import { ClusterCa, DangerZone, InitCluster } from "../components/ClusterLifecycle";
import { OvnCard, TunnelMatrix, useOvnOverview, useTunnels } from "../components/OvnViews";
import DevicePools from "../components/DevicePools";
import ImageHome from "../components/ImageHome";
import { OvnOff, OvnOutdated, OvnSettingsDialog } from "../components/OvnSettings";
import type { OvnSettingsView } from "../types";

/** Port checks open connections to every node: not on every change. */
const PORTS_EVERY_MS = 60_000;

function ReadyCell({ n }: { n: NodeRecord }) {
  const r = nodeReady(n);
  return (
    <span title={n.status.ready_reason ?? ""}>
      <Badge kind={r === "True" ? "ok" : r === "Unknown" ? "warn" : "denied"}>{r === "True" ? "ready" : r === "Unknown" ? "unreachable" : "not ready"}</Badge>
    </span>
  );
}

/** Running long operations that need a look (spec/34-operations.md D13):
 *  retrying, or near their deadline. Nothing while there are none. */
function SlowOperations({ status }: { status: ClusterStatus }) {
  const slow = status.slow_operations;
  const count = slow?.count ?? 0;
  if (!slow || count === 0) return null;
  const shown = slow.operations ?? [];
  return (
    <Card title="Slow operations">
      <div role="alert" className="mb-3 p-3 bg-amber-50 border border-amber-200 rounded-lg text-sm text-amber-800">
        {count === 1 ? "1 running operation needs" : `${count} running operations need`} a look: retrying after failed tries, or near its deadline.
        {count > shown.length && ` The oldest ${shown.length} are listed.`}
      </div>
      <table className="w-full text-sm" data-testid="slow-operations">
        <thead>
          <tr className="text-left text-gray-500">
            <th className="py-1">Operation</th>
            <th>Kind</th>
            <th>Target</th>
            <th>Why</th>
          </tr>
        </thead>
        <tbody>
          {shown.map((o) => (
            <tr key={o.id} className="border-t border-gray-100">
              <td className="py-1.5 font-mono text-xs">{o.id}</td>
              <td>{o.kind}</td>
              <td>{o.target}</td>
              <td>
                <Badge kind="warn">{o.reason}</Badge>
                {(o.attempts ?? 0) > 0 && <span className="text-gray-500"> {o.attempts === 1 ? "1 try" : `${o.attempts} tries`}</span>}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </Card>
  );
}

/** The cluster (spec/16-clustering-ui.md §6): its nodes and what can be done to
 * them, pending imports and detaches, Raft, the CA, and the cluster's own
 * lifecycle. */
/** A standalone host is one node (`local`): its page has its capacity,
 *  VMs, disks, br-int and the rest, as a cluster node's does. */
function ThisHost() {
  const [node, setNode] = useState<NodeRecord | null>(null);
  const [vms, setVms] = useState<VmResponse[] | null>(null);
  useEffect(() => {
    api
      .listNodes()
      .then((ns) => setNode(ns.find((n) => !isTombstone(n.status.phase)) ?? null))
      .catch(() => setNode(null));
    api
      .listVms(null)
      .then(setVms)
      .catch(() => setVms(null));
  }, []);
  if (!node) return null;
  const s = node.status;
  const ready = nodeReady(node);
  const placed = (vms ?? []).filter((v) => v.node === node.meta.id).length;
  return (
    <Card title="This host">
      <div className="flex flex-wrap items-center justify-between gap-4" data-testid="this-host">
        <div className="space-y-1 text-sm">
          <div className="text-base font-medium text-gray-900">{nodeLabel(node)}</div>
          <div className="flex flex-wrap gap-2 items-center">
            <Badge kind={PHASE_KIND[s.phase ?? ""] ?? "base"}>{nodePhaseLabel(s.phase)}</Badge>
            <Badge kind={ready === "True" ? "ok" : "warn"}>{ready === "True" ? "ready" : "not ready"}</Badge>
          </div>
          <div className="text-gray-600">
            {s.capacity?.cpus ?? 0} CPUs, {Math.round(num(s.capacity?.memory_mib) / 1024)} GiB memory · {placed} VMs
          </div>
        </div>
        <Link to={`/hosts/${encodeURIComponent(node.meta.id)}`} className={primaryButton}>
          Open this host's page
        </Link>
      </div>
    </Card>
  );
}

export default function Cluster() {
  const { host } = useSession();
  const live = useLive();
  const liveCluster = useLiveCluster();
  const dir = useNodes();
  const [status, setStatus] = useState<ClusterStatus | null>(null);
  const [vms, setVms] = useState<VmResponse[]>([]);
  const [departures, setDepartures] = useState<Departure[]>([]);
  const [imports, setImports] = useState(live.imports);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  // OVN: the setting (§8a) and what OVN says now; looked at again after a change.
  const [ovnTick, setOvnTick] = useState(0);
  const [ovnView, setOvnView] = useState<OvnSettingsView | null>(null);
  const [ovnSettingsOpen, setOvnSettingsOpen] = useState(false);
  const clusteredNow = !!status && status.clustered !== false;
  const ovn = useOvnOverview(host.readCluster && clusteredNow && !!ovnView?.enabled, ovnTick);
  const tunnels = useTunnels(host.readCluster && clusteredNow && !!ovnView?.enabled, ovnTick);
  useEffect(() => {
    if (!host.readCluster || !clusteredNow) return;
    api
      .getOvnSettings()
      .then(setOvnView)
      .catch(() => {});
  }, [host.readCluster, clusteredNow, ovnTick]);
  // While OVN rolls out (enabled, some node not a chassis yet), look again.
  const rolling = !!ovnView?.enabled && !!ovn.ovn?.enabled && (ovn.ovn.chassis ?? []).length < dir.nodes.size - [...dir.nodes.values()].filter((n) => isTombstone(n.status.phase)).length;
  useEffect(() => {
    if (!rolling) return;
    const t = window.setTimeout(() => setOvnTick((x) => x + 1), 10_000);
    return () => window.clearTimeout(t);
  }, [rolling, ovnTick]);

  const loadStatus = useCallback(async () => {
    try {
      setStatus(await api.clusterStatus());
      setError(null);
    } catch (e) {
      setError(errorMessage(e));
    }
  }, []);
  const loadRest = useCallback(async () => {
    const [v, d, i] = await Promise.all([
      api.listVms(null).catch(() => [] as VmResponse[]),
      api.listDepartures().catch(() => [] as Departure[]),
      host.listImports && !live.live ? api.listImports().catch(() => null) : Promise.resolve(null),
    ]);
    setVms(v);
    setDepartures(d);
    if (i) setImports(new Map(i.map((p) => [p.plan, p])));
  }, [host.listImports, live.live]);

  useEffect(() => {
    loadStatus();
    const t = window.setInterval(loadStatus, PORTS_EVERY_MS);
    return () => window.clearInterval(t);
  }, [loadStatus]);
  useEffect(() => {
    loadRest();
  }, [loadRest]);
  useEffect(() => {
    if (live.live) setImports(live.imports);
  }, [live.live, live.imports]);
  useLiveRefresh(["vm", "node"], loadRest);
  // Without the stream, poll the node list and the detaches.
  useEffect(() => {
    if (live.live) return;
    const t = window.setInterval(loadRest, 10_000);
    return () => window.clearInterval(t);
  }, [live.live, loadRest]);

  const refreshAll = () => {
    loadStatus();
    loadRest();
  };

  if (!status) return error ? <ErrorBanner error={error} /> : <LoadingCard />;
  if (status.clustered === false) {
    return (
      <div>
        <PageHeader title="Cluster" subtitle="This host is standalone." />
        <ErrorBanner error={error} onDismiss={() => setError(null)} />
        <ThisHost />
        <SlowOperations status={status} />
        <DevicePools />
        <InitCluster onDone={refreshAll} />
      </div>
    );
  }

  // The live summary is fresher; the polled status has the port checks.
  const summary = liveCluster ?? status;
  const nodes: NodeRecord[] = [...(dir.nodes.size ? dir.nodes.values() : [])].sort((a, b) => a.spec.name.localeCompare(b.spec.name));
  const current = nodes.filter((n) => !isTombstone(n.status.phase));
  const gone = nodes.filter((n) => isTombstone(n.status.phase));
  const vmCount = (id: string) => vms.filter((v) => v.node === id).length;
  const gaps = (status.ports ?? []).filter((p) => !p.reachable);
  const pendingImports = [...imports.values()].filter((p) => p.state === "IMPORT_STATE_PENDING");
  const activeDetaches = departures.filter((d) => d.state === "DEPARTURE_STATE_FROZEN");
  const retiring = summary.ca?.retiring ?? [];
  const rotating = retiring.length > 0;
  /** A cluster network by its name (detaches map them by id). */
  const networkName = (id: string) => live.networks.get(id)?.name ?? id;
  const raft = summary.raft;

  const nodeRow = (n: NodeRecord) => (
    <tr key={n.meta.id} className="border-t border-gray-100 align-top">
      <td className="py-2">
        <Link to={`/hosts/${encodeURIComponent(n.meta.id)}`} className="font-medium text-sky-700 hover:underline">
          {nodeLabel(n)}
        </Link>
        {dir.self === n.meta.id && <span className="text-gray-400"> (this node)</span>}
      </td>
      <td>{nodeRoleLabel(n.spec.role)}</td>
      <td>
        <Badge kind={PHASE_KIND[nodePhaseLabel(n.status.phase)] ?? "muted"}>{nodePhaseLabel(n.status.phase)}</Badge>
      </td>
      <td>{isTombstone(n.status.phase) ? "—" : <ReadyCell n={n} />}</td>
      <td className="font-mono text-xs">{n.status.advertise ?? "—"}</td>
      <td>{n.status.versions?.glidex ?? "—"}</td>
      <td>{vmCount(n.meta.id) || "—"}</td>
      <td className="text-right">
        <NodeActions node={n} onDone={refreshAll} />
      </td>
    </tr>
  );

  return (
    <div>
      <PageHeader title="Cluster" subtitle={`${summary.cluster_id ?? ""} · feature level ${summary.feature_level ?? 1}`}>
        {host.createJoinToken && (
          <button className={primaryButton} onClick={() => setAdding(true)}>
            + Add node
          </button>
        )}
      </PageHeader>
      <ErrorBanner error={error} onDismiss={() => setError(null)} />

      {gaps.length > 0 && (
        <div className="mb-4 p-4 bg-amber-50 border border-amber-200 rounded-lg text-sm text-amber-800">
          {gaps.map((g) => (
            <div key={`${g.node}:${g.port}`}>
              Port {g.port}/{g.proto} on {g.node} does not answer from {status.served_by?.name ?? status.name}.
            </div>
          ))}
        </div>
      )}
      {rotating && (
        <div className="mb-4 p-4 bg-sky-50 border border-sky-200 rounded-lg text-sm text-sky-800">
          A CA rotation is under way: {retiring.length} old CA still trusted
          {summary.ca?.retire_at ? ` until ${formatTimestamp(summary.ca.retire_at)}` : ""}.
        </div>
      )}
      {activeDetaches.length > 0 && (
        <div className="mb-4 p-4 bg-amber-50 border border-amber-200 rounded-lg text-sm text-amber-800">
          {activeDetaches.map((d) => (
            <div key={d.plan}>
              {d.node_name ?? d.node} is detaching: frozen since {formatTimestamp(d.started_at)}
              {d.acknowledged ? ", acknowledged by the node" : ", waiting for the node"}; gives up {formatTimestamp(d.deadline)}.
            </div>
          ))}
        </div>
      )}

      <Card title="Nodes">
        {!host.listNodes ? (
          <p className="text-sm text-gray-500">You may not list the nodes.</p>
        ) : (
          <table className="w-full text-sm">
            <thead>
              <tr className="text-left text-gray-500">
                <th className="py-1">Name</th>
                <th>Role</th>
                <th>Phase</th>
                <th>Ready</th>
                <th>Address</th>
                <th>Version</th>
                <th>VMs</th>
                <th />
              </tr>
            </thead>
            <tbody>{current.map(nodeRow)}</tbody>
          </table>
        )}
        {gone.length > 0 && (
          <details className="mt-3 text-sm">
            <summary className="cursor-pointer text-gray-600">{gone.length} departed, removed or forgotten</summary>
            <table className="w-full mt-2">
              <tbody>{gone.map(nodeRow)}</tbody>
            </table>
          </details>
        )}
      </Card>

      {host.listImports && (
        <Card title={`Pending imports (${pendingImports.length})`}>
          {pendingImports.length === 0 ? (
            <p className="text-sm text-gray-500">No host is waiting to join with its VMs.</p>
          ) : (
            <table className="w-full text-sm">
              <thead>
                <tr className="text-left text-gray-500">
                  <th className="py-1">Host</th>
                  <th>Brings</th>
                  <th>Problems</th>
                  <th>Expires</th>
                </tr>
              </thead>
              <tbody>
                {pendingImports.map((p) => (
                  <tr key={p.plan} className="border-t border-gray-100">
                    <td className="py-1.5">
                      <Link to={`/cluster/imports/${encodeURIComponent(p.plan)}`} className="text-sky-700 hover:underline">
                        {p.node ?? p.plan}
                      </Link>{" "}
                      <span className="font-mono text-xs text-gray-400">{p.advertise}</span>
                    </td>
                    <td>
                      {p.summary?.vms ?? 0} VMs, {p.summary?.disks ?? 0} disks, {p.summary?.networks ?? 0} networks, {p.summary?.projects ?? 0} projects
                    </td>
                    <td>{p.problems?.length ? <Badge kind="warn">{p.problems.length}</Badge> : <Badge kind="ok">none</Badge>}</td>
                    <td>{formatTimestamp(p.expires_at)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </Card>
      )}

      {departures.length > 0 && (
        <Card title="Detaches">
          <table className="w-full text-sm">
            <thead>
              <tr className="text-left text-gray-500">
                <th className="py-1">Node</th>
                <th>State</th>
                <th>Started</th>
                <th>Networks mapped</th>
              </tr>
            </thead>
            <tbody>
              {departures
                .slice()
                .sort((a, b) => tsSecs(b.started_at) - tsSecs(a.started_at))
                .map((d) => (
                  <tr key={d.plan} className="border-t border-gray-100">
                    <td className="py-1.5">{d.node_name ?? d.node}</td>
                    <td>
                      <Badge kind={d.state === "DEPARTURE_STATE_FROZEN" ? "warn" : d.state === "DEPARTURE_STATE_COMMITTED" ? "ok" : "muted"}>
                        {departureStateLabel(d.state)}
                      </Badge>
                    </td>
                    <td>{formatTimestamp(d.started_at)}</td>
                    <td className="text-xs">
                      {Object.entries(d.map_networks ?? {})
                        .map(([a, b]) => {
                          // The names the plan recorded: a network may be gone since.
                          const name = (id: string) => d.network_names?.[id] ?? networkName(id);
                          return `${name(a)} → ${name(b)}`;
                        })
                        .join(", ") || "—"}
                    </td>
                  </tr>
                ))}
            </tbody>
          </table>
        </Card>
      )}

      {raft && (
        <Card title="Raft">
          {raft.stalled_since && (
            <div role="alert" className="mb-3 p-3 bg-amber-50 border border-amber-200 rounded-lg text-sm text-amber-800">
              No change has been applied on {summary.served_by?.name ?? summary.name ?? "this server"} since{" "}
              {formatTimestamp(raft.stalled_since)}. Changes fail until the cluster commits again.
            </div>
          )}
          <p className="text-sm text-gray-700">
            {summary.served_by ? `${summary.served_by.name} is ` : ""}
            {raftStateLabel(raft.state)}, term {num(raft.term)}, leader {raft.leader?.name ?? raft.leader?.address ?? "none"}
          </p>
          <p className="text-sm text-gray-500 mt-1">
            Voters: {(raft.voters ?? []).map((v) => v.name ?? v.address).join(", ") || "none"}
            {(raft.learners ?? []).length > 0 && ` · learners: ${(raft.learners ?? []).map((v) => v.name ?? v.address).join(", ")}`}
          </p>
        </Card>
      )}
      {/* The polled status has them: the live summary doesn't. */}
      <SlowOperations status={status} />

      {ovnView && !ovnView.enabled && <OvnOff view={ovnView} onDone={() => setOvnTick((x) => x + 1)} />}
      {ovnView?.enabled && (
        <OvnCard
          ovn={ovn.ovn}
          error={ovn.error}
          nodes={current.map((n) => ({ id: n.meta.id, name: n.spec.name }))}
          actions={
            host.configureOvn && (
              <button className="px-3 py-1.5 text-sm bg-gray-100 hover:bg-gray-200 rounded-lg" onClick={() => setOvnSettingsOpen(true)}>
                OVN settings…
              </button>
            )
          }
        >
          <OvnOutdated view={ovnView} />
          <TunnelMatrix nodes={tunnels.nodes} error={tunnels.error} onRefresh={() => setOvnTick((x) => x + 1)} />
        </OvnCard>
      )}
      {ovnSettingsOpen && ovnView && <OvnSettingsDialog view={ovnView} onClose={() => setOvnSettingsOpen(false)} onDone={() => setOvnTick((x) => x + 1)} />}
      <DevicePools />
      <ImageHome />
      <ClusterCa status={summary} nodes={current} onDone={refreshAll} />
      <DangerZone status={summary} onDone={refreshAll} />

      {adding && <AddNodeDialog onClose={() => setAdding(false)} />}
    </div>
  );
}
