// The long operations a node's page and the Cluster page follow
// (spec/34-operations.md OP4 task 4): a node's evacuation, with its VMs and
// their migrations (D33–D35), a node's detach (D36), and a CA rotation
// (D37, D38). Each is found by its target (D32), read every 2 s while it
// runs, and stays an hour after its end, so its end can be read.
import { useState, type ReactNode } from "react";
import { Link } from "react-router-dom";
import * as api from "../api";
import type { NodeRecord } from "../types";
import { formatTime, nodeLabel } from "../types";
import type { OperationChildJson, OperationJson } from "../gen/glidex/operation/v1/operation_pb";
import { hostOf, useAllowed, useFeatureLevel, useNodes } from "../nodes";
import { useSession } from "../session";
import { isRunning, OP4_FEATURE_LEVEL, operationCount, useOperationView, useTargetOperation } from "../operation";
import { Badge, errorMessage, secondaryButton } from "./ui";

const BOX: Record<string, string> = {
  running: "bg-sky-50 border-sky-200 text-sky-800",
  OPERATION_STATE_DONE: "bg-green-50 border-green-200 text-green-800",
  OPERATION_STATE_FAILED: "bg-amber-50 border-amber-200 text-amber-800",
  OPERATION_STATE_CANCELLED: "bg-gray-50 border-gray-200 text-gray-700",
};

/** Whether this cluster has OP4's kinds: clustered, at feature level 6. */
export function useOp4Operations(): boolean {
  const dir = useNodes();
  const level = useFeatureLevel();
  return dir.clustered && level !== null && level >= OP4_FEATURE_LEVEL;
}

/** The frame every panel shares: its line, the message, a count as a bar,
 * Cancel while it runs (when `cancel` is given), Dismiss once it ended. */
function OperationBox({
  op,
  testId,
  title,
  countLabel,
  cancel,
  onDismiss,
  children,
}: {
  op: OperationJson;
  testId: string;
  title: ReactNode;
  countLabel?: (done: number, total: number) => string;
  cancel?: { label: string; onCancel: () => Promise<void> };
  onDismiss: () => void;
  children?: ReactNode;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const running = isRunning(op);
  const count = countLabel ? operationCount(op) : null;
  const cancelling = busy || !!op.cancel_requested_by || op.phase === "cancelling";
  const doCancel = async () => {
    if (!cancel) return;
    setBusy(true);
    setError(null);
    try {
      await cancel.onCancel();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className={`mb-4 p-3 border rounded-lg text-sm ${BOX[running ? "running" : (op.state ?? "")] ?? BOX.running}`} data-testid={testId}>
      <div className="flex items-start justify-between gap-3">
        <span>
          {title}
          {op.message && (
            <span className="block text-xs mt-1" data-testid={`${testId}-message`}>
              {op.message}
            </span>
          )}
          <span className="block text-xs mt-1 opacity-75">
            Operation <span className="font-mono">{op.id}</span>
            {op.created_by && <>, started by {op.created_by}</>}
            {op.started_unix && Number(op.started_unix) > 0 && <> {formatTime(Number(op.started_unix))}</>}
          </span>
        </span>
        {running && cancel && (
          <button disabled={cancelling} className={`${secondaryButton} disabled:opacity-50 shrink-0`} onClick={doCancel}>
            {cancelling ? "Cancelling…" : cancel.label}
          </button>
        )}
        {!running && (
          <button className={`${secondaryButton} shrink-0`} onClick={onDismiss}>
            Dismiss
          </button>
        )}
      </div>
      {count && countLabel && (
        <div className="mt-2" data-testid={`${testId}-progress`}>
          <div
            className="h-2 w-full bg-white/60 rounded"
            role="progressbar"
            aria-label={countLabel(count.done, count.total)}
            aria-valuemin={0}
            aria-valuemax={count.total}
            aria-valuenow={count.done}
          >
            <div className="h-2 bg-sky-500 rounded" style={{ width: `${count.fraction * 100}%` }} />
          </div>
          <span className="block text-xs mt-1">{countLabel(count.done, count.total)}</span>
        </div>
      )}
      {children}
      {error && <p className="text-red-600 mt-1">{error}</p>}
    </div>
  );
}

const OUTCOME_KIND: Record<string, string> = {
  waiting: "muted",
  starting: "base",
  migrating: "base",
  moved: "ok",
  left: "warn",
  cancelled: "warn",
  stopped: "muted",
  gone: "muted",
};

/** An evacuation's VMs (D35): each one's outcome, why it was left or how
 * it moved, and its `migrate` operation once started. */
function EvacuationChildren({ children }: { children: OperationChildJson[] }) {
  if (children.length === 0) return null;
  return (
    <table className="w-full mt-2 text-xs bg-white/60 rounded" data-testid="evacuation-children">
      <thead>
        <tr className="text-left text-gray-500">
          <th className="py-1 px-2">VM</th>
          <th>Outcome</th>
          <th>Why</th>
          <th>Migration</th>
        </tr>
      </thead>
      <tbody>
        {children.map((c) => (
          <tr key={c.vm} className="border-t border-gray-100 align-top">
            <td className="py-1 px-2">
              <Link to={`/vms/${encodeURIComponent(c.vm ?? "")}`} className="text-sky-700 hover:underline">
                {c.name || c.vm}
              </Link>
            </td>
            <td>
              <Badge kind={OUTCOME_KIND[c.outcome ?? ""] ?? "muted"}>{c.outcome}</Badge>
            </td>
            <td>{c.reason || "—"}</td>
            <td className="font-mono">{c.operation ?? "—"}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

const vms = (n: number) => (n === 1 ? "1 VM" : `${n} VMs`);

/** A node's evacuation and detach, on its page: found by the node's target
 * (`node:<id>`), from feature level 6. `tick` lists again (after a start
 * from the page's menu). */
export function NodeOperations({ node, tick }: { node: NodeRecord; tick: number }) {
  const { host: caps } = useSession();
  const dir = useNodes();
  const on = useOp4Operations();
  const id = node.meta.id;
  const target = `node:${id}`;
  const host = hostOf(id, dir.self);
  const can = useAllowed(["drainNode"], [host]);
  const [dismissed, setDismissed] = useState<Set<string>>(new Set());
  const [cancelTick, setCancelTick] = useState(0);
  const evacuation = useTargetOperation("evacuate", target, on, tick + cancelTick);
  const detach = useTargetOperation("detach", target, on, tick + cancelTick);
  const dismiss = (opId: string) => setDismissed((d) => new Set(d).add(opId));
  return (
    <>
      {evacuation && !dismissed.has(evacuation.id ?? "") && (
        <EvacuationStatus
          found={evacuation}
          label={nodeLabel(node)}
          canCancel={!!can?.(host, "drainNode")}
          onCancelled={() => setCancelTick((x) => x + 1)}
          onDismiss={() => dismiss(evacuation.id ?? "")}
        />
      )}
      {detach && !dismissed.has(detach.id ?? "") && (
        <DetachStatus
          found={detach}
          label={nodeLabel(node)}
          canCancel={caps.detachNode}
          onCancelled={() => setCancelTick((x) => x + 1)}
          onDismiss={() => dismiss(detach.id ?? "")}
        />
      )}
    </>
  );
}

/** A node's `evacuate` operation (D33): the VMs dealt with of those it set
 * out to move as a bar, each VM's outcome, and Cancel evacuation
 * (`CancelOperation`, needing `drainNode`, D34). At its end, the VMs left
 * and why, and the stopped VMs still placed on the node (O16, O18). */
function EvacuationStatus({
  found,
  label,
  canCancel,
  onCancelled,
  onDismiss,
}: {
  found: OperationJson;
  label: string;
  canCancel: boolean;
  onCancelled: () => void;
  onDismiss: () => void;
}) {
  const view = useOperationView(found.id);
  const op = view?.operation ?? found;
  const children = view?.children ?? [];
  const title = isRunning(op) ? (
    <>
      <span className="font-medium">Evacuating {label}</span>: {op.phase || "migrating"}.
    </>
  ) : op.state === "OPERATION_STATE_DONE" ? (
    <span className="font-medium">Evacuated {label}.</span>
  ) : op.state === "OPERATION_STATE_CANCELLED" ? (
    <span className="font-medium">The evacuation of {label} was cancelled.</span>
  ) : (
    <>
      <span className="font-medium">The evacuation of {label} left VMs on it.</span> They keep running there; the node stays draining.
    </>
  );
  return (
    <OperationBox
      op={op}
      testId="node-evacuation"
      title={title}
      countLabel={(done, total) => `${done} of ${vms(total)} dealt with`}
      cancel={
        canCancel
          ? {
              label: "Cancel evacuation",
              onCancel: async () => {
                await api.cancelOperation(op.id ?? "");
                onCancelled();
              },
            }
          : undefined
      }
      onDismiss={onDismiss}
    >
      <EvacuationChildren children={children} />
    </OperationBox>
  );
}

/** A node's `detach` operation (D36): frozen until the node takes its
 * bundle, and Abort the detach (`CancelOperation`, needing `detachNode`)
 * until the cluster lets go of it. */
function DetachStatus({
  found,
  label,
  canCancel,
  onCancelled,
  onDismiss,
}: {
  found: OperationJson;
  label: string;
  canCancel: boolean;
  onCancelled: () => void;
  onDismiss: () => void;
}) {
  const view = useOperationView(found.id);
  const op = view?.operation ?? found;
  const title = isRunning(op) ? (
    <>
      <span className="font-medium">Detaching {label}</span>: {op.phase || "frozen"}.
    </>
  ) : op.state === "OPERATION_STATE_DONE" ? (
    <span className="font-medium">{label} was detached.</span>
  ) : op.state === "OPERATION_STATE_CANCELLED" ? (
    <span className="font-medium">The detach of {label} was aborted.</span>
  ) : (
    <span className="font-medium">The detach of {label} failed.</span>
  );
  return (
    <OperationBox
      op={op}
      testId="node-detach"
      title={title}
      cancel={
        canCancel
          ? {
              label: "Abort the detach",
              onCancel: async () => {
                await api.cancelOperation(op.id ?? "");
                onCancelled();
              },
            }
          : undefined
      }
      onDismiss={onDismiss}
    />
  );
}

/** The cluster's `rotate-ca` operation (D37), on the Cluster page: the
 * nodes renewed under the new CA as a bar, and when the old CA retires.
 * No Cancel: a rotation can't be cancelled (D38). A rotation the cluster
 * started by itself is `system:ca`'s (O19). */
export function RotationStatus({ tick }: { tick: number }) {
  const on = useOp4Operations();
  const found = useTargetOperation("rotate-ca", "cluster", on, tick);
  const [dismissed, setDismissed] = useState<string | null>(null);
  const view = useOperationView(found?.id);
  if (!found || dismissed === found.id) return null;
  const op = view?.operation ?? found;
  const title = isRunning(op) ? (
    <>
      <span className="font-medium">Rotating the cluster CA</span>: {op.phase || "renewing"}. It can't be cancelled.
    </>
  ) : op.state === "OPERATION_STATE_DONE" ? (
    <span className="font-medium">The CA rotation is done.</span>
  ) : (
    <span className="font-medium">The CA rotation ended {op.state === "OPERATION_STATE_CANCELLED" ? "cancelled" : "failed"}.</span>
  );
  return (
    <OperationBox
      op={op}
      testId="ca-rotation"
      title={title}
      countLabel={(done, total) => `${done} of ${total} node${total === 1 ? "" : "s"} renewed under the new CA`}
      onDismiss={() => setDismissed(found.id ?? null)}
    />
  );
}
