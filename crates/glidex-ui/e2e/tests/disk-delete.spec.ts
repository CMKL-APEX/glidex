// A deleted disk whose storage couldn't be removed (spec/24-storage.md S42)
// stays on the Disks page with why, and Try again asks for the deletion
// once more; when that works the disk is gone. The disk is mocked.
import { expect, RpcCode, rpcRoute, test } from "../fixtures";

test.use({ ignoredConsoleErrors: /Failed to load resource/ });

const ok = (message: unknown) => ({ message });
const STORAGE = "glidex.storage.v1";
const WHY = "its storage couldn't be removed: hyperstor: connection refused";

test("a disk that can't be deleted yet says why and can be tried again", async ({ page }) => {
  let away = true;
  let gone = false;
  const asked: string[] = [];
  const disk = {
    id: "d-data",
    name: "data1",
    size_bytes: String(1024 * 1024 * 1024),
    format: "DISK_FORMAT_RAW",
    status: "ready",
    phase: "DISK_PHASE_READY",
    datastore: "local",
    deleting: true,
    conditions: [{ kind: "Ready", status: "CONDITION_STATUS_FALSE", reason: "DeleteFailed", message: WHY }],
  };
  await rpcRoute(page, "glidex.access.v1.AuthzService/Allowed", (req) =>
    ok({ allowed: (req.resources ?? []).map(() => ({ actions: req.actions ?? [] })) }),
  );
  await rpcRoute(page, "glidex.watch.v1.WatchService/Watch", () => ({
    error: { code: RpcCode.UNAVAILABLE, reason: "too_many_watchers", message: "poll", httpStatus: 503 },
  }));
  await rpcRoute(page, `${STORAGE}.DatastoreService/ListDatastores`, () =>
    ok({ datastores: [{ id: "local", name: "local", driver: "DATASTORE_DRIVER_DIR" }] }),
  );
  await rpcRoute(page, `${STORAGE}.ImageService/ListImages`, () => ok({ images: [] }));
  await rpcRoute(page, "glidex.vm.v1.VmService/ListVms", () => ok({ vms: [] }));
  await rpcRoute(page, `${STORAGE}.DiskService/ListDisks`, () => ok({ disks: gone ? [] : [disk] }));
  await rpcRoute(page, `${STORAGE}.DiskService/DeleteDisk`, (req: any) => {
    asked.push(req.id);
    if (away) return ok({ disk });
    gone = true;
    return ok({});
  });

  await page.goto("/disks");
  const row = page.getByRole("row").filter({ hasText: "data1" });
  await expect(row).toContainText("deleting");
  await expect(row).toContainText(WHY);
  await expect(row.getByRole("button", { name: "Delete" })).toHaveCount(0);

  // Still away: the answer says so.
  await row.getByRole("button", { name: "Try again" }).click();
  await expect(page.getByText(`data1 is still there: ${WHY}`)).toBeVisible();

  away = false;
  await row.getByRole("button", { name: "Try again" }).click();
  await expect(row).toHaveCount(0);
  expect(asked).toEqual(["d-data", "d-data"]);
});
