// The directory page's Kubernetes card (spec/29-workload-identity.md W21):
// the audience and project it sends, and what it shows. The answer is
// mocked, as the e2e host may have no issuer URL.
import { expect, RpcCode, rpcRoute, test, waitForRpc } from "../fixtures";

const method = "glidex.directory.v1.SigningKeyService/GetKubernetesAuthentication";

test("the directory's Kubernetes card shows the authenticator configuration", async ({ page }) => {
  await rpcRoute(page, method, (req) => ({
    message: {
      issuer: "https://glidex.example.org/d/local",
      trust_domain: "local.glidex.example.org",
      authentication_configuration: `apiVersion: apiserver.config.k8s.io/v1\nkind: AuthenticationConfiguration\njwt:\n  - issuer:\n      audiences:\n        - "${req.audience}"\n`,
      role_binding: `kind: RoleBinding\n# glidex:project:${req.tenant}/${req.project}\n`,
    },
  }));
  await page.goto("/directory");
  const form = page.getByTestId("kubernetes-form");
  await form.getByLabel("Audience (the API server's URL)").fill("https://k8s.example.org:6443");
  await form.getByLabel("Project for the example binding (tenant/project, optional)").fill("acme/web");
  const [body] = await Promise.all([
    waitForRpc(page, method),
    form.getByRole("button", { name: "Show configuration" }).click(),
  ]);
  expect(body).toMatchObject({ audience: "https://k8s.example.org:6443", tenant: "acme", project: "web" });
  const out = page.getByTestId("kubernetes-config");
  await expect(out).toContainText("kind: AuthenticationConfiguration");
  await expect(out).toContainText('- "https://k8s.example.org:6443"');
  await expect(out).toContainText("glidex:project:acme/web");
  await expect(page.getByRole("button", { name: "Copy" })).toBeVisible();
});

test("the Kubernetes card says why it has nothing to show", async ({ page }) => {
  await rpcRoute(page, method, () => ({
    error: { code: RpcCode.FAILED_PRECONDITION, reason: "no_issuer", message: "the directory has no issuer URL", httpStatus: 409 },
  }));
  await page.goto("/directory");
  const form = page.getByTestId("kubernetes-form");
  await form.getByLabel("Audience (the API server's URL)").fill("kubernetes");
  await form.getByRole("button", { name: "Show configuration" }).click();
  await expect(page.getByText("the directory has no issuer URL")).toBeVisible();
  await expect(page.getByTestId("kubernetes-config")).toHaveCount(0);
});
