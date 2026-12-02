import { useEffect, useState } from "react";
import * as api from "./api";
import type { OperationJson } from "./gen/glidex/operation/v1/operation_pb";

/** How often a page reads a long operation while it runs (spec/34-operations.md: a
 * migration's on the VM page, a disk move's on the Disks page). */
const OPERATION_POLL_MS = 2000;

/** Operation `id`, read now and every 2 s while the page shows it; `null`
 * before the first answer, or without an id. */
export function useOperation(id: string | undefined): OperationJson | null {
  const [op, setOp] = useState<OperationJson | null>(null);
  useEffect(() => {
    if (!id) return;
    let live = true;
    const read = () =>
      api.getOperation(id).then(
        (o) => live && setOp(o),
        () => undefined,
      );
    void read();
    const t = window.setInterval(read, OPERATION_POLL_MS);
    return () => {
      live = false;
      window.clearInterval(t);
    };
  }, [id]);
  return id && op?.id === id ? op : null;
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
