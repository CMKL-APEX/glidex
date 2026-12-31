import { useCallback, useEffect, useState, type FormEvent } from "react";
import * as api from "../api";
import { ApiRequestError } from "../api";
import { useCan, useSession } from "../session";
import type { CloneMode, Datastore, DiskFormat, DiskInfo, ImageInfo, VmResponse } from "../types";
import { cloneLabel, diskActivity, diskPhase, diskWaiting, formatBytes, formatLabel, imageState, isDiskImage, notReady, num, enumLabel } from "../types";
import { Spinner } from "../components/Activity";
import { useLiveRefresh } from "../live";
import Modal from "../components/Modal";
import { LoadingCard } from "../components/Loading";
import NodeName from "../components/NodeName";
import { useAllowed, useNodes } from "../nodes";
import { operationFraction, useOperation } from "../operation";

const inputClass =
  "mt-1 w-full px-3 py-2 border border-gray-300 rounded-lg focus:ring-2 focus:ring-sky-500 focus:border-transparent";

const GIB = 1024 * 1024 * 1024;

/** The form's choices in the API's enum names. */
const CLONE_MODE: Record<"linked" | "full", CloneMode> = { linked: "CLONE_MODE_LINKED", full: "CLONE_MODE_FULL" };
const DISK_FORMAT: Record<"qcow2" | "raw", DiskFormat> = { qcow2: "DISK_FORMAT_QCOW2", raw: "DISK_FORMAT_RAW" };

/** A block datastore's disks are raw volumes, and linked ones thin snapshots (spec/24-storage.md S19). */
const isBlock = (d?: Datastore) => d?.driver === "DATASTORE_DRIVER_LVM" || d?.driver === "DATASTORE_DRIVER_HYPERSTOR";

function errorText(e: unknown): string {
  if (e instanceof ApiRequestError && e.details?.min_size_bytes) {
    return `${e.message} (minimum ${formatBytes(e.details.min_size_bytes)})`;
  }
  return e instanceof Error ? e.message : String(e);
}

/** Why a deleted disk is still there, when its storage couldn't be removed
 * (spec/24-storage.md S42); it is tried again until it can. */
function deleteFailed(d: DiskInfo): string | undefined {
  const c = d.deleting ? notReady(d.conditions) : undefined;
  return c?.reason === "DeleteFailed" ? c.message || c.reason : undefined;
}

function resultNotes(d: DiskInfo | undefined): string[] {
  if (!d) return [];
  const notes = [...(d.warnings ?? [])];
  const waiting = notReady(d.conditions);
  const stuck = deleteFailed(d);
  if (stuck) notes.unshift(`${d.name} is still there: ${stuck}. It is tried again until it can be deleted.`);
  else if (d.deleting) notes.unshift(`${d.name} is deleted once its current operation finishes.`);
  else if (waiting) notes.unshift(`${d.name}: ${waiting.message || waiting.reason}`);
  if (d.pending_growpart) notes.push("The root partition will be grown by the guest on next boot.");
  return notes;
}

function DiskStatus({ d }: { d: DiskInfo }) {
  const why = notReady(d.conditions);
  const color = d.status === "failed" || d.status === "missing" ? "text-red-700" : d.status === "ready" ? "" : "text-sky-700";
  return (
    <div title={why ? `${why.reason ?? ""}: ${why.message ?? ""}` : undefined}>
      <span className={`inline-flex items-center gap-1 ${color}`}>
        {diskActivity(d) && !diskWaiting(d) && <Spinner />}
        {d.deleting ? "deleting" : d.status === "busy" ? `busy (${d.busy_op})` : d.status}
      </span>
      {d.pending_size_bytes !== undefined && (
        <span className="ml-1 text-sky-700">· {formatBytes(d.pending_size_bytes)} once its VM stops</span>
      )}
      {d.pending_growpart && <span className="ml-1 text-sky-700">· grows on boot</span>}
      {d.moving_to && <span className="ml-1 text-sky-700">· moving</span>}
      {why && (d.status !== "ready" || d.deleting) && (
        <div className={`truncate max-w-xs ${deleteFailed(d) ? "text-red-700" : "text-gray-500"}`}>{why.message || why.reason}</div>
      )}
    </div>
  );
}

/** A disk's move with an operation (spec/34-operations.md D24, D27), read
 * every 2 s while it runs: its phase and message, the bytes copied of the
 * disk's size as a bar, and **Cancel move** (`CancelOperation`, D26), which
 * the operation's `cancel_requested_by` turns to Cancelling…. */
function MoveStatus({
  d,
  to,
  canCancel,
  onDone,
}: {
  d: DiskInfo;
  to: string;
  canCancel: boolean;
  onDone: () => void;
}) {
  const op = useOperation(d.operation);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // Ended: the disk's next read drops its move.
  useEffect(() => {
    if (op?.state && op.state !== "OPERATION_STATE_RUNNING") onDone();
  }, [op?.state, onDone]);
  const cancel = async () => {
    if (!d.operation) return;
    setBusy(true);
    setError(null);
    try {
      await api.cancelOperation(d.operation);
      onDone();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };
  const fraction = op ? operationFraction(op) : null;
  const cancelling = busy || !!op?.cancel_requested_by || op?.phase === "cancelling";
  return (
    <div className="mb-4 p-3 bg-sky-50 border border-sky-200 rounded-lg text-sm text-sky-800" data-testid="disk-move-status">
      <div className="flex items-center justify-between gap-3">
        <span>
          <span className="font-medium">Moving {d.name}</span> to datastore {to}: {op?.phase || "moving"}.
          {op?.message && (
            <span className="block text-xs mt-1" data-testid="disk-move-message">
              {op.message}
            </span>
          )}
        </span>
        {canCancel && (
          <button
            disabled={cancelling}
            className="px-3 py-2 text-sm font-medium text-gray-700 bg-gray-100 hover:bg-gray-200 rounded-lg disabled:opacity-50"
            onClick={cancel}
          >
            {cancelling ? "Cancelling…" : "Cancel move"}
          </button>
        )}
      </div>
      {op && fraction !== null && (
        <div className="mt-2" data-testid="disk-move-progress">
          <div
            className="h-2 w-full bg-sky-100 rounded"
            role="progressbar"
            aria-label="Bytes copied"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={Math.round(fraction * 100)}
          >
            <div className="h-2 bg-sky-500 rounded" style={{ width: `${fraction * 100}%` }} />
          </div>
          <span className="block text-xs mt-1">
            {formatBytes(op.done)} of {formatBytes(op.total)} copied
          </span>
        </div>
      )}
      {error && <p className="text-red-600 mt-1">{error}</p>}
    </div>
  );
}

function CreateDiskForm({
  images,
  datastores,
  onDone,
  onCancel,
}: {
  images: ImageInfo[];
  datastores: Datastore[];
  onDone: (d: DiskInfo | undefined) => void;
  onCancel: () => void;
}) {
  const { project } = useSession();
  // Firmware images are never a disk source.
  const ready = images.filter((i) => imageState(i) === "ready" && !i.deleting && isDiskImage(i));
  const [name, setName] = useState("");
  const [image, setImage] = useState(ready[0]?.id ?? "");
  const [size, setSize] = useState("");
  const [clone, setClone] = useState<"linked" | "full">("linked");
  const [format, setFormat] = useState<"qcow2" | "raw">("qcow2");
  const [datastore, setDatastore] = useState(datastores.find((d) => d.default_for_disks)?.id ?? "");
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  // On a block datastore the format is left out: it can only be raw.
  const block = isBlock(datastores.find((d) => d.id === datastore));

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setSubmitting(true);
    setError(null);
    try {
      const d = await api.createDisk({
        project: project ?? undefined,
        name,
        image: image || undefined,
        size_gib: size ? Number(size) : undefined,
        clone: image ? CLONE_MODE[clone] : undefined,
        format: block ? undefined : DISK_FORMAT[format],
        datastore: datastore || undefined,
      });
      onDone(d.disk);
    } catch (err) {
      setError(errorText(err));
      setSubmitting(false);
    }
  };

  return (
    <form onSubmit={submit} className="space-y-4">
      {error && <p className="text-sm text-red-600">{error}</p>}
      <div>
        <label className="block text-sm font-medium text-gray-700">Name</label>
        <input className={inputClass} required pattern="[A-Za-z0-9_\-][A-Za-z0-9._\-]{0,63}" value={name} onChange={(e) => setName(e.target.value)} />
      </div>
      <div>
        <label className="block text-sm font-medium text-gray-700">Contents</label>
        <select className={`${inputClass} bg-white`} value={image} onChange={(e) => setImage(e.target.value)}>
          <option value="">Blank disk</option>
          {ready.map((i) => (
            <option key={i.id} value={i.id}>
              From image {i.name} ({formatBytes(i.virtual_size_bytes)})
            </option>
          ))}
        </select>
      </div>
      <div className="grid grid-cols-2 gap-4">
        <div>
          <label className="block text-sm font-medium text-gray-700">Size (GiB)</label>
          <input
            type="number"
            min="1"
            className={inputClass}
            required={!image}
            placeholder={image ? "default: 10" : ""}
            value={size}
            onChange={(e) => setSize(e.target.value)}
          />
        </div>
        <div>
          <label className="block text-sm font-medium text-gray-700">Format</label>
          {block ? (
            <p className="mt-1 px-3 py-2 text-sm text-gray-600" title="Disks on an LVM-thin or hyperstor datastore are raw volumes">
              raw (block volume)
            </p>
          ) : (
            <select
              className={`${inputClass} bg-white`}
              value={format}
              onChange={(e) => {
                const f = e.target.value as "qcow2" | "raw";
                setFormat(f);
                if (f === "raw") setClone("full");
              }}
            >
              <option value="qcow2">qcow2</option>
              <option value="raw">raw</option>
            </select>
          )}
        </div>
      </div>
      {datastores.length > 1 && (
        <div>
          <label className="block text-sm font-medium text-gray-700">Datastore</label>
          <select
            className={`${inputClass} bg-white`}
            value={datastore}
            onChange={(e) => {
              setDatastore(e.target.value);
              // A raw file can't be a linked overlay.
              if (format === "raw" && !isBlock(datastores.find((d) => d.id === e.target.value))) setClone("full");
            }}
          >
            {datastores.map((d) => (
              <option key={d.id} value={d.id}>
                {d.name}
                {d.default_for_disks ? " (default)" : ""}
              </option>
            ))}
          </select>
        </div>
      )}
      {image && (
        <div>
          <label className="block text-sm font-medium text-gray-700">Clone</label>
          <select className={`${inputClass} bg-white`} value={clone} onChange={(e) => setClone(e.target.value as "linked" | "full")}>
            <option value="linked" disabled={format === "raw" && !block}>
              {block ? "Linked (thin snapshot; the image must stay)" : "Linked (thin overlay; the image must stay)"}
            </option>
            <option value="full">Full copy</option>
          </select>
          <p className="mt-1 text-xs text-gray-500">The root partition is extended to fill the disk.</p>
        </div>
      )}
      <div className="flex justify-end space-x-3 pt-2">
        <button type="button" className="px-4 py-2 text-sm font-medium text-gray-700 bg-gray-200 hover:bg-gray-300 rounded-lg" onClick={onCancel}>
          Cancel
        </button>
        <button type="submit" disabled={submitting} className="px-4 py-2 text-sm font-medium text-white bg-sky-600 hover:bg-sky-700 rounded-lg disabled:opacity-50">
          {submitting ? "Creating…" : "Create disk"}
        </button>
      </div>
    </form>
  );
}

function MoveForm({
  disk,
  datastores,
  onDone,
  onCancel,
}: {
  disk: DiskInfo;
  datastores: Datastore[];
  onDone: (d: DiskInfo | undefined) => void;
  onCancel: () => void;
}) {
  const others = datastores.filter((d) => d.id !== (disk.datastore ?? "local"));
  const [to, setTo] = useState(others[0]?.id ?? "");
  const [flatten, setFlatten] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const linked = disk.origin?.image?.mode === "CLONE_MODE_LINKED";

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setSubmitting(true);
    setError(null);
    try {
      onDone((await api.moveDisk(disk.id, to, flatten)).disk);
    } catch (err) {
      setError(errorText(err));
      setSubmitting(false);
    }
  };

  return (
    <form onSubmit={submit} className="space-y-4">
      {error && <p className="text-sm text-red-600">{error}</p>}
      <p className="text-sm text-gray-600">
        The node that has the disk copies it to the new datastore, then removes the old file. Its VM must be stopped. To
        go between two nodes' own datastores, move it to a shared one first.
      </p>
      <div>
        <label className="block text-sm font-medium text-gray-700">Datastore</label>
        <select className={`${inputClass} bg-white`} value={to} onChange={(e) => setTo(e.target.value)}>
          {others.map((d) => (
            <option key={d.id} value={d.id}>
              {d.name}
            </option>
          ))}
        </select>
      </div>
      {linked && (
        <label className="flex items-center space-x-2 text-sm">
          <input type="checkbox" checked={flatten} onChange={(e) => setFlatten(e.target.checked)} />
          <span>Flatten: a standalone copy instead of an overlay on the image there</span>
        </label>
      )}
      <div className="flex justify-end space-x-3 pt-2">
        <button type="button" className="px-4 py-2 text-sm font-medium text-gray-700 bg-gray-200 hover:bg-gray-300 rounded-lg" onClick={onCancel}>
          Cancel
        </button>
        <button type="submit" disabled={submitting || !to} className="px-4 py-2 text-sm font-medium text-white bg-sky-600 hover:bg-sky-700 rounded-lg disabled:opacity-50">
          {submitting ? "Moving…" : "Move"}
        </button>
      </div>
    </form>
  );
}

function ResizeForm({ disk, onDone, onCancel }: { disk: DiskInfo; onDone: (d: DiskInfo | undefined) => void; onCancel: () => void }) {
  const [size, setSize] = useState(String(Math.ceil(num(disk.size_bytes) / GIB)));
  const [extend, setExtend] = useState(!!disk.origin?.image);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const shrinking = Number(size) * GIB < num(disk.size_bytes);

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setSubmitting(true);
    setError(null);
    try {
      onDone((await api.resizeDisk(disk.id, Number(size), shrinking ? undefined : extend)).disk);
    } catch (err) {
      setError(errorText(err));
      setSubmitting(false);
    }
  };

  return (
    <form onSubmit={submit} className="space-y-4">
      {error && <p className="text-sm text-red-600">{error}</p>}
      <p className="text-sm text-gray-600">Current size: {formatBytes(disk.size_bytes)}</p>
      <div>
        <label className="block text-sm font-medium text-gray-700">New size (GiB)</label>
        <input type="number" min="1" className={inputClass} value={size} onChange={(e) => setSize(e.target.value)} />
      </div>
      {shrinking ? (
        <p className="text-xs text-amber-700">
          Shrinking only gives back unpartitioned space at the end of the disk; glidex never shrinks filesystems.
        </p>
      ) : (
        <label className="flex items-center space-x-2 text-sm">
          <input type="checkbox" checked={extend} onChange={(e) => setExtend(e.target.checked)} />
          <span>Extend the root partition into the new space</span>
        </label>
      )}
      <div className="flex justify-end space-x-3 pt-2">
        <button type="button" className="px-4 py-2 text-sm font-medium text-gray-700 bg-gray-200 hover:bg-gray-300 rounded-lg" onClick={onCancel}>
          Cancel
        </button>
        <button type="submit" disabled={submitting} className="px-4 py-2 text-sm font-medium text-white bg-sky-600 hover:bg-sky-700 rounded-lg disabled:opacity-50">
          {submitting ? "Resizing…" : "Resize"}
        </button>
      </div>
    </form>
  );
}

export default function Disks() {
  const { project } = useSession();
  const nodes = useNodes();
  const [canCreate] = useCan(project ? [{ action: "createDisk", resource: { type: "Project", id: project } }] : []) ?? [];
  const [disks, setDisks] = useState<DiskInfo[] | null>(null);
  // Each disk's row actions, for those who may take them.
  const may = useAllowed(["resizeDisk", "moveDisk", "extendRoot", "deleteDisk"], (disks ?? []).map((d) => ({ type: "Disk" as const, id: d.id })));
  const can = (d: DiskInfo, action: string) => !!may?.({ type: "Disk", id: d.id }, action);
  const [images, setImages] = useState<ImageInfo[]>([]);
  const [datastores, setDatastores] = useState<Datastore[]>([]);
  const [vms, setVms] = useState<VmResponse[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [notes, setNotes] = useState<string[]>([]);
  const [creating, setCreating] = useState(false);
  const [resizing, setResizing] = useState<DiskInfo | null>(null);
  const [moving, setMoving] = useState<DiskInfo | null>(null);
  const [detail, setDetail] = useState<DiskInfo | null>(null);

  const refresh = useCallback(() => {
    api.listDisks(project).then(setDisks).catch((e) => setError(errorText(e)));
    api.listImages().then(setImages).catch(() => setImages([]));
    api.listDatastores().then(setDatastores).catch(() => setDatastores([]));
    api.listVms(project).then(setVms).catch(() => setVms([]));
  }, [project]);

  useEffect(() => {
    refresh();
  }, [refresh]);

  // Follow the live stream; without it, poll while the disk controller is
  // still working on one.
  const live = useLiveRefresh(["disk", "vm"], refresh);
  const busy = disks?.some((d) => diskActivity(d) !== null && !diskWaiting(d)) ?? false;
  const waiting = disks?.some(diskWaiting) ?? false;
  useEffect(() => {
    if ((!busy && !waiting) || live) return;
    const id = setInterval(refresh, busy ? 2000 : 15000);
    return () => clearInterval(id);
  }, [busy, waiting, live, refresh]);

  const done = (d: DiskInfo | undefined) => {
    setNotes(resultNotes(d));
    setCreating(false);
    setResizing(null);
    setMoving(null);
    refresh();
  };

  const vmName = (id?: string | null) => (id ? vms.find((v) => v.id === id)?.name ?? id : null);
  const imageName = (id: string) => images.find((i) => i.id === id)?.name ?? id.slice(0, 8);
  // Only worth a column once there is more than `local`.
  const manyStores = datastores.length > 1;
  const storeName = (id?: string) => datastores.find((d) => d.id === id)?.name ?? id ?? "local";

  const act = async (f: () => Promise<DiskInfo | void>) => {
    setError(null);
    setNotes([]);
    try {
      const d = await f();
      if (d) setNotes(resultNotes(d));
      refresh();
    } catch (e) {
      setError(errorText(e));
    }
  };

  return (
    <div>
      <div className="flex items-center justify-between mb-6">
        <div>
          <h1 className="text-2xl font-bold text-gray-900">Disks</h1>
          <p className="text-sm text-gray-500 mt-1">
            Writable volumes VMs boot from or attach. A resize or extend-root on a disk a running VM uses is applied once
            the VM stops.
          </p>
        </div>
        {canCreate && (
          <button className="px-4 py-2 text-sm font-medium text-white bg-sky-600 hover:bg-sky-700 rounded-lg" onClick={() => setCreating(true)}>
            Create Disk
          </button>
        )}
      </div>

      {error && <div className="mb-4 p-4 bg-red-50 border border-red-200 rounded-lg text-red-700">{error}</div>}
      {notes.length > 0 && (
        <div className="mb-4 p-4 bg-sky-50 border border-sky-200 rounded-lg text-sky-800 text-sm space-y-1">
          {notes.map((n) => (
            <div key={n}>{n}</div>
          ))}
        </div>
      )}

      {(disks ?? [])
        .filter((d) => d.moving_to && d.operation)
        .map((d) => (
          <MoveStatus key={d.id} d={d} to={storeName(d.moving_to)} canCancel={can(d, "moveDisk")} onDone={refresh} />
        ))}

      {disks === null ? (
        <LoadingCard />
      ) : disks.length === 0 ? (
        <div className="bg-white rounded-xl shadow-xs border border-gray-200 p-8 text-center text-gray-500">
          No disks yet. Create one, or create a VM from an image.
        </div>
      ) : (
        <div className="bg-white rounded-xl shadow-xs border border-gray-200 overflow-hidden">
          <table className="w-full text-sm">
            <thead className="bg-gray-50 text-gray-600 text-left">
              <tr>
                <th className="px-4 py-3 font-medium">Name</th>
                <th className="px-4 py-3 font-medium">Size</th>
                <th className="px-4 py-3 font-medium">Format</th>
                <th className="px-4 py-3 font-medium">Origin</th>
                <th className="px-4 py-3 font-medium">Attached to</th>
                {manyStores && <th className="px-4 py-3 font-medium">Datastore</th>}
                {nodes.clustered && <th className="px-4 py-3 font-medium">Node</th>}
                <th className="px-4 py-3 font-medium">Status</th>
                <th className="px-4 py-3" />
              </tr>
            </thead>
            <tbody className="divide-y divide-gray-100">
              {disks.map((d) => (
                <tr key={d.id}>
                  <td className="px-4 py-3 font-mono">
                    <button className="hover:underline" onClick={() => api.getDisk(d.id).then(setDetail).catch((e) => setError(errorText(e)))}>
                      {d.name}
                    </button>
                  </td>
                  <td className="px-4 py-3">{formatBytes(d.size_bytes)}</td>
                  <td className="px-4 py-3">{formatLabel(d.format)}</td>
                  <td className="px-4 py-3 text-xs">
                    {d.origin?.image ? `${imageName(d.origin.image.image_id)} (${cloneLabel(d.origin.image.mode)})` : "blank"}
                  </td>
                  <td className="px-4 py-3 font-mono text-xs">{vmName(d.attached_to) ?? "—"}</td>
                  {manyStores && <td className="px-4 py-3 text-xs font-mono">{storeName(d.datastore)}</td>}
                  {nodes.clustered && (
                    <td className="px-4 py-3 text-xs">
                      {d.node ? (
                        <NodeName id={d.node} name={d.node_name} />
                      ) : d.worker ? (
                        <span title="On a shared datastore: any node reaching it can run its VM">
                          shared · <NodeName id={d.worker} name={d.worker_name} />
                        </span>
                      ) : (
                        <span className="text-gray-400" title="Bound to a node by its first VM">
                          unbound
                        </span>
                      )}
                    </td>
                  )}
                  <td className="px-4 py-3 text-xs">
                    <DiskStatus d={d} />
                  </td>
                  <td className="px-4 py-3 text-right space-x-2 whitespace-nowrap">
                    {can(d, "resizeDisk") && (
                      <button
                        className="px-3 py-1 text-xs font-medium text-gray-700 bg-gray-100 hover:bg-gray-200 rounded-lg disabled:opacity-40"
                        disabled={diskPhase(d) !== "ready" || !!d.deleting || !!d.moving_to}
                        onClick={() => setResizing(d)}
                      >
                        Resize
                      </button>
                    )}
                    {manyStores && can(d, "moveDisk") && (
                      <button
                        className="px-3 py-1 text-xs font-medium text-gray-700 bg-gray-100 hover:bg-gray-200 rounded-lg disabled:opacity-40"
                        disabled={diskPhase(d) !== "ready" || !!d.deleting || !!d.moving_to}
                        onClick={() => setMoving(d)}
                      >
                        Move
                      </button>
                    )}
                    {d.origin?.image && can(d, "extendRoot") && (
                      <button
                        className="px-3 py-1 text-xs font-medium text-gray-700 bg-gray-100 hover:bg-gray-200 rounded-lg disabled:opacity-40"
                        disabled={diskPhase(d) !== "ready" || !!d.deleting}
                        onClick={() => act(() => api.extendRoot(d.id, "EXTEND_MODE_OFFLINE").then((r) => r.disk))}
                      >
                        Extend root
                      </button>
                    )}
                    {can(d, "deleteDisk") && deleteFailed(d) && (
                      <button
                        className="px-3 py-1 text-xs font-medium text-red-700 bg-red-50 hover:bg-red-100 rounded-lg"
                        title="Try to delete it now"
                        onClick={() => act(() => api.deleteDisk(d.id))}
                      >
                        Try again
                      </button>
                    )}
                    {can(d, "deleteDisk") && !deleteFailed(d) && (
                      <button
                        className="px-3 py-1 text-xs font-medium text-red-700 bg-red-50 hover:bg-red-100 rounded-lg disabled:opacity-40"
                        disabled={!!d.attached_to || !!d.deleting}
                        title={d.attached_to ? "Detach it or delete the VM first" : ""}
                        onClick={() => confirm(`Delete disk ${d.name} and its data?`) && act(() => api.deleteDisk(d.id))}
                      >
                        Delete
                      </button>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {creating && (
        <Modal title="Create Disk" onClose={() => setCreating(false)}>
          <CreateDiskForm images={images} datastores={datastores} onCancel={() => setCreating(false)} onDone={done} />
        </Modal>
      )}
      {moving && (
        <Modal title={`Move ${moving.name}`} onClose={() => setMoving(null)}>
          <MoveForm disk={moving} datastores={datastores} onCancel={() => setMoving(null)} onDone={done} />
        </Modal>
      )}
      {resizing && (
        <Modal title={`Resize ${resizing.name}`} onClose={() => setResizing(null)}>
          <ResizeForm disk={resizing} onCancel={() => setResizing(null)} onDone={done} />
        </Modal>
      )}
      {detail && (
        <Modal title={detail.name} onClose={() => setDetail(null)}>
          <div className="text-sm space-y-2">
            <div className="font-mono text-xs break-all text-gray-600">{detail.path}</div>
            {manyStores && <div className="text-gray-600">Datastore: {storeName(detail.datastore)}</div>}
            {detail.partition_table ? (
              <table className="w-full text-xs">
                <thead className="text-gray-500 text-left">
                  <tr>
                    <th className="py-1">#</th>
                    <th>Start</th>
                    <th>Size</th>
                    <th>Type</th>
                  </tr>
                </thead>
                <tbody>
                  {(detail.partition_table.partitions ?? []).map((p) => (
                    <tr key={p.number} className={p.is_root ? "font-semibold" : ""}>
                      <td className="py-1">{p.number}</td>
                      <td>{formatBytes(p.start_bytes)}</td>
                      <td>{formatBytes(p.size_bytes)}</td>
                      <td className="font-mono">
                        {p.type}
                        {p.is_root && " (root)"}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            ) : (
              <p className="text-gray-500">No partition table.</p>
            )}
            {detail.partition_table && (
              <p className="text-gray-600">
                {enumLabel(detail.partition_table.kind, "PARTITION_TABLE_KIND_").toUpperCase()}, free at end: {formatBytes(detail.partition_table.free_tail_bytes)}
              </p>
            )}
          </div>
        </Modal>
      )}
    </div>
  );
}
