// The directory page's Vault card (spec/29-workload-identity.md W25): the
// audience and project it sends, and the commands it shows. The answer is
// mocked, as the e2e host may have no issuer URL.
import { expect, RpcCode, rpcRoute, test, waitForRpc } from "../fixtures";

const method = "glidex.directory.v1.SigningKeyService/GetVaultAuthentication";

test("the directory's Vault card shows the mount's config and the project's role", async ({ page }) => {
  await rpcRoute(page, method, (req) => ({
    message: {
      issuer: "https://glidex.example.org/d/local",
      trust_domain: "local.glidex.example.org",
      config: `{\n  "oidc_discovery_url": "https://glidex.example.org/d/local"\n}`,
      role_name: `${req.tenant}-${req.project}`,
      role: `{\n  "bound_audiences": [\n    "${req.audience}"\n  ]\n}`,
    },
  }));
  await page.goto("/directory");
  const form = page.getByTestId("vault-form");
  await form.getByLabel("Audience (what the guests ask for)").fill("vault.example.org");
  await form.getByLabel("Project (tenant/project)").fill("acme/web");
  const [body] = await Promise.all([
    waitForRpc(page, method),
    form.getByRole("button", { name: "Show commands" }).click(),
  ]);
  expect(body).toMatchObject({ audience: "vault.example.org", tenant: "acme", project: "web" });
  const out = page.getByTestId("vault-config");
  await expect(out).toContainText("bao write auth/jwt/config - <<'GLIDEX'");
  await expect(out).toContainText('"oidc_discovery_url": "https://glidex.example.org/d/local"');
  await expect(out).toContainText("bao write auth/jwt/role/acme-web - <<'GLIDEX'");
  await expect(out).toContainText('"vault.example.org"');
  await expect(page.getByRole("button", { name: "Copy" })).toBeVisible();
});

test("the Vault card says why it has nothing to show", async ({ page }) => {
  await rpcRoute(page, method, () => ({
    error: { code: RpcCode.FAILED_PRECONDITION, reason: "no_issuer", message: "the directory has no issuer URL", httpStatus: 409 },
  }));
  await page.goto("/directory");
  const form = page.getByTestId("vault-form");
  await form.getByLabel("Audience (what the guests ask for)").fill("vault");
  await form.getByLabel("Project (tenant/project)").fill("acme/web");
  await form.getByRole("button", { name: "Show commands" }).click();
  await expect(page.getByText("the directory has no issuer URL")).toBeVisible();
  await expect(page.getByTestId("vault-config")).toHaveCount(0);
});
