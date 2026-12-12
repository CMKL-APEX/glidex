// Uploading an image into a project from the Images page, sharing it with
// another project, and deleting it (spec/36-image-service.md IM1). Nothing is
// booted: the image is a small raw file the check reads as one.
import { api, del, expect, field, test } from "../fixtures";

const NAME = "e2e-upload.raw";
const OTHER = "e2e-upload-share";

async function cleanup() {
  for (const i of ((await api<{ images?: any[] }>("/images")).images ?? []).filter((x) => x.name === NAME)) await del(`/images/${i.id}`);
  for (const p of ((await api<{ projects?: any[] }>("/projects")).projects ?? []).filter((x) => x.name === OTHER)) await del(`/projects/${p.id}`);
}

test.beforeEach(cleanup);
test.afterEach(cleanup);

test("uploads an image into a project and shares it", async ({ page }) => {
  const other = (await api("/projects", { method: "POST", body: { name: OTHER } })).project;
  await page.goto("/images");
  await page.getByRole("button", { name: "Upload image" }).click();
  const dialog = page.getByTestId("image-upload");
  await field(page, "Project").selectOption({ label: "default" });
  // 2 MiB of zeros: a raw disk image, sent in one range.
  await field(page, "Image file").setInputFiles({ name: NAME, mimeType: "application/octet-stream", buffer: Buffer.alloc(2 << 20) });
  if (process.env.UI_SHOTS) await page.screenshot({ path: `${process.env.UI_SHOTS}/upload-form.png` });
  await dialog.getByRole("button", { name: "Upload" }).click();
  await expect(dialog).toBeHidden({ timeout: 60_000 });

  // A project image: ready, named in its project.
  const row = page.getByTestId("disk-images").locator("tr").filter({ hasText: NAME });
  await expect(row).toContainText("Ready");
  await expect(row.getByTestId("image-project")).toHaveText("in default");
  const img = ((await api<{ images?: any[] }>("/images")).images ?? []).find((x) => x.name === NAME);
  expect(img?.project, JSON.stringify(img)).toBeTruthy();
  expect(img?.source?.upload, JSON.stringify(img)).toBeDefined();

  // Shared with the other project.
  await row.getByRole("button", { name: "Share…" }).click();
  const share = page.getByTestId("image-share");
  await share.getByLabel(OTHER).check();
  await share.getByRole("button", { name: "Save" }).click();
  await expect(share).toBeHidden();
  await expect(row.getByTestId("image-project")).toHaveText(`in default, shared with ${OTHER}`);
  const shared = await api(`/images/${img.id}`);
  expect(shared.shared_with ?? shared.image?.shared_with).toEqual([other.id]);
  if (process.env.UI_SHOTS) await page.screenshot({ path: `${process.env.UI_SHOTS}/upload-shared.png`, fullPage: true });

  // And deleted from its row (the fixture accepts the confirm()).
  await row.getByRole("button", { name: "Delete" }).click();
  await expect(row).toHaveCount(0, { timeout: 30_000 });
});

test("a stopped upload is resumed from its row", async ({ page }) => {
  // Started over the API and nothing sent: the row offers to send it.
  const size = 2 << 20;
  const started = await api("/projects/default/images/uploads", { method: "POST", body: { name: NAME, size_bytes: size } });
  const id = started.image.id;
  await page.goto("/images");
  const row = page.getByTestId("disk-images").locator("tr").filter({ hasText: NAME });
  await expect(row).toContainText("Uploading");
  await row.getByRole("button", { name: "Resume upload…" }).click();
  // A file of another size is refused before anything is sent.
  await field(page, "Image file").setInputFiles({ name: NAME, mimeType: "application/octet-stream", buffer: Buffer.alloc(1 << 20) });
  const dialog = page.getByTestId("image-upload");
  await dialog.getByRole("button", { name: "Resume" }).click();
  await expect(dialog).toContainText("Pick the same files");
  await field(page, "Image file").setInputFiles({ name: NAME, mimeType: "application/octet-stream", buffer: Buffer.alloc(size) });
  await dialog.getByRole("button", { name: "Resume" }).click();
  await expect(dialog).toBeHidden({ timeout: 60_000 });
  await expect(row).toContainText("Ready");
  const img = await api(`/images/${id}`);
  expect(img.status?.state ?? img.image?.status?.state, JSON.stringify(img)).toBe("IMAGE_STATE_READY");
});
