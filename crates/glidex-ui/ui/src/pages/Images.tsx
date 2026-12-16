import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import * as api from "../api";
import type { CatalogItem, FirmwareCatalogItem, HypervisorType, ImageInfo, NodeRecord, ProjectView } from "../types";
import {
  HYPERVISOR_LABELS,
  HYPERVISOR_TO_PROTO,
  archLabel,
  archToProto,
  formatBytes,
  hypervisorOf,
  imageState,
  isDiskImage,
  isFirmware,
  isKernel,
  isTombstone,
  num,
  sourceKey,
} from "../types";
import Modal from "../components/Modal";
import { LoadingCard } from "../components/Loading";
import { useLiveRefresh } from "../live";
import { useAllowed, useNodes } from "../nodes";
import { useCan } from "../session";
import { operationFraction, useOperation } from "../operation";

const inputClass =
  "mt-1 w-full px-3 py-2 border border-gray-300 rounded-lg focus:ring-2 focus:ring-sky-500 focus:border-transparent";

function StatusBadge({ image }: { image: ImageInfo }) {
  const s = image.status ?? {};
  if (image.deleting) return <span className="text-xs text-gray-500">Deleting…</span>;
  switch (imageState(image)) {
    case "downloading": {
      const total = num(s.total_bytes);
      const pct = total ? Math.floor((num(s.received_bytes) * 100) / total) : null;
      return (
        <div className="w-40">
          <div className="text-xs text-sky-700">
            Downloading {pct !== null ? `${pct}%` : formatBytes(s.received_bytes)}
          </div>
          <div className="mt-1 h-1.5 bg-gray-200 rounded-sm">
            <div className="h-1.5 bg-sky-500 rounded-sm" style={{ width: `${pct ?? 5}%` }} />
          </div>
        </div>
      );
    }
    case "verifying":
      return <span className="text-xs text-sky-700">Verifying…</span>;
    case "extracting":
      return <span className="text-xs text-sky-700">Extracting…</span>;
    case "uploading":
      return <span className="text-xs text-sky-700">Uploading…</span>;
    case "ready":
      return <span className="text-xs text-green-700">Ready</span>;
    case "missing":
      return <span className="text-xs text-red-700">File missing</span>;
    case "failed": {
      const reason = s.reason ?? "";
      return (
        <span className="text-xs text-red-700" title={reason}>
          Failed: {reason.length > 60 ? `${reason.slice(0, 60)}…` : reason}
        </span>
      );
    }
  }
  return null;
}

/** A pull with an operation (spec/34-operations.md D28, D29), read every 2 s while it runs: its
 * phase and message, the bytes received of the download's size as a bar, and **Cancel pull
 * (deletes the image)**: `CancelOperation`, whose undo is today's, deleting the image (and its
 * partial download). The operation's `cancel_requested_by` turns it to Cancelling…. A catalog
 * pull's kernel is part of it (O11): shown once, from whichever image names it. */
function PullStatus({
  img,
  canCancel,
  onDone,
}: {
  img: ImageInfo;
  /** Whether the caller may delete the image the operation pulls (`deleteImage`). */
  canCancel: (imageId: string) => boolean;
  onDone: () => void;
}) {
  const op = useOperation(img.operation);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // Ended: the images' next read drops it.
  useEffect(() => {
    if (op?.state && op.state !== "OPERATION_STATE_RUNNING") onDone();
  }, [op?.state, onDone]);
  const target = op?.target?.startsWith("image:") ? op.target.slice("image:".length) : undefined;
  const cancel = async () => {
    if (!img.operation) return;
    if (!confirm(`Cancel the pull of ${img.name}? The image and what it has downloaded are deleted.`)) return;
    setBusy(true);
    setError(null);
    try {
      await api.cancelOperation(img.operation);
      onDone();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to cancel the pull");
    } finally {
      setBusy(false);
    }
  };
  const fraction = op ? operationFraction(op) : null;
  const cancelling = busy || !!op?.cancel_requested_by || op?.phase === "deleting";
  return (
    <div className="mb-4 p-3 bg-sky-50 border border-sky-200 rounded-lg text-sm text-sky-800" data-testid="image-pull-status">
      <div className="flex items-center justify-between gap-3">
        <span>
          <span className="font-medium">Pulling {img.name}</span>: {op?.phase || imageState(img) || "pulling"}.
          {op?.message && (
            <span className="block text-xs mt-1" data-testid="image-pull-message">
              {op.message}
            </span>
          )}
        </span>
        {target && canCancel(target) && (
          <button
            disabled={cancelling}
            className="px-3 py-2 text-sm font-medium text-gray-700 bg-gray-100 hover:bg-gray-200 rounded-lg disabled:opacity-50 whitespace-nowrap"
            onClick={cancel}
          >
            {cancelling ? "Cancelling…" : "Cancel pull (deletes the image)"}
          </button>
        )}
      </div>
      {op && fraction !== null && (
        <div className="mt-2" data-testid="image-pull-progress">
          <div
            className="h-2 w-full bg-sky-100 rounded"
            role="progressbar"
            aria-label="Bytes downloaded"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={Math.round(fraction * 100)}
          >
            <div className="h-2 bg-sky-500 rounded" style={{ width: `${fraction * 100}%` }} />
          </div>
          <span className="block text-xs mt-1">
            {formatBytes(op.done)} of {formatBytes(op.total)} downloaded
          </span>
        </div>
      )}
      {error && <p className="text-red-600 mt-1">{error}</p>}
    </div>
  );
}

function PullUrlForm({ onDone, onCancel }: { onDone: () => void; onCancel: () => void }) {
  const [url, setUrl] = useState("");
  const [sha256, setSha256] = useState("");
  const [name, setName] = useState("");
  const [kind, setKind] = useState<"disk" | "firmware">("disk");
  const [hypervisor, setHypervisor] = useState<HypervisorType>("cloudhypervisor");
  const [varsUrl, setVarsUrl] = useState("");
  const [varsSha256, setVarsSha256] = useState("");
  const [error, setError] = useState<string | null>(null);
  // QEMU maps split OVMF builds as code plus a variable store.
  const withVars = kind === "firmware" && hypervisor === "qemu";

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setError(null);
    try {
      await api.pullImage({
        url,
        sha256: sha256 || undefined,
        name: name || undefined,
        ...(kind === "firmware" ? { kind: "IMAGE_KIND_FIRMWARE" as const, hypervisor: HYPERVISOR_TO_PROTO[hypervisor] } : {}),
        ...(withVars && varsUrl ? { vars_url: varsUrl, vars_sha256: varsSha256 || undefined } : {}),
      });
      onDone();
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to start download");
    }
  };

  return (
    <form onSubmit={submit} className="space-y-4">
      {error && <p className="text-sm text-red-600">{error}</p>}
      <div className="grid grid-cols-2 gap-4">
        <div>
          <label className="block text-sm font-medium text-gray-700">Type</label>
          <select className={`${inputClass} bg-white`} value={kind} onChange={(e) => setKind(e.target.value as "disk" | "firmware")}>
            <option value="disk">Cloud image (qcow2 or raw)</option>
            <option value="firmware">UEFI firmware (.fd)</option>
          </select>
        </div>
        {kind === "firmware" && (
          <div>
            <label className="block text-sm font-medium text-gray-700">For hypervisor</label>
            <select className={`${inputClass} bg-white`} value={hypervisor} onChange={(e) => setHypervisor(e.target.value as HypervisorType)}>
              {(Object.entries(HYPERVISOR_LABELS) as [HypervisorType, string][]).map(([value, label]) => (
                <option key={value} value={value}>
                  {label}
                </option>
              ))}
            </select>
          </div>
        )}
      </div>
      <div>
        <label className="block text-sm font-medium text-gray-700">{kind === "firmware" ? "Firmware" : "Image"} URL (https)</label>
        <input className={inputClass} required placeholder={kind === "firmware" ? "https://…/firmware.fd" : "https://…/image.qcow2"} value={url} onChange={(e) => setUrl(e.target.value)} />
      </div>
      <div>
        <label className="block text-sm font-medium text-gray-700">sha256 (optional)</label>
        <input className={`${inputClass} font-mono text-xs`} value={sha256} onChange={(e) => setSha256(e.target.value)} />
        <p className="mt-1 text-xs text-gray-500">Without it the image is stored but marked unverified.</p>
      </div>
      {withVars && (
        <>
          <div>
            <label className="block text-sm font-medium text-gray-700">Variable store URL (optional)</label>
            <input className={inputClass} placeholder="https://…/OVMF_VARS.fd" value={varsUrl} onChange={(e) => setVarsUrl(e.target.value)} />
            <p className="mt-1 text-xs text-gray-500">
              The OVMF_VARS file that goes with a split OVMF_CODE build. Each VM gets its own copy, so boot settings persist.
              Without it the firmware is loaded as one file, as a combined OVMF.fd needs.
            </p>
          </div>
          {varsUrl && (
            <div>
              <label className="block text-sm font-medium text-gray-700">Variable store sha256 (optional)</label>
              <input className={`${inputClass} font-mono text-xs`} value={varsSha256} onChange={(e) => setVarsSha256(e.target.value)} />
            </div>
          )}
        </>
      )}
      <div>
        <label className="block text-sm font-medium text-gray-700">Name (optional)</label>
        <input className={inputClass} value={name} onChange={(e) => setName(e.target.value)} />
      </div>
      <div className="flex justify-end space-x-3 pt-2">
        <button type="button" className="px-4 py-2 text-sm font-medium text-gray-700 bg-gray-200 hover:bg-gray-300 rounded-lg" onClick={onCancel}>
          Cancel
        </button>
        <button type="submit" className="px-4 py-2 text-sm font-medium text-white bg-sky-600 hover:bg-sky-700 rounded-lg">
          Download
        </button>
      </div>
    </form>
  );
}

/** Send what an upload still lacks of `data`, range by range, then finish it: the image, ready or failed.
 * A range that fails is sent again, up to three times; `stopped` ends it between ranges. */
async function sendUpload(
  id: string,
  data: Blob,
  maxRange: number,
  onProgress: (done: number) => void,
  stopped: () => boolean,
): Promise<ImageInfo | null> {
  const state = await api.getImageUpload(id);
  const have = (state.received ?? []).map((r) => [num(r.start), num(r.end)] as const).sort((a, b) => a[0] - b[0]);
  let done = num(state.received_bytes);
  onProgress(done);
  // The gaps between what has come, each in ranges of at most `maxRange`.
  let at = 0;
  const gaps: [number, number][] = [];
  for (const [start, end] of [...have, [data.size, data.size] as const]) {
    if (start > at) gaps.push([at, start]);
    at = Math.max(at, end);
  }
  const step = maxRange > 0 ? maxRange : 16 << 20;
  for (const [from, to] of gaps) {
    for (let start = from; start < to; start += step) {
      if (stopped()) return null;
      const end = Math.min(to, start + step);
      for (let attempt = 0; ; attempt++) {
        try {
          await api.uploadImageRange(id, start, data.slice(start, end), data.size);
          break;
        } catch (e) {
          // A refusal (4xx) is final; a dropped connection or a server error is tried again.
          const status = e instanceof api.ApiRequestError ? e.status : 0;
          if ((status >= 400 && status < 500) || attempt >= 3) throw e;
          await new Promise((r) => setTimeout(r, 1000 * (attempt + 1)));
        }
      }
      done += end - start;
      onProgress(done);
    }
  }
  return api.finishImageUpload(id);
}

/** Upload an image into a project (spec/36-image-service.md §3), or, with `resume`, send the rest of an
 * upload that stopped: the same file (and initramfs) again, and only what has not come is sent. */
function UploadDialog({
  projects,
  archs,
  resume,
  onClose,
  onDone,
}: {
  /** The projects the caller may upload into. */
  projects: ProjectView[];
  /** The cluster's architectures, when there are several. */
  archs: string[];
  resume?: ImageInfo;
  onClose: () => void;
  onDone: () => void;
}) {
  const [file, setFile] = useState<File | null>(null);
  const [initrd, setInitrd] = useState<File | null>(null);
  const [kind, setKind] = useState<"disk" | "kernel">(resume && isKernel(resume) ? "kernel" : "disk");
  const [project, setProject] = useState(projects[0]?.id ?? "");
  const [name, setName] = useState("");
  const [arch, setArch] = useState("");
  const [sha256, setSha256] = useState("");
  const [cmdline, setCmdline] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [progress, setProgress] = useState<{ done: number; total: number } | null>(null);
  const [stopping, setStopping] = useState(false);
  const stop = useRef(false);
  const sending = progress !== null;

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (!file) return;
    setError(null);
    const parts = kind === "kernel" && initrd ? [file, initrd] : [file];
    const data = new Blob(parts);
    try {
      let id: string;
      let maxRange = 0;
      if (resume) {
        // The same bytes as before: the sizes must match what the upload was started with.
        const want = num(resume.upload?.size_bytes);
        const kernelBytes = resume.upload?.kernel_bytes;
        if (data.size !== want || (kernelBytes !== undefined && file.size !== num(kernelBytes))) {
          setError(`These files are ${formatBytes(data.size)}; the upload was started with ${formatBytes(want)}. Pick the same files.`);
          return;
        }
        id = resume.id;
      } else {
        const started = await api.createImageUpload({
          project,
          name: name || file.name,
          size_bytes: String(file.size),
          sha256: sha256.trim() || undefined,
          arch: arch ? archToProto(arch) : undefined,
          ...(kind === "kernel"
            ? {
                kind: "IMAGE_KIND_KERNEL" as const,
                initrd_size_bytes: initrd ? String(initrd.size) : undefined,
                cmdline: cmdline.trim() || undefined,
              }
            : {}),
        });
        id = started.image.id;
        maxRange = started.maxRange;
      }
      setProgress({ done: 0, total: data.size });
      const img = await sendUpload(id, data, maxRange, (done) => setProgress({ done, total: data.size }), () => stop.current);
      if (img === null) {
        onDone();
        return;
      }
      if (imageState(img) === "failed") {
        setError(`The image failed its check: ${img.status?.reason ?? "no reason given"}`);
        setProgress(null);
        return;
      }
      onDone();
    } catch (err) {
      setError(err instanceof Error ? err.message : "The upload failed");
      setProgress(null);
    }
  };

  // Closing while sending stops between ranges; the upload waits for a resume.
  const close = () => {
    if (!sending) return onClose();
    if (!confirm("Stop the upload? Resume it from the image's row within 24 hours, or delete it there.")) return;
    stop.current = true;
    setStopping(true);
  };

  const pct = progress && progress.total ? Math.floor((progress.done * 100) / progress.total) : 0;
  return (
    <Modal title={resume ? `Resume the upload of ${resume.name}` : "Upload an image"} onClose={close}>
      <form onSubmit={submit} className="space-y-4" data-testid="image-upload">
        {error && <p className="text-sm text-red-600">{error}</p>}
        {!resume && (
          <div className="grid grid-cols-2 gap-4">
            <div>
              <label className="block text-sm font-medium text-gray-700" htmlFor="upload-kind">
                Type
              </label>
              <select id="upload-kind" className={`${inputClass} bg-white`} disabled={sending} value={kind} onChange={(e) => setKind(e.target.value as "disk" | "kernel")}>
                <option value="disk">Disk image (qcow2 or raw)</option>
                <option value="kernel">Kernel (with an initramfs)</option>
              </select>
            </div>
            <div>
              <label className="block text-sm font-medium text-gray-700" htmlFor="upload-project">
                Project
              </label>
              <select id="upload-project" className={`${inputClass} bg-white`} disabled={sending} value={project} onChange={(e) => setProject(e.target.value)}>
                {projects.map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.name}
                  </option>
                ))}
              </select>
            </div>
          </div>
        )}
        <div>
          <label className="block text-sm font-medium text-gray-700" htmlFor="upload-file">
            {kind === "kernel" ? "Kernel" : "Image"} file
          </label>
          <input id="upload-file" type="file" required className={inputClass} disabled={sending} onChange={(e) => setFile(e.target.files?.[0] ?? null)} />
          {resume && <p className="mt-1 text-xs text-gray-500">The file the upload was started with: only what has not come is sent.</p>}
        </div>
        {kind === "kernel" && (!resume || resume.upload?.kernel_bytes !== undefined) && (
          <div>
            <label className="block text-sm font-medium text-gray-700" htmlFor="upload-initrd">
              Initramfs file{resume ? "" : " (optional)"}
            </label>
            <input id="upload-initrd" type="file" required={!!resume} className={inputClass} disabled={sending} onChange={(e) => setInitrd(e.target.files?.[0] ?? null)} />
          </div>
        )}
        {!resume && (
          <>
            {kind === "kernel" && (
              <div>
                <label className="block text-sm font-medium text-gray-700" htmlFor="upload-cmdline">
                  Kernel command line (optional)
                </label>
                <input id="upload-cmdline" className={`${inputClass} font-mono text-xs`} disabled={sending} placeholder="console=ttyS0 root=/dev/vda1" value={cmdline} onChange={(e) => setCmdline(e.target.value)} />
                <p className="mt-1 text-xs text-gray-500">The default kernel arguments of VMs booting it.</p>
              </div>
            )}
            <div className="grid grid-cols-2 gap-4">
              <div>
                <label className="block text-sm font-medium text-gray-700" htmlFor="upload-name">
                  Name
                </label>
                <input id="upload-name" className={inputClass} disabled={sending} placeholder={file?.name ?? ""} value={name} onChange={(e) => setName(e.target.value)} />
              </div>
              {archs.length > 1 && (
                <div>
                  <label className="block text-sm font-medium text-gray-700" htmlFor="upload-arch">
                    Architecture
                  </label>
                  <select id="upload-arch" className={`${inputClass} bg-white`} disabled={sending} value={arch} onChange={(e) => setArch(e.target.value)}>
                    <option value="">This server's</option>
                    {archs.map((a) => (
                      <option key={a} value={a}>
                        {a}
                      </option>
                    ))}
                  </select>
                </div>
              )}
            </div>
            <div>
              <label className="block text-sm font-medium text-gray-700" htmlFor="upload-sha256">
                sha256{kind === "kernel" ? " of the kernel" : ""} (optional)
              </label>
              <input id="upload-sha256" className={`${inputClass} font-mono text-xs`} disabled={sending} value={sha256} onChange={(e) => setSha256(e.target.value)} />
              <p className="mt-1 text-xs text-gray-500">
                Checked when the upload ends; a mismatch fails the image. Without it, glidex keeps the sha256 it computes.
              </p>
            </div>
            <p className="text-xs text-gray-500">The image counts against the project's image quota. An upload not finished within 24 hours is deleted.</p>
          </>
        )}
        {progress && (
          <div data-testid="image-upload-progress">
            <div className="h-2 w-full bg-sky-100 rounded" role="progressbar" aria-label="Bytes uploaded" aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct}>
              <div className="h-2 bg-sky-500 rounded" style={{ width: `${pct}%` }} />
            </div>
            <span className="block text-xs mt-1 text-gray-600">
              {progress.done >= progress.total ? "Checking the image…" : `${formatBytes(progress.done)} of ${formatBytes(progress.total)} uploaded`}
            </span>
          </div>
        )}
        <div className="flex justify-end space-x-3 pt-2">
          <button type="button" className="px-4 py-2 text-sm font-medium text-gray-700 bg-gray-200 hover:bg-gray-300 rounded-lg disabled:opacity-50" disabled={stopping} onClick={close}>
            {sending ? (stopping ? "Stopping…" : "Stop") : "Cancel"}
          </button>
          <button type="submit" className="px-4 py-2 text-sm font-medium text-white bg-sky-600 hover:bg-sky-700 rounded-lg disabled:opacity-50" disabled={sending || !file || (!resume && !project)}>
            {resume ? "Resume" : "Upload"}
          </button>
        </div>
      </form>
    </Modal>
  );
}

/** Which projects a project image is shared with (spec/36-image-service.md I3): projects of its own tenant. */
function ShareDialog({ img, projects, onClose, onDone }: { img: ImageInfo; projects: ProjectView[]; onClose: () => void; onDone: () => void }) {
  const tenant = projects.find((p) => p.id === img.project)?.tenant_id;
  const candidates = projects.filter((p) => p.id !== img.project && (!tenant || p.tenant_id === tenant));
  const known = new Set(candidates.map((p) => p.id));
  // Shares with projects the caller can't see stay as they are.
  const hidden = (img.shared_with ?? []).filter((p) => !known.has(p));
  const [picked, setPicked] = useState<string[]>((img.shared_with ?? []).filter((p) => known.has(p)));
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.shareImage(img.id, [...picked, ...hidden]);
      onDone();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to share the image");
      setBusy(false);
    }
  };
  return (
    <Modal title={`Share ${img.name}`} onClose={onClose}>
      <div className="space-y-4 text-sm" data-testid="image-share">
        {error && <p className="text-red-600">{error}</p>}
        <p className="text-gray-600">VMs and disks in the projects picked can use it. It stays in its own project, which alone can change or delete it.</p>
        {candidates.length === 0 ? (
          <p className="text-gray-500">No other project of this tenant.</p>
        ) : (
          <div className="flex flex-col gap-2">
            {candidates.map((p) => (
              <label key={p.id} className="flex items-center gap-2">
                <input type="checkbox" checked={picked.includes(p.id)} onChange={(e) => setPicked(e.target.checked ? [...picked, p.id] : picked.filter((x) => x !== p.id))} />
                {p.name}
              </label>
            ))}
          </div>
        )}
        {hidden.length > 0 && <p className="text-xs text-gray-500">Also shared with {hidden.length} project{hidden.length === 1 ? "" : "s"} you can't see; that stays.</p>}
        <div className="flex justify-end gap-2">
          <button className="px-4 py-2 text-sm bg-gray-200 rounded-lg" onClick={onClose}>
            Cancel
          </button>
          <button className="px-4 py-2 text-sm text-white bg-sky-600 hover:bg-sky-700 rounded-lg disabled:opacity-50" disabled={busy} onClick={save}>
            {busy ? "Saving…" : "Save"}
          </button>
        </div>
      </div>
    </Modal>
  );
}

/** Publish a project image as a cluster image (spec/36-image-service.md §4), under a name no image has. */
function PublishDialog({ img, projectName, onClose, onDone }: { img: ImageInfo; projectName: (id: string) => string; onClose: () => void; onDone: () => void }) {
  const [name, setName] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await api.publishImage(img.id, name.trim());
      onDone();
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to publish the image");
      setBusy(false);
    }
  };
  return (
    <Modal title={`Publish ${img.name}`} onClose={onClose}>
      <form onSubmit={submit} className="space-y-4 text-sm" data-testid="image-publish">
        {error && <p className="text-red-600">{error}</p>}
        <p className="text-gray-600">
          A cluster image with the same bytes, which every project may use. The image stays in project {projectName(img.project ?? "")}.
        </p>
        <div>
          <label className="block text-sm font-medium text-gray-700" htmlFor="publish-name">
            Cluster image name
          </label>
          <input id="publish-name" required className={inputClass} value={name} onChange={(e) => setName(e.target.value)} />
          <p className="mt-1 text-xs text-gray-500">One no image has, this one's included: a name means one image.</p>
        </div>
        <div className="flex justify-end gap-2">
          <button type="button" className="px-4 py-2 text-sm bg-gray-200 rounded-lg" onClick={onClose}>
            Cancel
          </button>
          <button type="submit" className="px-4 py-2 text-sm text-white bg-sky-600 hover:bg-sky-700 rounded-lg disabled:opacity-50" disabled={busy || !name.trim()}>
            {busy ? "Publishing…" : "Publish"}
          </button>
        </div>
      </form>
    </Modal>
  );
}

const cardClass = "bg-white rounded-xl shadow-xs border border-gray-200 p-4 flex items-center justify-between gap-3";
const pullClass = "px-3 py-1 text-xs font-medium text-sky-700 bg-sky-50 hover:bg-sky-100 rounded-lg disabled:opacity-50 whitespace-nowrap";

/** Where an image came from, for the tables. */
function SourceCell({ img, projectName }: { img: ImageInfo; projectName?: (id: string) => string }) {
  const s = img.source ?? {};
  const cat = s.catalog ?? s.firmware;
  return (
    <>
      {s.url ? (
        <span className="break-all">{s.url.url}</span>
      ) : s.host ? (
        <span className="break-all">{s.host.path}</span>
      ) : s.extracted ? (
        <span className="break-all">{s.extracted.path ? `extracted: ${s.extracted.path}` : "extracting from its image"}</span>
      ) : s.upload ? (
        <span>uploaded</span>
      ) : s.published ? (
        <span>published from {projectName ? `project ${projectName(s.published.project ?? "")}` : "a project"}</span>
      ) : (
        <span>
          {cat?.key} <span className="text-gray-400">{cat?.version}</span>
          {s.firmware?.url?.startsWith("/") && <span className="block text-gray-400 break-all">{s.firmware.url}</span>}
        </span>
      )}
      {!img.verified && <span className="ml-1 text-amber-700">(unverified)</span>}
    </>
  );
}

interface TableProps {
  images: ImageInfo[];
  kind: "disk" | "firmware" | "kernel";
  /** Left out without `pullImage`, as are the copies and kernels. */
  onRetry?: (img: ImageInfo) => void;
  onRemove: (img: ImageInfo) => void;
  /** Whether the caller may delete `img` (`deleteImage`). */
  canRemove: (img: ImageInfo) => boolean;
  /** In a cluster: copies on chosen nodes (spec/14-clustering.md §9.2.2). */
  clustered?: boolean;
  onCopy?: (img: ImageInfo) => void;
  onRemoveCopy?: (img: ImageInfo, node: string) => void;
  /** Disk images: take the kernel out of one (spec/23-kernel-boot.md §10),
   * offered when no kernel image comes from it yet. */
  onExtractKernel?: (img: ImageInfo) => void;
  hasKernel?: (img: ImageInfo) => boolean;
  /** A project image's project name, by id (spec/36-image-service.md I2). */
  projectName: (id: string) => string;
  /** Set which projects share it, offered where `canShare` (`shareImage`). */
  onShare?: (img: ImageInfo) => void;
  canShare?: (img: ImageInfo) => boolean;
  /** Publish it as a cluster image, offered where `canPublish` (`publishImage`). */
  onPublish?: (img: ImageInfo) => void;
  canPublish?: (img: ImageInfo) => boolean;
  /** Send the rest of an upload that stopped, offered where `canResume` (`createImage` in its project). */
  onResume?: (img: ImageInfo) => void;
  canResume?: (img: ImageInfo) => boolean;
}

function ImageTable({ images, kind, onRetry, onRemove, canRemove, clustered, onCopy, onRemoveCopy, onExtractKernel, hasKernel, projectName, onShare, canShare, onPublish, canPublish, onResume, canResume }: TableProps) {
  // Firmware and kernels are booted through, so VMs are their users.
  const firmware = kind === "firmware";
  const boot = kind !== "disk";
  return (
    <div className="bg-white rounded-xl shadow-xs border border-gray-200 overflow-x-auto">
      <table className="w-full text-sm" data-testid={`${kind}-images`}>
        <thead className="bg-gray-50 text-gray-600 text-left">
          <tr>
            <th className="px-4 py-3 font-medium">Name</th>
            {firmware && <th className="px-4 py-3 font-medium">Hypervisor</th>}
            {kind === "kernel" && <th className="px-4 py-3 font-medium">Release</th>}
            <th className="px-4 py-3 font-medium">Status</th>
            <th className="px-4 py-3 font-medium">Size</th>
            <th className="px-4 py-3 font-medium">Source</th>
            <th className="px-4 py-3 font-medium">{boot ? "Used by VMs" : "Linked disks"}</th>
            <th className="px-4 py-3" />
          </tr>
        </thead>
        <tbody className="divide-y divide-gray-100">
          {images.map((img) => {
            const users = (boot ? img.used_by_vms : img.linked_disks) ?? [];
            return (
              <tr key={img.id}>
                <td className="px-4 py-3 font-mono">
                  {img.name}
                  {clustered && <span className="ml-1 text-xs text-gray-500 font-sans">{archLabel(img.arch)}</span>}
                  {img.project && (
                    <span className="block text-xs text-gray-500 font-sans" data-testid="image-project">
                      in {projectName(img.project)}
                      {(img.shared_with ?? []).length > 0 && `, shared with ${(img.shared_with ?? []).map(projectName).join(", ")}`}
                    </span>
                  )}
                </td>
                {firmware && (
                  <td className="px-4 py-3">
                    {img.hypervisor ? HYPERVISOR_LABELS[hypervisorOf(img.hypervisor)!] : "—"}
                    {hypervisorOf(img.hypervisor) === "qemu" && (
                      <span className="block text-xs text-gray-500">
                        {img.vars_template ? "with variable store" : "single file (no saved UEFI settings)"}
                      </span>
                    )}
                  </td>
                )}
                {kind === "kernel" && (
                  <td className="px-4 py-3">
                    <span className="font-mono">{img.kernel?.release ?? "—"}</span>
                    <span className="block text-xs text-gray-500">{img.kernel?.initrd ? "with initramfs" : "no initramfs"}</span>
                    {img.kernel?.cmdline && <span className="block text-xs text-gray-500 font-mono break-all">{img.kernel.cmdline}</span>}
                  </td>
                )}
                <td className="px-4 py-3">
                  <StatusBadge image={img} />
                  <Copies img={img} onRemove={onRemoveCopy && ((node) => onRemoveCopy(img, node))} />
                </td>
                <td className="px-4 py-3">
                  {boot
                    ? num(img.file_size_bytes)
                      ? formatBytes(img.file_size_bytes)
                      : "—"
                    : num(img.virtual_size_bytes)
                      ? formatBytes(img.virtual_size_bytes)
                      : "—"}
                </td>
                <td className="px-4 py-3 text-xs text-gray-600">
                  <SourceCell img={img} projectName={projectName} />
                </td>
                <td className="px-4 py-3 text-xs font-mono">{users.join(", ") || "—"}</td>
                <td className="px-4 py-3 text-right space-x-2 whitespace-nowrap">
                  {onResume && canResume?.(img) && imageState(img) === "uploading" && !img.deleting && (
                    <button className="px-3 py-1 text-xs font-medium text-sky-700 bg-sky-50 hover:bg-sky-100 rounded-lg" onClick={() => onResume(img)}>
                      Resume upload…
                    </button>
                  )}
                  {onShare && canShare?.(img) && img.project && imageState(img) === "ready" && !img.deleting && (
                    <button className="px-3 py-1 text-xs font-medium text-sky-700 bg-sky-50 hover:bg-sky-100 rounded-lg" onClick={() => onShare(img)}>
                      Share…
                    </button>
                  )}
                  {onPublish && canPublish?.(img) && img.project && imageState(img) === "ready" && !img.deleting && (
                    <button className="px-3 py-1 text-xs font-medium text-sky-700 bg-sky-50 hover:bg-sky-100 rounded-lg" onClick={() => onPublish(img)}>
                      Publish…
                    </button>
                  )}
                  {onExtractKernel && !img.project && imageState(img) === "ready" && !img.deleting && !hasKernel?.(img) && (
                    <button className="px-3 py-1 text-xs font-medium text-sky-700 bg-sky-50 hover:bg-sky-100 rounded-lg" onClick={() => onExtractKernel(img)}>
                      Extract kernel
                    </button>
                  )}
                  {clustered && onCopy && imageState(img) === "ready" && !img.deleting && (
                    <button className="px-3 py-1 text-xs font-medium text-sky-700 bg-sky-50 hover:bg-sky-100 rounded-lg" onClick={() => onCopy(img)}>
                      Copy to node…
                    </button>
                  )}
                  {onRetry && imageState(img) === "failed" && !img.source?.upload && (
                    <button
                      className="px-3 py-1 text-xs font-medium text-gray-700 bg-gray-100 hover:bg-gray-200 rounded-lg"
                      onClick={() => onRetry(img)}
                    >
                      Retry
                    </button>
                  )}
                  {canRemove(img) && (
                    <button
                      className="px-3 py-1 text-xs font-medium text-red-700 bg-red-50 hover:bg-red-100 rounded-lg disabled:opacity-50"
                      disabled={users.length > 0 && boot}
                      title={users.length > 0 && firmware ? "VMs boot through it" : undefined}
                      onClick={() => onRemove(img)}
                    >
                      {imageState(img) === "downloading" || imageState(img) === "uploading" ? "Cancel" : "Delete"}
                    </button>
                  )}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

/** Where the image's file is: one line per node's copy (in a cluster),
 * and per shared datastore's copy. */
function Copies({ img, onRemove }: { img: ImageInfo; onRemove?: (node: string) => void }) {
  const all = img.copies ?? [];
  const copies = all.filter((c) => !c.datastore);
  const stores = all.filter((c) => c.datastore);
  if (all.length === 0) return null;
  const ready = copies.filter((c) => c.state === "ready").length;
  const pending = copies.length - ready;
  const inStores = stores.filter((c) => c.state === "ready").length;
  return (
    <details className="mt-1 text-xs text-gray-600">
      <summary className="cursor-pointer">
        {copies.length > 0 && `on ${ready} node${ready === 1 ? "" : "s"}`}
        {pending ? `, ${pending} on the way, going or failed` : ""}
        {stores.length > 0 && `${copies.length > 0 ? "; " : ""}in ${inStores} shared datastore${inStores === 1 ? "" : "s"}`}
      </summary>
      <ul className="mt-1 space-y-0.5">
        {stores.map((c) => (
          <li key={`ds:${c.datastore}`}>
            <span className="font-medium">datastore {c.datastore_name ?? c.datastore}</span>
            {c.home && (
              <span className="ml-1 text-gray-500" data-testid="image-home-copy" title="The images' home: nodes fill their copies from it">
                (home)
              </span>
            )}
            :{" "}
            {c.state === "failed" ? (
              <span className="text-red-600">failed{c.error ? `: ${c.error}` : ""}</span>
            ) : c.state === "downloading" ? (
              "copying"
            ) : (
              "ready"
            )}
          </li>
        ))}
        {copies.map((c) => (
          <li key={c.node}>
            <span className="font-medium">{c.node_name ?? c.node.slice(0, 8)}</span>:{" "}
            {c.state === "ready" ? (
              "ready"
            ) : c.state === "downloading" ? (
              `copying${num(img.file_size_bytes) ? ` (${Math.min(100, Math.round((num(c.bytes) / num(img.file_size_bytes)) * 100))} %)` : ""}`
            ) : c.state === "wanted" ? (
              "wanted"
            ) : c.state === "releasing" ? (
              "going"
            ) : (
              <span className="text-red-600">failed{c.error ? `: ${c.error}` : ""}</span>
            )}
            {c.pinned && <span className="ml-1 text-gray-400">(kept here)</span>}
            {c.derived && (
              <span className="ml-1 text-gray-400" data-testid="image-derived-copy" title="Converted from the home's raw copy: not the original bytes">
                (converted)
              </span>
            )}
            {c.idle && (
              <span className="ml-1 text-gray-400" data-testid="image-idle-copy" title="Not needed on this node for the images' idle days: let go while the image is kept elsewhere">
                (idle)
              </span>
            )}
            {onRemove && c.state !== "releasing" && (
              <button
                className="ml-2 text-red-600 hover:underline disabled:opacity-40 disabled:no-underline"
                disabled={c.state === "ready" && ready <= 1}
                title={c.state === "ready" && ready <= 1 ? "The last ready copy: delete the image instead" : "Let this node's copy go"}
                onClick={() => onRemove(c.node)}
              >
                Remove
              </button>
            )}
          </li>
        ))}
      </ul>
    </details>
  );
}

/** Nodes an image of `arch` may go to (an older node, reporting none, may). */
function nodesFor(nodes: Map<string, NodeRecord>, arch: string): NodeRecord[] {
  return [...nodes.values()]
    .filter((n) => !isTombstone(n.status.phase) && (!n.status.features?.arch || !arch || n.status.features.arch === arch))
    .sort((a, b) => a.spec.name.localeCompare(b.spec.name));
}

/** A pull in a cluster (spec/14-clustering.md §9.2.1–2): which nodes get a
 * copy once it is downloaded, and whether the server keeps its own. */
function PullDialog({
  what,
  arch,
  nodes,
  onClose,
  onDone,
}: {
  what: { catalog?: string; firmware?: string; label: string };
  arch: string;
  nodes: Map<string, NodeRecord>;
  onClose: () => void;
  onDone: () => void;
}) {
  const candidates = nodesFor(nodes, arch);
  const [picked, setPicked] = useState<string[]>([]);
  const [keep, setKeep] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const submit = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.pullImage({ catalog: what.catalog, firmware: what.firmware, arch: arch ? archToProto(arch) : undefined, nodes: picked.length ? picked : undefined, keep_server_copy: picked.length ? keep : undefined });
      onDone();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to start download");
      setBusy(false);
    }
  };
  return (
    <Modal title={`Pull ${what.label}`} onClose={onClose}>
      <div className="space-y-4 text-sm">
        {error && <p className="text-red-600">{error}</p>}
        <p className="text-gray-600">
          A server downloads it{arch ? ` for ${arch}` : ""} and checks it. Nodes copy it from there when they need it; pick nodes to have a copy
          ready before then.
        </p>
        <div>
          <span className="block font-medium text-gray-700">Copy to nodes</span>
          {candidates.length === 0 ? (
            <p className="text-gray-500">No node of this architecture.</p>
          ) : (
            <div className="mt-1 flex flex-wrap gap-3">
              {candidates.map((n) => (
                <label key={n.meta.id} className="flex items-center gap-1">
                  <input type="checkbox" checked={picked.includes(n.meta.id)} onChange={(e) => setPicked(e.target.checked ? [...picked, n.meta.id] : picked.filter((x) => x !== n.meta.id))} />
                  {n.spec.name}
                </label>
              ))}
            </div>
          )}
        </div>
        <label className="flex items-start gap-2">
          <input type="checkbox" className="mt-1" checked={keep} disabled={picked.length === 0} onChange={(e) => setKeep(e.target.checked)} />
          <span>
            Keep the server's copy
            <span className="block text-xs text-gray-500">Unchecked: it goes once a chosen node has one, so it takes no space on the server.</span>
          </span>
        </label>
        <div className="flex justify-end gap-2">
          <button className="px-4 py-2 text-sm bg-gray-200 rounded-lg" onClick={onClose}>
            Cancel
          </button>
          <button className="px-4 py-2 text-sm text-white bg-sky-600 hover:bg-sky-700 rounded-lg disabled:opacity-50" disabled={busy} onClick={submit}>
            {busy ? "Starting…" : "Pull"}
          </button>
        </div>
      </div>
    </Modal>
  );
}

/** Keep a copy of an image on a node ahead of need (§9.2.2). */
function CopyDialog({ img, nodes, onClose, onDone }: { img: ImageInfo; nodes: Map<string, NodeRecord>; onClose: () => void; onDone: () => void }) {
  const has = new Set((img.copies ?? []).filter((c) => c.state !== "releasing").map((c) => c.node));
  const arch = archLabel(img.arch);
  const candidates = nodesFor(nodes, arch).filter((n) => !has.has(n.meta.id));
  const [error, setError] = useState<string | null>(null);
  const copy = async (node: string) => {
    setError(null);
    try {
      await api.addImageCopy(img.id, node);
      onDone();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to copy");
    }
  };
  return (
    <Modal title={`Copy ${img.name} to a node`} onClose={onClose}>
      <div className="space-y-3 text-sm">
        {error && <p className="text-red-600">{error}</p>}
        <p className="text-gray-600">The node copies it from a node that has it, checks it, and keeps it until it is let go. Only {arch} nodes can run it.</p>
        {candidates.length === 0 ? (
          <p className="text-gray-500">Every {arch} node has a copy already.</p>
        ) : (
          <ul className="divide-y divide-gray-100">
            {candidates.map((n) => (
              <li key={n.meta.id} className="py-2 flex items-center justify-between">
                <span>{n.spec.name}</span>
                <button className="px-3 py-1 text-xs font-medium text-sky-700 bg-sky-50 hover:bg-sky-100 rounded-lg" onClick={() => copy(n.meta.id)}>
                  Copy here
                </button>
              </li>
            ))}
          </ul>
        )}
      </div>
    </Modal>
  );
}

export default function Images() {
  const [catalog, setCatalog] = useState<CatalogItem[]>([]);
  const [firmwareCatalog, setFirmwareCatalog] = useState<FirmwareCatalogItem[]>([]);
  const [images, setImages] = useState<ImageInfo[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [pullingUrl, setPullingUrl] = useState(false);
  // In a cluster (spec/14-clustering.md §9.2.1): the nodes' architectures, and
  // which one the catalogs are for (default: the server's).
  const dir = useNodes();
  const archs = [...new Set([...dir.nodes.values()].filter((n) => !isTombstone(n.status.phase)).map((n) => n.status.features?.arch).filter((a): a is string => !!a))].sort();
  const selfArch = (dir.self && dir.nodes.get(dir.self)?.status.features?.arch) || "";
  const [arch, setArch] = useState("");
  const [pulling, setPulling] = useState<{ catalog?: string; firmware?: string; label: string } | null>(null);
  const [copying, setCopying] = useState<ImageInfo | null>(null);
  // Pulling, retrying, copies and kernels are `pullImage`; deleting is
  // `deleteImage`, on each image. Without them the buttons are left out.
  const [mayPull] = useCan([{ action: "pullImage", resource: { type: "Cluster" } }]) ?? [];
  // A project image's are its project's (spec/36-image-service.md §9).
  const mayOnImage = useAllowed(["deleteImage", "deleteProjectImage", "shareImage", "publishImage"], (images ?? []).map((i) => ({ type: "Image" as const, id: i.id })));
  const mayDelete = mayOnImage && ((ref: { type: "Image"; id: string }) => mayOnImage(ref, "deleteImage") || mayOnImage(ref, "deleteProjectImage"));
  const canRemove = (img: ImageInfo) => !!mayDelete?.({ type: "Image", id: img.id });
  const canShare = (img: ImageInfo) => !!mayOnImage?.({ type: "Image", id: img.id }, "shareImage");
  const canPublish = (img: ImageInfo) => !!mayOnImage?.({ type: "Image", id: img.id }, "publishImage");
  const [publishing, setPublishing] = useState<ImageInfo | null>(null);
  // Uploads go into a project the caller may create images in.
  const [projects, setProjects] = useState<ProjectView[]>([]);
  const mayCreate = useAllowed(["createImage"], projects.map((p) => ({ type: "Project" as const, id: p.id })));
  const uploadable = projects.filter((p) => mayCreate?.({ type: "Project", id: p.id }, "createImage"));
  const projectName = (id: string) => projects.find((p) => p.id === id)?.name ?? id;
  const [uploading, setUploading] = useState<{ resume?: ImageInfo } | null>(null);
  const [sharing, setSharing] = useState<ImageInfo | null>(null);
  useEffect(() => {
    api.listProjects().then(setProjects).catch(() => setProjects([]));
  }, []);

  const refresh = useCallback(() => {
    api.imageCatalog(arch || undefined).then(setCatalog).catch(() => setCatalog([]));
    api.firmwareCatalog(arch || undefined).then(setFirmwareCatalog).catch(() => setFirmwareCatalog([]));
    api
      .listImages()
      .then(setImages)
      .catch((e) => setError(e instanceof Error ? e.message : "Failed to load images"));
  }, [arch]);

  useEffect(() => {
    refresh();
  }, [refresh]);

  // Follow the live stream; without it, poll while anything is downloading.
  const live = useLiveRefresh(["image", "disk", "vm"], refresh);
  const busy = images?.some(
    (i) => imageState(i) === "downloading" || imageState(i) === "verifying" || imageState(i) === "extracting" || i.deleting,
  );
  useEffect(() => {
    if (!busy || live) return;
    const id = setInterval(refresh, 1500);
    return () => clearInterval(id);
  }, [busy, live, refresh]);

  const pull = async (req: { catalog?: string; firmware?: string }, label = "") => {
    setError(null);
    // In a cluster: where copies go (§9.2.2).
    if (dir.clustered) {
      setPulling({ ...req, label: label || req.catalog || req.firmware || "" });
      return;
    }
    try {
      await api.pullImage(req);
      refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to start download");
    }
  };

  const extractKernel = async (img: ImageInfo) => {
    setError(null);
    try {
      await api.pullImage({ kernel_from: img.id });
      refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to start the kernel extraction");
    }
  };

  const remove = async (img: ImageInfo) => {
    const what =
      imageState(img) === "uploading" ? "Cancel the upload of" : imageState(img) === "downloading" ? "Cancel the download of" : isFirmware(img) ? "Delete firmware" : isKernel(img) ? "Delete kernel" : "Delete image";
    if (!confirm(`${what} ${img.name}?`)) return;
    setError(null);
    try {
      await api.deleteImage(img.id);
      refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to delete image");
    }
  };

  const retry = async (img: ImageInfo) => {
    setError(null);
    try {
      await api.retryImage(img.id);
      refresh();
      // The image controller restarts the download a moment later; until
      // then the image still reads "failed" and nothing would poll.
      setTimeout(refresh, 1000);
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to retry the download");
    }
  };

  const removeCopy = async (img: ImageInfo, node: string) => {
    const name = dir.nodes.get(node)?.spec.name ?? node;
    if (!confirm(`Let ${name}'s copy of ${img.name} go?`)) return;
    setError(null);
    try {
      await api.removeImageCopy(img.id, node);
      refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to remove the copy");
    }
  };

  const inFlight = (kind: "catalog" | "firmware", key: string) =>
    images?.some(
      (i) =>
        sourceKey(i)?.kind === kind &&
        sourceKey(i)?.key === key &&
        (!arch || archLabel(i.arch) === arch) &&
        (imageState(i) === "downloading" || imageState(i) === "verifying"),
    );

  // Pulls an operation follows, one per operation: the pulled image's own,
  // else a catalog pull's kernel still extracting (spec/34-operations.md O11).
  const pulls = (images ?? [])
    .filter((i) => !!i.operation)
    .sort((a, b) => Number(!!a.for_image) - Number(!!b.for_image))
    .filter((i, n, all) => all.findIndex((j) => j.operation === i.operation) === n);

  // Sharing and resuming, offered only where the caller may.
  const shareProps = { onShare: setSharing, canShare, onPublish: setPublishing, canPublish };
  const resuming = {
    onResume: (img: ImageInfo) => setUploading({ resume: img }),
    canResume: (img: ImageInfo) => !!img.project && uploadable.some((p) => p.id === img.project),
  };

  const diskImages = images?.filter(isDiskImage) ?? [];
  const firmwareImages = images?.filter(isFirmware) ?? [];
  const kernelImages = images?.filter(isKernel) ?? [];

  return (
    <div>
      <div className="flex items-center justify-between mb-6">
        <div>
          <h1 className="text-2xl font-bold text-gray-900">Images</h1>
          <p className="text-sm text-gray-500 mt-1">
            Base cloud images disks are created from, and the UEFI firmware VMs boot through. Each is checked against its
            published checksum.
          </p>
        </div>
        <div className="flex gap-2">
          {uploadable.length > 0 && (
            <button className="px-4 py-2 text-sm font-medium text-sky-700 bg-sky-50 hover:bg-sky-100 rounded-lg whitespace-nowrap" onClick={() => setUploading({})}>
              Upload image
            </button>
          )}
          {mayPull && (
            <button className="px-4 py-2 text-sm font-medium text-white bg-sky-600 hover:bg-sky-700 rounded-lg whitespace-nowrap" onClick={() => setPullingUrl(true)}>
              Download from URL
            </button>
          )}
        </div>
      </div>

      {error && <div className="mb-4 p-4 bg-red-50 border border-red-200 rounded-lg text-red-700">{error}</div>}

      {archs.length > 1 && (
        <div className="mb-4 flex items-center gap-2 text-sm">
          <label htmlFor="catalog-arch" className="text-gray-600">
            Catalogs for
          </label>
          <select id="catalog-arch" className="px-2 py-1 border border-gray-300 rounded-lg bg-white" value={arch || selfArch} onChange={(e) => setArch(e.target.value)}>
            {archs.map((a) => (
              <option key={a} value={a}>
                {a} ({[...dir.nodes.values()].filter((n) => n.status.features?.arch === a && !isTombstone(n.status.phase)).map((n) => n.spec.name).join(", ")})
              </option>
            ))}
          </select>
        </div>
      )}
      <h2 className="text-lg font-semibold text-gray-800 mb-1">Cloud image catalog</h2>
      <p className="text-sm text-gray-500 mb-3">
        Pulling an image also extracts its kernel, for VMs that boot it directly (listed under Kernels).
      </p>
      <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3 mb-8">
        {catalog.map((c) => (
          <div key={c.key} className={cardClass}>
            <div>
              <div className="font-medium text-gray-900">
                {c.distro} {c.release}
              </div>
              <div className="text-xs font-mono text-gray-500">{c.key}</div>
            </div>
            {c.downloaded_image_id ? (
              <span className="text-xs text-green-700">Downloaded</span>
            ) : (
              mayPull && (
              <button className={pullClass} disabled={inFlight("catalog", c.key)} onClick={() => pull({ catalog: c.key }, `${c.distro} ${c.release}`)}>
                  {inFlight("catalog", c.key) ? "Downloading…" : "Pull"}
                </button>
              )
            )}
          </div>
        ))}
      </div>

      <h2 className="text-lg font-semibold text-gray-800 mb-1">Firmware catalog</h2>
      <p className="text-sm text-gray-500 mb-3">
        UEFI firmware VMs boot cloud images through, one build per hypervisor. A new VM uses the newest firmware image for
        its hypervisor unless you pick another.
      </p>
      <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3 mb-8" data-testid="firmware-catalog">
        {firmwareCatalog.map((f) => (
          <div key={f.key} className={cardClass}>
            <div className="min-w-0">
              <div className="font-medium text-gray-900">{f.name}</div>
              <div className="text-xs text-gray-500">
                <span className="font-mono">{f.key}</span> · {f.hypervisor ? HYPERVISOR_LABELS[hypervisorOf(f.hypervisor)!] : "—"}
              </div>
              <div className="text-xs text-gray-400 truncate" title={f.url}>
                {f.source === "download"
                  ? `Pinned build ${f.version ?? ""}`
                  : f.source === "debian"
                    ? `Debian package ${f.version ?? ""}, downloaded`
                    : f.url
                      ? `From ${f.url}`
                      : "From the host's package"}
              </div>
              {f.hint && <div className="text-xs text-amber-700">Not installed: {f.hint}</div>}
            </div>
            {f.downloaded_image_id ? (
              <span className="text-xs text-green-700">{f.source === "host" ? "Imported" : "Downloaded"}</span>
            ) : (
              mayPull && (
              <button
                className={pullClass}
                disabled={!f.available || inFlight("firmware", f.key)}
                onClick={() => pull({ firmware: f.key }, f.name)}
              >
                  {inFlight("firmware", f.key) ? "Downloading…" : f.source === "host" ? "Import" : "Pull"}
                </button>
              )
            )}
          </div>
        ))}
      </div>

      {pulls.map((img) => (
        <PullStatus key={img.operation} img={img} canCancel={(id) => !!mayDelete?.({ type: "Image", id })} onDone={refresh} />
      ))}

      <h2 className="text-lg font-semibold text-gray-800 mb-3">Cloud images</h2>
      {images === null ? (
        <LoadingCard />
      ) : diskImages.length === 0 ? (
        <div className="bg-white rounded-xl shadow-xs border border-gray-200 p-8 text-center text-gray-500">
          No images yet. Pull one from the catalog above.
        </div>
      ) : (
        <ImageTable
          images={diskImages}
          kind="disk"
          onRetry={mayPull ? retry : undefined}
          onRemove={remove}
          canRemove={canRemove}
          clustered={dir.clustered}
          onCopy={mayPull ? setCopying : undefined}
          onRemoveCopy={mayPull ? removeCopy : undefined}
          onExtractKernel={mayPull ? (img) => void extractKernel(img) : undefined}
          hasKernel={(img) => kernelImages.some((k) => k.for_image === img.id)}
          projectName={projectName}
          {...shareProps}
          {...resuming}
        />
      )}

      <h2 className="text-lg font-semibold text-gray-800 mt-8 mb-3">Firmware</h2>
      {images === null ? (
        <LoadingCard />
      ) : firmwareImages.length === 0 ? (
        <div className="bg-white rounded-xl shadow-xs border border-gray-200 p-8 text-center text-gray-500">
          No firmware yet. VMs booting cloud images need one: pull it from the firmware catalog above.
        </div>
      ) : (
        <ImageTable images={firmwareImages} kind="firmware" onRetry={mayPull ? retry : undefined} onRemove={remove} canRemove={canRemove} clustered={dir.clustered} onCopy={mayPull ? setCopying : undefined} onRemoveCopy={mayPull ? removeCopy : undefined} projectName={projectName} />
      )}

      {kernelImages.length > 0 && (
        <>
          <h2 className="text-lg font-semibold text-gray-800 mt-8 mb-3">Kernels</h2>
          <ImageTable images={kernelImages} kind="kernel" onRetry={mayPull ? retry : undefined} onRemove={remove} canRemove={canRemove} clustered={dir.clustered} onCopy={mayPull ? setCopying : undefined} onRemoveCopy={mayPull ? removeCopy : undefined} projectName={projectName} {...shareProps} {...resuming} />
        </>
      )}

      {pulling && (
        <PullDialog
          what={pulling}
          arch={arch || selfArch}
          nodes={dir.nodes}
          onClose={() => setPulling(null)}
          onDone={() => {
            setPulling(null);
            refresh();
          }}
        />
      )}
      {copying && (
        <CopyDialog
          img={copying}
          nodes={dir.nodes}
          onClose={() => setCopying(null)}
          onDone={() => {
            setCopying(null);
            refresh();
          }}
        />
      )}
      {uploading && (
        <UploadDialog
          projects={uploadable}
          archs={archs}
          resume={uploading.resume}
          onClose={() => setUploading(null)}
          onDone={() => {
            setUploading(null);
            refresh();
          }}
        />
      )}
      {publishing && (
        <PublishDialog
          img={publishing}
          projectName={projectName}
          onClose={() => setPublishing(null)}
          onDone={() => {
            setPublishing(null);
            refresh();
          }}
        />
      )}
      {sharing && (
        <ShareDialog
          img={sharing}
          projects={projects}
          onClose={() => setSharing(null)}
          onDone={() => {
            setSharing(null);
            refresh();
          }}
        />
      )}
      {pullingUrl && (
        <Modal title="Download from URL" onClose={() => setPullingUrl(false)}>
          <PullUrlForm
            onCancel={() => setPullingUrl(false)}
            onDone={() => {
              setPullingUrl(false);
              refresh();
            }}
          />
        </Modal>
      )}
    </div>
  );
}
