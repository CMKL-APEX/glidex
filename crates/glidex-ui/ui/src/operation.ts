import { useEffect, useState } from "react";
import * as api from "./api";
import type { OperationChildJson, OperationJson } from "./gen/glidex/operation/v1/operation_pb";

/** How often a page reads a long operation while it runs (spec/34-operations.md: a
 * migration's on the VM page, a disk move's on the Disks page). */
const OPERATION_POLL_MS = 2000;

/** How often a page lists a target's operations to find a new one
 * (an evacuation or a detach on a node's page, a CA rotation on the
 * Cluster page), started elsewhere or by the cluster itself. */
const FIND_POLL_MS = 10_000;

/** How long an ended operation stays on its target's page, so its end
 * (an evacuation's VMs left behind) can be read after it. */
const RECENT_SECS = 3600;

/** The feature level from which OP4's kinds (`evacuate`, `detach`,
 * `rotate-ca`) exist (spec/34-operations.md D32). Below it a detach and a
 * rotation run without an operation, and there is no evacuation. */
export const OP4_FEATURE_LEVEL = 6;

/** An operation and, for an `evacuate`, its VMs and their children (D35). */
export interface OperationView {
  operation: OperationJson;
  children: OperationChildJson[];
}

export const isRunning = (op: OperationJson | null | undefined) => op?.state === "OPERATION_STATE_RUNNING";

/** Operation `id` with its children, read now and every 2 s while it runs;
 * `null` before the first answer, or without an id. Once it has ended it
 * isn't read again. */
export function useOperationView(id: string | undefined): OperationView | null {
  const [view, setView] = useState<OperationView | null>(null);
  useEffect(() => {
    if (!id) return;
    let live = true;
    let t = 0;
    const read = () =>
      api.getOperationView(id).then(
        (v) => {
          if (!live) return;
          setView(v);
          if (v.operation.state && !isRunning(v.operation)) window.clearInterval(t);
        },
        () => undefined,
      );
    void read();
    t = window.setInterval(read, OPERATION_POLL_MS);
    return () => {
      live = false;
      window.clearInterval(t);
    };
  }, [id]);
  return id && view?.operation.id === id ? view : null;
}

/** Operation `id`, read now and every 2 s while the page shows it; `null`
 * before the first answer, or without an id. */
export function useOperation(id: string | undefined): OperationJson | null {
  return useOperationView(id)?.operation ?? null;
}

/** The newest operation of `kind` on `target` that runs, or that ended in
 * the last hour: found by its target (D32: the node, the plan and the CA
 * bundle keep no link to it), listed every 10 s and again when `tick`
 * changes. `null` while there is none, or when not `enabled`. */
export function useTargetOperation(kind: string, target: string, enabled: boolean, tick = 0): OperationJson | null {
  const [found, setFound] = useState<OperationJson | null>(null);
  useEffect(() => {
    if (!enabled) {
      setFound(null);
      return;
    }
    let live = true;
    const find = () =>
      api.listOperations({ kind, target }).then(
        (ops) => {
          if (!live) return;
          const now = Date.now() / 1000;
          const op = ops.find((o) => o.kind === kind && o.target === target);
          const recent = !!op && (isRunning(op) || now - Number(op.finished_unix ?? 0) < RECENT_SECS);
          setFound(recent ? op : null);
        },
        () => undefined,
      );
    void find();
    const t = window.setInterval(find, FIND_POLL_MS);
    return () => {
      live = false;
      window.clearInterval(t);
    };
  }, [kind, target, enabled, tick]);
  return found;
}

/** An operation's progress in bytes as a fraction from 0 to 1; `null` before
 * any (`done` of `total`: a migration's memory sent, O8; a disk move's bytes
 * copied, D27). */
export function operationFraction(op: OperationJson): number | null {
  const done = Number(op.done ?? 0);
  const total = Number(op.total ?? 0);
  if (op.unit !== "bytes" || !(total > 0) || !(done > 0)) return null;
  return Math.min(1, done / total);
}

/** An operation's progress counted in things (an evacuation's VMs dealt
 * with, a rotation's nodes renewed): `done` of `total` and their fraction;
 * `null` while it has no total. */
export function operationCount(op: OperationJson): { done: number; total: number; fraction: number } | null {
  const done = Number(op.done ?? 0);
  const total = Number(op.total ?? 0);
  if (!op.unit || op.unit === "bytes" || !(total > 0)) return null;
  return { done, total, fraction: Math.min(1, done / total) };
}
