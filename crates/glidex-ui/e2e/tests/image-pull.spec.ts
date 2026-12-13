// A pull on the Images page (spec/34-operations.md D28, D29): a pull with an
// operation shows the operation's phase, the bytes received of the download's
// size as a bar, and its message, read every 2 s; Cancel pull (deletes the
// image) goes through `CancelOperation`, whose undo is the image's delete, and
// turns to Cancelling… once the operation records who asked. A catalog pull's
// kernel names the same operation and isn't shown twice (O11). The catalogs,
// the images and the operation are mocked.
import type { Page } from "@playwright/test";
import { expect, RpcCode, rpcRoute, test } from "../fixtures";

test.use({ ignoredConsoleErrors: /Failed to load resource/ });

const ok = (message: unknown) => ({ message });
const IMAGES = "glidex.storage.v1.ImageService";
const OPS = "glidex.operation.v1.OperationService";
const OP = "0123456789abcdef";
const GIB = 1024 * 1024 * 1024;

/** An image in the storage API's proto3 JSON shape, its pull running. */
function image(id: string, name: string, extra: Record<string, unknown> = {}) {
  return {
    id,
    name,
    kind: "IMAGE_KIND_DISK",
    arch: "ARCH_X86_64",
    source: { catalog: { key: "ubuntu-24.04", url: "https://example.invalid/x.img" } },
    status: { state: "IMAGE_STATE_DOWNLOADING", received_bytes: String(GIB), total_bytes: String(4 * GIB) },
    format: "DISK_FORMAT_QCOW2",
    created_at: "2026-12-01T10:00:00Z",
    operation: OP,
    ...extra,
  };
}

type Asked = { method: string; req: any }[];

/** The page's world: one image downloading with an operation, its kernel
 * waiting to be extracted and naming the same operation, and that operation
 * as `operation()` answers it. */
async function mock(page: Page, operation: () => Record<string, unknown>): Promise<Asked> {
  const asked: Asked = [];
  // The mocked images aren't the server's: everything is allowed on them.
  await rpcRoute(page, "glidex.access.v1.AuthzService/Allowed", (req) =>
    ok({ allowed: (req.resources ?? []).map(() => ({ actions: req.actions ?? [] })) }),
  );
  // No live stream: the page polls, so the mocks are what it sees.
  await rpcRoute(page, "glidex.watch.v1.WatchService/Watch", () => ({
    error: { code: RpcCode.UNAVAILABLE, reason: "too_many_watchers", message: "poll", httpStatus: 503 },
  }));
  await rpcRoute(page, `${IMAGES}/GetImageCatalog`, () => ok({ items: [] }));
  await rpcRoute(page, `${IMAGES}/GetFirmwareCatalog`, () => ok({ items: [] }));
  await rpcRoute(page, `${IMAGES}/ListImages`, () =>
    ok({
      images: [
        image("img-noble", "noble"),
        image("img-noble-k", "noble-kernel", {
          kind: "IMAGE_KIND_KERNEL",
          for_image: "img-noble",
          status: { state: "IMAGE_STATE_EXTRACTING" },
          source: { extracted: { image_id: "img-noble" } },
        }),
      ],
    }),
  );
  await rpcRoute(page, `${OPS}/GetOperation`, (req: any) => {
    asked.push({ method: "GetOperation", req });
    return ok({ operation: operation() });
  });
  await rpcRoute(page, `${OPS}/CancelOperation`, (req: any) => {
    asked.push({ method: "CancelOperation", req });
    return ok({ operation: { ...operation(), cancel_requested_by: "api:someone" } });
  });
  await rpcRoute(page, `${IMAGES}/DeleteImage`, (req: any) => {
    asked.push({ method: "DeleteImage", req });
    return ok({});
  });
  return asked;
}

const running = (done: number, extra: Record<string, unknown> = {}) => ({
  id: OP,
  kind: "import-image",
  target: "image:img-noble",
  state: "OPERATION_STATE_RUNNING",
  phase: "downloading",
  unit: "bytes",
  done: String(done),
  total: String(4 * GIB),
  message: "downloading noble",
  ...extra,
});

test("a pull shows its operation's progress, and its cancel deletes the image through it", async ({ page }) => {
  let op: Record<string, unknown> = running(GIB);
  const asked = await mock(page, () => op);
  const sent = (method: string) => asked.filter((a) => a.method === method).map((a) => a.req);
  // The cancel's confirm() is accepted by the fixture (fixtures.ts); a
  // second handler here would accept it twice and fail the test.

  await page.goto("/images");
  // One status for the operation, though the kernel names it too.
  const status = page.getByTestId("image-pull-status");
  await expect(status).toHaveCount(1);
  await expect(status).toContainText("Pulling noble: downloading");
  await expect(status.getByTestId("image-pull-message")).toHaveText("downloading noble");
  const bar = status.getByRole("progressbar", { name: "Bytes downloaded" });
  await expect(bar).toHaveAttribute("aria-valuenow", "25");
  await expect(status.getByTestId("image-pull-progress")).toContainText("1.0 GiB of 4.0 GiB downloaded");
  expect(sent("GetOperation")[0]).toEqual(expect.objectContaining({ id: OP }));

  // Read again while it runs: the bar follows, and goes back when a new
  // leader restarts the download from zero (O12), saying so.
  op = running(3 * GIB);
  await expect(bar).toHaveAttribute("aria-valuenow", "75", { timeout: 10_000 });
  op = running(GIB / 2, { message: "downloading noble (restarted on a new leader)" });
  await expect(status.getByTestId("image-pull-message")).toHaveText("downloading noble (restarted on a new leader)", {
    timeout: 10_000,
  });
  await expect(bar).toHaveAttribute("aria-valuenow", "13");

  // Cancel goes through the operation, not a delete of the page's own; once
  // it records the ask, the button says so and can't be pressed again.
  await status.getByRole("button", { name: "Cancel pull (deletes the image)" }).click();
  await expect.poll(() => sent("CancelOperation")).toEqual([expect.objectContaining({ id: OP })]);
  expect(sent("DeleteImage")).toEqual([]);
  op = { ...running(GIB / 2), phase: "deleting", cancel_requested_by: "api:someone" };
  const cancelling = status.getByRole("button", { name: "Cancelling…" });
  await expect(cancelling).toBeVisible({ timeout: 10_000 });
  await expect(cancelling).toBeDisabled();
});

test("a catalog pull extracting its kernel shows it, with no bar", async ({ page }) => {
  await mock(page, () => ({
    ...running(4 * GIB),
    phase: "extracting",
    done: "0",
    total: "0",
    message: "noble is ready; extracting its kernel noble-kernel",
  }));
  await page.goto("/images");
  const status = page.getByTestId("image-pull-status");
  await expect(status).toContainText("Pulling noble: extracting");
  await expect(status.getByTestId("image-pull-message")).toHaveText("noble is ready; extracting its kernel noble-kernel");
  await expect(status.getByTestId("image-pull-progress")).toHaveCount(0);
});
