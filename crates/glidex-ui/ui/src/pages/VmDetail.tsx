import { useCallback, useEffect, useRef, useState } from "react";
import { Link, useNavigate, useParams } from "react-router-dom";
import * as api from "../api";
import type { VmResponse } from "../types";
import {
  describeExit,
  desiredState,
  generationBehind,
  num,
  settled,
  nodeUnreachable,
  notReadyReason,
  pylonUnmanagedReason,
  tsSecs,
  unscheduledReason,
  vmActivity,
  vmHypervisor,
  vmState,
  HYPERVISOR_LABELS,
} from "../types";
import NodeName from "../components/NodeName";
import { ApiRequestError } from "../api";
import VmActions, { type VmAction, VM_ALLOW_ACTIONS, vmAllow } from "../components/VmActions";
import DeleteVmDialog from "../components/DeleteVmDialog";
import VmDisks from "../components/VmDisks";
import PlaceVm from "../components/PlaceVm";
import MigrateVm, { MigrationStatus } from "../components/MigrateVm";
import VmStateBadge from "../components/VmStateBadge";
import VmUsage from "../components/VmUsage";
import VmKernel from "../components/VmKernel";
import VmServiceAccount from "../components/VmServiceAccount";
import VmCpuScale from "../components/VmCpuScale";
import VmMemory from "../components/VmMemory";
import VmRename from "../components/VmRename";
import VmNetworks from "../components/VmNetworks";
import { Loading } from "../components/Loading";
import { useCan, useSession } from "../session";
import { useLive, useLiveRefresh } from "../live";

/** The VM page's other controls, each shown only to a caller its action allows. */
const VM_EDIT_ACTIONS = ["openConsole", "updateVm", "attachNetwork", "detachNetwork", "attachDisk", "detachDisk"] as const;

export default function VmDetail() {
  const { id } = useParams<{ id: string }>();
  const { projectName } = useSession();
  const navigate = useNavigate();
  const [vm, setVm] = useState<VmResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [actionLoading, setActionLoading] = useState(false);
  const [events, setEvents] = useState<api.VmEvent[]>([]);
  /** The firmware image's name, once looked up (the VM carries its id). */
  const [firmwareName, setFirmwareName] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);
  // What the caller may do to this VM: controls they can't use aren't shown
  // (all hidden until the answer is in).
  const vmChecks = [...VM_ALLOW_ACTIONS, ...VM_EDIT_ACTIONS];
  const allowed = useCan(vmChecks.map((action) => ({ action, resource: { type: "Vm" as const, id: id ?? "" } })));
  const may = (a: (typeof vmChecks)[number]) => !!allowed?.[vmChecks.indexOf(a)];

  // While a delete runs, follow the VM on the live stream instead of
  // asking for it: once it is gone, a GET would 404 (handled, but logged
  // by the browser) before the page navigates away.
  const stream = useLive();
  const streamRef = useRef(stream);
  streamRef.current = stream;
  const deleting = useRef(false);

  const fetchVm = useCallback(async () => {
    if (!id) return;
    if (deleting.current) {
      const seen = streamRef.current.vms.get(id);
      if (seen) setVm(seen);
      return;
    }
    try {
      const data = await api.getVm(id);
      setVm(data);
      setError(null);
    } catch (e) {
      // Deleted (by this page's Delete, or elsewhere) while open.
      if (e instanceof ApiRequestError && e.status === 404) {
        setVm(null);
        setError("This VM no longer exists.");
        return;
      }
      setError(e instanceof Error ? e.message : "Failed to load VM");
    } finally {
      setLoading(false);
    }
  }, [id]);

  useEffect(() => {
    fetchVm();
  }, [fetchVm]);

  // Follow the VM on the live stream, or (without it) poll while it
  // converges; its history is refreshed with it.
  const live = useLiveRefresh(["vm"], fetchVm);
  const converging = vm !== null && !settled(vm);
  useEffect(() => {
    if (!converging || live) return;
    const t = setInterval(fetchVm, 2000);
    return () => clearInterval(t);
  }, [converging, live, fetchVm]);
  useEffect(() => {
    setFirmwareName(null);
    if (!vm?.firmware) return;
    api.getImage(vm.firmware).then((i) => setFirmwareName(i.name)).catch(() => setFirmwareName(null));
  }, [vm?.firmware]);
  // Its history, as it happens (`WatchEvents`).
  useEffect(() => {
    if (!id) return;
    const abort = new AbortController();
    void api.followEvents("vm", id, setEvents, abort.signal);
    return () => abort.abort();
  }, [id]);

  const handleAction = async (vmId: string, action: VmAction, keepDisk = false) => {
    setActionLoading(true);
    setError(null);
    deleting.current = action === "delete";
    // The call waits for the controller (up to a minute); follow the VM
    // meanwhile.
    const peek = setTimeout(fetchVm, 500);
    try {
      await (action === "delete" ? api.deleteVm(vmId, keepDisk) : api.vmAction(vmId, action));
      if (action === "delete") {
        navigate("/");
        return;
      }
    } catch (e) {
      deleting.current = false;
      setError(e instanceof Error ? e.message : "Action failed");
    } finally {
      clearTimeout(peek);
      setActionLoading(false);
    }
    fetchVm();
  };

  return (
    <div>
      <Link
        to="/"
        className="text-sky-600 hover:text-sky-700 mb-4 inline-flex items-center"
      >
        <svg
          className="w-4 h-4 mr-1"
          fill="none"
          stroke="currentColor"
          viewBox="0 0 24 24"
        >
          <path
            strokeLinecap="round"
            strokeLinejoin="round"
            strokeWidth="2"
            d="M15 19l-7-7 7-7"
          />
        </svg>
        Back to Dashboard
      </Link>

      {error && (
        <div className="mb-4 p-4 bg-red-50 border border-red-200 rounded-lg">
          <div className="flex items-center justify-between">
            <p className="text-red-700">{error}</p>
            <button
              className="text-red-500 hover:text-red-700"
              onClick={() => setError(null)}
            >
              Dismiss
            </button>
          </div>
        </div>
      )}

      {loading ? (
        <Loading />
      ) : vm ? (
        <div className="bg-white rounded-xl shadow-md p-6 border border-gray-100 mt-4">
          <div className="flex items-start justify-between mb-6">
            <div>
              <h1 className="text-2xl font-bold text-gray-900">{vm.name}</h1>
              <p className="text-gray-500 font-mono text-sm mt-1">{vm.id}</p>
              {may("updateVm") && <VmRename vm={vm} onChanged={fetchVm} />}
            </div>
            <VmStateBadge vm={vm} large />
          </div>

          {vmActivity(vm) && (
            <div className="mb-6 p-3 bg-sky-50 border border-sky-200 rounded-lg text-sm text-sky-800">
              <span className="font-medium">In progress:</span> {vmActivity(vm)}
              {desiredState(vm) && !vm.deleting && <> (desired state: {desiredState(vm)})</>}. This page follows it.
              {generationBehind(vm) && (
                <span className="block text-xs text-sky-700 mt-1">
                  Spec generation {num(vm.generation)}; the controller has acted on {num(vm.observed_generation)}.
                </span>
              )}
            </div>
          )}
          <MigrationStatus vm={vm} onDone={fetchVm} />
          {nodeUnreachable(vm) ? (
            <div className="mb-6 p-3 bg-gray-50 border border-gray-300 rounded-lg text-sm text-gray-800">
              Its node, <NodeName id={vm.node} name={vm.node_name} />, stopped reporting. The VM may still be running; what is shown is its
              last known state. Nothing is restarted elsewhere.
            </div>
          ) : unscheduledReason(vm) ? (
            <div className="mb-6 p-3 bg-amber-50 border border-amber-200 rounded-lg text-sm text-amber-800 whitespace-pre-wrap">
              <span className="font-medium">Waiting for a node:</span> {unscheduledReason(vm)}
            </div>
          ) : (
            notReadyReason(vm) && (
              <div className="mb-6 p-3 bg-amber-50 border border-amber-200 rounded-lg text-sm text-amber-800 whitespace-pre-wrap">
                {notReadyReason(vm)}
              </div>
            )
          )}
          {vm.restart_required && (
            <div className="mb-6 p-3 bg-sky-50 border border-sky-200 rounded-lg text-sm text-sky-800">
              Configuration changes take effect at the next start.
            </div>
          )}

          <div className="grid grid-cols-1 md:grid-cols-2 gap-6 mb-6">
            <div className="space-y-4">
              <div>
                <h3 className="text-sm font-medium text-gray-500">
                  Hypervisor
                </h3>
                <p className="text-lg font-semibold text-gray-900">
                  {HYPERVISOR_LABELS[vmHypervisor(vm)]}
                </p>
              </div>
              {vm.node && (
                <div>
                  <h3 className="text-sm font-medium text-gray-500">Node</h3>
                  <p className="text-lg font-semibold text-gray-900">
                    <NodeName id={vm.node} name={vm.node_name} />
                  </p>
                </div>
              )}
              <div>
                <h3 className="text-sm font-medium text-gray-500">
                  vCPU Count
                </h3>
                <p className="text-lg font-semibold text-gray-900">
                  {vm.vcpu_count}
                  {vm.min_vcpus !== undefined && vm.max_vcpus !== undefined && vm.min_vcpus < vm.max_vcpus && (
                    <span className="text-xs font-normal text-gray-500 ml-2">
                      (elastic: {vm.min_vcpus}–{vm.max_vcpus}, weight: {vm.cpu_weight ?? 100})
                    </span>
                  )}
                </p>
                {pylonUnmanagedReason(vm) && (
                  <p className="mt-1 p-2 bg-amber-50 border border-amber-200 rounded-sm text-xs text-amber-800" data-testid="pylon-unmanaged">
                    Not managed by pylond: {pylonUnmanagedReason(vm)}
                  </p>
                )}
                {may("updateVm") && <VmCpuScale vm={vm} onChanged={fetchVm} />}
              </div>
              <div>
                <h3 className="text-sm font-medium text-gray-500">Memory</h3>
                <p className="text-lg font-semibold text-gray-900">
                  {vm.mem_size_mib} MiB
                </p>
                {may("updateVm") && <VmMemory vm={vm} onChanged={fetchVm} />}
              </div>
              <VmNetworks vm={vm} onChanged={fetchVm} canAttach={may("attachNetwork")} canDetach={may("detachNetwork")} />
            </div>
            <div className="space-y-4">
              <div>
                <h3 className="text-sm font-medium text-gray-500">Project</h3>
                <p className="text-lg font-semibold text-gray-900">
                  <Link to={`/projects/${vm.project}`} className="text-sky-700 hover:underline">
                    {projectName(vm.project)}
                  </Link>
                </p>
              </div>
              {vm.firmware && (
                <div>
                  <h3 className="text-sm font-medium text-gray-500">UEFI Firmware</h3>
                  <p className="text-sm text-gray-700">
                    <Link to="/images" className="font-mono text-sky-700 hover:underline" data-testid="vm-firmware">
                      {firmwareName ?? vm.firmware}
                    </Link>
                  </p>
                </div>
              )}
              {vm.kernel && <VmKernel vm={vm} onChanged={fetchVm} editable={may("updateVm")} />}
              {vm.boot === "BOOT_MODE_KERNEL" && !vm.kernel && (
                <div>
                  <h3 className="text-sm font-medium text-gray-500">Kernel</h3>
                  <p className="text-sm text-gray-700">Kernel files on the host</p>
                </div>
              )}
              <VmServiceAccount vm={vm} onChanged={fetchVm} editable={may("updateVm")} />
              <div data-testid="vm-metadata-helper">
                <h3 className="text-sm font-medium text-gray-500">Metadata Helper</h3>
                <p className="text-sm text-gray-700">
                  {vm.metadata_helper === false
                    ? "Off: left out of the seed"
                    : "On the seed glidex generates (installed at first boot)"}
                </p>
              </div>
              <VmDisks vm={vm} onChanged={fetchVm} canAttach={may("attachDisk")} canDetach={may("detachDisk")} />
              {vm.restart_policy && (
                <div>
                  <h3 className="text-sm font-medium text-gray-500">If it stops on its own</h3>
                  <p className="text-sm text-gray-700">
                    {vm.restart_policy === "RESTART_POLICY_ON_FAILURE" ? "Restarted after a crash" : "Left stopped"}
                    {vm.on_host_boot && <>; after a host reboot: {vm.on_host_boot === "HOST_BOOT_POLICY_RESUME" ? "started again" : "left stopped"}</>}
                  </p>
                </div>
              )}
              {vm.last_exit && (
                <div>
                  <h3 className="text-sm font-medium text-gray-500">Last Exit</h3>
                  <p className="text-sm text-gray-700 wrap-break-word">{describeExit(vm.last_exit)}</p>
                </div>
              )}
            </div>
          </div>

          {(vm.vfio_devices ?? []).length > 0 && (
            <div className="mb-6">
              <h3 className="text-sm font-medium text-gray-500 mb-2">
                VFIO PCI Devices
              </h3>
              <ul className="space-y-1">
                {(vm.vfio_devices ?? []).map((dev) => (
                  <li key={dev} className="font-mono text-sm text-gray-700">
                    {dev}
                  </li>
                ))}
              </ul>
            </div>
          )}

          {(vm.devices ?? []).length > 0 && (
            <div className="mb-6">
              <h3 className="text-sm font-medium text-gray-500 mb-2">Device Pools</h3>
              <ul className="space-y-1 text-sm text-gray-700">
                {(vm.devices ?? []).map((r) => {
                  const got = (vm.pool_devices ?? []).filter((d) => d.pool === r.pool).map((d) => d.address);
                  return (
                    <li key={r.pool}>
                      {r.count ?? 1} × <span className="font-medium">{r.pool}</span>
                      {r.same_switch ? " (one switch)" : ""}:{" "}
                      <span className="font-mono">{got.length > 0 ? got.join(", ") : "not placed yet"}</span>
                    </li>
                  );
                })}
              </ul>
            </div>
          )}

          {(vm.numa ?? []).length > 0 && (
            <div className="mb-6">
              <h3 className="text-sm font-medium text-gray-500 mb-2">NUMA layout</h3>
              <ul className="space-y-1 text-sm text-gray-700">
                {(vm.numa ?? []).map((s, i) => (
                  <li key={i}>
                    Guest node {i} on host NUMA node {s.node ?? 0}: {s.vcpus ?? 0} vCPUs,{" "}
                    {Math.round((s.memory_mib ?? 0) / 1024)} GiB
                    {(s.devices ?? []).length > 0 && (
                      <>
                        , <span className="font-mono">{(s.devices ?? []).join(", ")}</span>
                      </>
                    )}
                  </li>
                ))}
              </ul>
            </div>
          )}

          <div className="pt-6 border-t border-gray-100">
            <h3 className="text-sm font-medium text-gray-500 mb-3">Actions</h3>
            <div className="flex items-center gap-3 flex-wrap">
              <VmActions
                vmId={vm.id}
                state={vmState(vm)}
                desired={desiredState(vm)}
                deleting={vm.deleting}
                onAction={(vmId, action) => (action === "delete" ? setConfirmDelete(true) : handleAction(vmId, action))}
                loading={actionLoading}
                allow={vmAllow(allowed)}
              />
              <PlaceVm vm={vm} stopped={["stopped", "created", "failed"].includes(vmState(vm)) && desiredState(vm) === "stopped"} onDone={fetchVm} />
              <MigrateVm vm={vm} running={vmState(vm) === "running" && desiredState(vm) === "running" && !vm.deleting} onDone={fetchVm} />
              {!nodeUnreachable(vm) && may("openConsole") && (
              <Link
                to={`/vms/${vm.id}/console`}
                className="inline-flex items-center px-3 py-2 text-sm font-medium text-white bg-gray-800 hover:bg-gray-900 rounded-lg"
              >
                <svg
                  className="w-4 h-4 mr-1.5"
                  fill="none"
                  stroke="currentColor"
                  viewBox="0 0 24 24"
                >
                  <path
                    strokeLinecap="round"
                    strokeLinejoin="round"
                    strokeWidth="2"
                    d="M8 9l3 3-3 3m5 0h3M5 20h14a2 2 0 002-2V6a2 2 0 00-2-2H5a2 2 0 00-2 2v12a2 2 0 002 2z"
                  />
                </svg>
                Open Console
              </Link>
              )}
            </div>
          </div>

          <div className="pt-6 mt-6 border-t border-gray-100">
            <h3 className="text-sm font-medium text-gray-500 mb-3">Usage</h3>
            <VmUsage vmId={vm.id} hypervisor={vmHypervisor(vm)} />
          </div>

          {events.length > 0 && (
            <div className="pt-6 mt-6 border-t border-gray-100">
              <h3 className="text-sm font-medium text-gray-500 mb-3">Events</h3>
              <ul className="space-y-1 text-sm">
                {[...events].reverse().map((e, i) => (
                  <li key={i} className="flex gap-3">
                    <span className="text-gray-400 font-mono shrink-0">
                      {new Date(tsSecs(e.at) * 1000).toLocaleString()}
                    </span>
                    <span className={e.kind === "EVENT_KIND_WARNING" ? "text-amber-700 font-medium shrink-0" : "text-gray-700 font-medium shrink-0"}>
                      {e.reason}
                    </span>
                    <span className="text-gray-600 break-all">{e.message}</span>
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
      ) : (
        <div className="text-center py-12 mt-4">
          <p className="text-red-500 text-lg">Error: {error}</p>
          <Link
            to="/"
            className="mt-4 inline-block px-4 py-2 text-sm font-medium text-white bg-sky-600 hover:bg-sky-700 rounded-lg"
          >
            Back to Dashboard
          </Link>
        </div>
      )}
      {confirmDelete && vm && (
        <DeleteVmDialog vm={vm} onDelete={(keep) => handleAction(vm.id, "delete", keep)} onClose={() => setConfirmDelete(false)} />
      )}
    </div>
  );
}
