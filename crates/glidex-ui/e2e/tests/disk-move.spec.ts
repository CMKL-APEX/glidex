// A disk's move on the Disks page (spec/34-operations.md D24–D27): a move
// with an operation shows the operation's phase, the bytes copied of the
// disk's size as a bar, and its message, read every 2 s; Cancel move goes
// through `CancelOperation` and turns to Cancelling… once the operation
// records who asked. The datastores, the disk and the operation are mocked.
import type { Page } from "@playwright/test";
import { expect, RpcCode, rpcRoute, test } from "../fixtures";

test.use({ ignoredConsoleErrors: /Failed to load resource/ });

const ok = (message: unknown) => ({ message });
const STORAGE = "glidex.storage.v1";
const OPS = "glidex.operation.v1.OperationService";
const OP = "0123456789abcdef";
const GIB = 1024 * 1024 * 1024;

function disk(extra: Record<string, unknown> = {}) {
  return {
    id: "d-data",
    name: "data1",
    size_bytes: String(4 * GIB),
    format: "DISK_FORMAT_QCOW2",
    status: "ready",
    phase: "DISK_PHASE_READY",
    datastore: "local",
    ...extra,
  };
}

type Asked = { method: string; req: any }[];

/** The page's world: two datastores, one disk moving to `nfs` with an
 * operation, and that operation as `operation()` answers it. */
async function mock(page: Page, operation: () => Record<string, unknown>): Promise<Asked> {
  const asked: Asked = [];
  // The mocked disk isn't the server's: everything is allowed on it.
  await rpcRoute(page, "glidex.access.v1.AuthzService/Allowed", (req) =>
    ok({ allowed: (req.resources ?? []).map(() => ({ actions: req.actions ?? [] })) }),
  );
  // No live stream: the page polls, so the mocks are what it sees.
  await rpcRoute(page, "glidex.watch.v1.WatchService/Watch", () => ({
    error: { code: RpcCode.UNAVAILABLE, reason: "too_many_watchers", message: "poll", httpStatus: 503 },
  }));
  await rpcRoute(page, `${STORAGE}.DatastoreService/ListDatastores`, () =>
    ok({
      datastores: [
        { id: "local", name: "local", driver: "DATASTORE_DRIVER_DIR" },
        { id: "ds-nfs", name: "nfs", driver: "DATASTORE_DRIVER_DIR", shared: true },
      ],
    }),
  );
  await rpcRoute(page, `${STORAGE}.ImageService/ListImages`, () => ok({ images: [] }));
  await rpcRoute(page, "glidex.vm.v1.VmService/ListVms", () => ok({ vms: [] }));
  await rpcRoute(page, `${STORAGE}.DiskService/ListDisks`, () =>
    ok({ disks: [disk({ moving_to: "ds-nfs", operation: OP })] }),
  );
  await rpcRoute(page, `${OPS}/GetOperation`, (req: any) => {
    asked.push({ method: "GetOperation", req });
    return ok({ operation: operation() });
  });
  await rpcRoute(page, `${OPS}/CancelOperation`, (req: any) => {
    asked.push({ method: "CancelOperation", req });
    return ok({ operation: { ...operation(), cancel_requested_by: "api:someone" } });
  });
  return asked;
}

const running = (done: number) => ({
  id: OP,
  kind: "move-disk",
  target: "disk:d-data",
  state: "OPERATION_STATE_RUNNING",
  phase: "copying",
  unit: "bytes",
  done: String(done),
  total: String(4 * GIB),
  message: "copying to datastore nfs on node node-a",
});

test("a disk's move shows its operation's progress, and cancels through it", async ({ page }) => {
  let op: Record<string, unknown> = running(GIB);
  const asked = await mock(page, () => op);
  const sent = (method: string) => asked.filter((a) => a.method === method).map((a) => a.req);

  await page.goto("/disks");
  const status = page.getByTestId("disk-move-status");
  await expect(status).toContainText("Moving data1 to datastore nfs: copying");
  await expect(status.getByTestId("disk-move-message")).toHaveText("copying to datastore nfs on node node-a");
  const bar = status.getByRole("progressbar", { name: "Bytes copied" });
  await expect(bar).toHaveAttribute("aria-valuenow", "25");
  await expect(status.getByTestId("disk-move-progress")).toContainText("1.0 GiB of 4.0 GiB copied");
  expect(sent("GetOperation")[0]).toEqual(expect.objectContaining({ id: OP }));

  // Read again while it runs: the bar follows.
  op = running(3 * GIB);
  await expect(bar).toHaveAttribute("aria-valuenow", "75", { timeout: 10_000 });

  // Cancel goes through the operation; once it records the ask, the
  // button says so and can't be pressed again.
  await status.getByRole("button", { name: "Cancel move" }).click();
  await expect.poll(() => sent("CancelOperation")).toEqual([expect.objectContaining({ id: OP })]);
  op = { ...running(3 * GIB), phase: "cancelling", cancel_requested_by: "api:someone" };
  const cancelling = status.getByRole("button", { name: "Cancelling…" });
  await expect(cancelling).toBeVisible({ timeout: 10_000 });
  await expect(cancelling).toBeDisabled();
});

test("a move waiting for its image shows why, with no bar yet", async ({ page }) => {
  await mock(page, () => ({
    ...running(0),
    phase: "pending",
    message: "waiting on node node-a to copy to datastore nfs: the image isn't on datastore nfs yet",
  }));
  await page.goto("/disks");
  const status = page.getByTestId("disk-move-status");
  await expect(status).toContainText("Moving data1 to datastore nfs: pending");
  await expect(status.getByTestId("disk-move-message")).toContainText("the image isn't on datastore nfs yet");
  await expect(status.getByTestId("disk-move-progress")).toHaveCount(0);
});
