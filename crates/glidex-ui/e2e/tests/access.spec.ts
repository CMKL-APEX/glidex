// The access-control pages (spec/11-security.md §15 S6) as a system-admin:
// projects with members and quotas, tokens, site policies with validate,
// simulate and save, and the audit log. No VM is booted.
import { api, del, expect, test } from "../fixtures";

test.use({ ignoredConsoleErrors: /status of 4\d\d/ });

const PROJECT = "e2e-proj";
const TENANT = "e2e-org";
const TENANT_PROJECT = "e2e-org-proj";

async function cleanup() {
  for (const p of ((await api<{ projects?: any[] }>("/projects")).projects ?? []).filter((x) => [PROJECT, TENANT_PROJECT].includes(x.name))) {
    await del(`/projects/${p.id}`);
  }
  const t = ((await api<{ tenants?: any[] }>("/tenants")).tenants ?? []).find((x) => x.slug === TENANT);
  if (t) await del(`/tenants/${t.id}`);
  for (const t of ((await api<{ tokens?: any[] }>("/tokens")).tokens ?? []).filter((t) => t.name.startsWith("e2e-"))) await del(`/tokens/${t.id}`);
  const policies = await api("/authz/policies");
  for (const s of (policies.site ?? []).filter((s: any) => s.id.startsWith("site.e2e"))) {
    await del(`/authz/policies/${s.id}?version=${s.version}`);
  }
}

test.beforeAll(cleanup);
test.afterAll(cleanup);

test("projects: create, members, quotas, delete", async ({ page }) => {
  const me = await api("/auth/whoami");
  await page.goto("/projects");
  await expect(page.getByRole("link", { name: "default", exact: true })).toBeVisible();

  await page.getByRole("button", { name: "+ Create Project" }).click();
  await page.getByLabel("Name").fill(PROJECT);
  await page.getByLabel("Description").fill("made by the e2e suite");
  await page.getByRole("button", { name: "Create Project", exact: true }).click();
  await page.getByRole("link", { name: PROJECT, exact: true }).click();
  await expect(page.getByRole("heading", { name: PROJECT })).toBeVisible();

  // Give the test user the editor role, then take it away.
  const members = page.locator("section", { has: page.getByRole("heading", { name: "Members" }) });
  await expect(members.getByText("No role links.")).toBeVisible();
  await members.locator("select").nth(0).selectOption("role.editor");
  await members.locator("select").nth(2).selectOption(me.user.id);
  await members.getByRole("button", { name: "Add role" }).click();
  await expect(members.locator("tbody").getByText("editor", { exact: true })).toBeVisible();
  await expect(members.getByRole("cell", { name: me.user.display_name })).toBeVisible();
  await members.getByRole("button", { name: "Remove" }).click();
  await expect(members.getByText("No role links.")).toBeVisible();

  await page.getByRole("button", { name: "Edit quotas" }).click();
  await page.locator("#quota-vms").fill("5");
  await page.getByRole("button", { name: "Save quotas" }).click();
  await expect(page.getByText("/ 5", { exact: true })).toBeVisible();
  const p = ((await api<{ projects?: any[] }>("/projects")).projects ?? []).find((x) => x.name === PROJECT);
  expect(p.quotas.vms).toBe(5);

  await page.getByRole("button", { name: "Delete project" }).click();
  await expect(page).toHaveURL(/\/projects$/);
  await expect(page.getByRole("link", { name: PROJECT, exact: true })).toHaveCount(0);
});

test("projects: create one in another tenant; the picker and the list sort them by tenant", async ({ page }) => {
  const { tenant } = await api("/tenants", { method: "POST", body: { slug: TENANT, display_name: "E2E Org" } });
  expect(tenant?.id).toBeTruthy();
  // Its members create its projects (base.tenant-boundary): join it as its administrator.
  const me = await api("/auth/whoami");
  const principal = { type: "User", id: me.user.id };
  await api(`/tenants/${tenant.id}/members`, { method: "POST", body: { principal } });
  await api(`/tenants/${tenant.id}/bindings`, { method: "POST", body: { role: "role.tenant-admin", principal } });
  await page.goto("/projects");
  // One tenant among the caller's projects: no filter yet.
  await expect(page.getByLabel("Tenant", { exact: true })).toHaveCount(0);

  await page.getByRole("button", { name: "+ Create Project" }).click();
  const field = page.locator("#project-tenant");
  // It starts at the selected project's tenant.
  await expect(field).toHaveValue("default");
  await field.selectOption(tenant.id);
  await page.getByLabel("Name").fill(TENANT_PROJECT);
  await page.getByRole("button", { name: "Create Project", exact: true }).click();
  await expect(page.getByRole("link", { name: TENANT_PROJECT, exact: true })).toBeVisible();
  const made = ((await api<{ projects?: any[] }>("/projects")).projects ?? []).find((x) => x.name === TENANT_PROJECT);
  expect(made.tenant_id).toBe(tenant.id);

  // The list filters by tenant, in the address too.
  const filter = page.locator("#projects-tenant");
  await filter.selectOption(tenant.id);
  await expect(page).toHaveURL(new RegExp(`tenant=${tenant.id}`));
  await expect(page.getByRole("link", { name: TENANT_PROJECT, exact: true })).toBeVisible();
  await expect(page.getByRole("link", { name: "default", exact: true })).toHaveCount(0);
  await filter.selectOption("");
  await expect(page.getByRole("link", { name: "default", exact: true })).toBeVisible();

  // The header's picker puts each tenant's projects under its name.
  await page.reload();
  const picker = page.getByLabel("Project", { exact: true });
  await expect(picker.locator(`optgroup[label="${TENANT}"] option`)).toHaveText([TENANT_PROJECT]);
  await expect(picker.locator('optgroup[label="default"] option', { hasText: "default" })).toHaveCount(1);

  await del(`/projects/${made.id}`);
  await del(`/tenants/${tenant.id}`);
});

test("tokens: the secret is shown once; revoke", async ({ page }) => {
  await page.goto("/tokens");
  await page.getByRole("button", { name: "+ Create Token" }).click();
  await page.getByLabel("Name").fill("e2e-token");
  await page.getByRole("button", { name: "Create Token", exact: true }).click();
  const secret = page.getByLabel("New token");
  await expect(secret).toHaveValue(/^gxt_[A-Za-z0-9]+$/);
  await expect(page.getByText("only once")).toBeVisible();
  await page.getByRole("button", { name: "Done" }).click();
  await expect(page.getByLabel("New token")).toHaveCount(0);

  const row = page.locator("tr", { hasText: "e2e-token" });
  await expect(row).toBeVisible();
  await row.getByRole("button", { name: "Revoke" }).click();
  await expect(page.locator("tr", { hasText: "e2e-token" })).toHaveCount(0);
});

test("policies: validate, simulate, save and delete a site policy", async ({ page }) => {
  const id = "site.e2e-console";
  await page.goto("/policies");
  await expect(page.getByText("base.step-up")).toBeVisible();

  await page.getByRole("button", { name: "+ New site policy" }).click();
  await page.locator("#policy-id").fill(id);
  const text = page.getByLabel("Policy text");

  await text.fill(`@id("${id}")\nforbid (principal, action == Glidex::Action::"noSuchAction", resource);`);
  await page.getByRole("button", { name: "Validate" }).click();
  await expect(page.getByText("Invalid")).toBeVisible();

  // Forbid consoles for everyone: the simulator shows the change.
  await text.fill(`@id("${id}")\nforbid (principal, action == Glidex::Action::"openConsole", resource);`);
  await page.getByRole("button", { name: "Validate" }).click();
  await expect(page.getByText("Valid against the schema.")).toBeVisible();

  const projects: any[] = (await api("/projects")).projects ?? [];
  const dflt = projects.find((p) => p.name === "default");
  const sim = page.locator("section", { has: page.getByRole("heading", { name: "Simulate" }) });
  await sim.locator("input[list=policy-actions]").fill("createVm");
  await sim.getByRole("button", { name: "+ Add request" }).click();
  await sim.locator("input[list=policy-actions]").fill("readProject");
  await sim.getByRole("button", { name: "+ Add request" }).click();
  // The resource id defaults to the selected project.
  await expect(sim.getByText(`Project:${dflt.id.slice(0, 12)}`).first()).toBeVisible();
  await sim.getByRole("button", { name: "Run simulation" }).click();
  await expect(sim.getByText("allow").first()).toBeVisible();

  await page.getByRole("button", { name: "Save" }).click();
  // Slow in a debug build: see the delete below.
  await expect(page.getByText(/Saved as version 1/)).toBeVisible({ timeout: 30_000 });
  const listing = await api("/authz/policies");
  expect((listing.site ?? []).map((s: any) => s.id)).toContain(id);

  // A stale version is refused with a conflict.
  const stale = await page.evaluate(
    async ([pid, csrf]) =>
      (
        await fetch(`/api/authz/policies/${pid}`, {
          method: "PUT",
          headers: { "Content-Type": "application/json", "X-Glidex-CSRF": csrf },
          body: JSON.stringify({ text: `@id("${pid}")\nforbid (principal, action == Glidex::Action::"openConsole", resource);`, version: 0 }),
        })
      ).status,
    [id, (await page.evaluate(() => fetch("/api/auth/whoami").then((r) => r.json()))).csrf] as const,
  );
  expect(stale).toBe(409);

  await page.getByRole("button", { name: "History" }).click();
  await expect(page.getByText("v1", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Load into editor" }).click();

  await page.getByRole("button", { name: "Delete" }).click();
  // A policy write checks the whole policy set against the schema, twice
  // for a delete: seconds in a debug build. The page clears once it is done.
  await expect(page.getByText("Choose a policy to view it")).toBeVisible({ timeout: 30_000 });
  await expect.poll(async () => ((await api("/authz/policies")).site ?? []).map((s: any) => s.id)).not.toContain(id);
});

test("audit: lists recent writes", async ({ page }) => {
  await page.goto("/audit");
  await expect(page.getByRole("heading", { name: "Audit log" })).toBeVisible();
  // Earlier tests created and deleted things.
  await expect(page.locator("td", { hasText: /^createProject$|^writePolicy$|^manageTeams$/ }).first()).toBeVisible();
});

test("system roles: grant and remove; no host scope on a standalone host", async ({ page }) => {
  const me = await api("/auth/whoami");
  const auditor = async () =>
    ((await api<{ bindings?: any[] }>("/system/bindings")).bindings ?? []).filter(
      (b) => b.role === "role.auditor" && b.principal?.id === me.user.id,
    );
  for (const b of await auditor()) await del(`/system/bindings/${b.id}`);

  await page.goto("/directory/access");
  const card = page.locator("section", { has: page.getByRole("heading", { name: "System roles" }) });
  await expect(card.locator("tbody")).toBeVisible();
  // One host: every role is host-wide, so there is nothing to scope.
  await expect(card.getByLabel("Scope")).toHaveCount(0);
  await expect(card.getByRole("columnheader", { name: "Scope" })).toHaveCount(0);
  await card.locator("select").nth(0).selectOption("role.auditor");
  await card.locator("select").nth(2).selectOption(me.user.id);
  await card.getByRole("button", { name: "Add role" }).click();
  const row = card.locator("tbody tr", { hasText: "auditor" });
  await expect(row).toHaveCount(1);
  const [b] = await auditor();
  expect(b.resource.type).toBe("Cluster");

  await row.getByRole("button", { name: "Remove" }).click();
  await expect(row).toHaveCount(0);
  expect(await auditor()).toHaveLength(0);
});

// spec/19-tenancy.md D101: directory roles on Users & roles, given and
// removed like system roles.
test("directory roles: grant and remove", async ({ page }) => {
  const me = await api("/auth/whoami");
  const dirId = me.user.directory_id || "local";
  const auditor = async () =>
    ((await api<{ bindings?: any[] }>(`/directories/${dirId}/bindings`)).bindings ?? []).filter(
      (b) => b.role === "role.directory-auditor" && b.principal?.id === me.user.id,
    );
  for (const b of await auditor()) await del(`/directories/${dirId}/bindings/${b.id}`);

  await page.goto("/directory/access");
  const card = page.locator("section", { has: page.getByRole("heading", { name: "Directory roles" }) });
  // The first administrator's own directory-admin, from the first start.
  await expect(card.locator("tbody tr", { hasText: "directory-admin" }).first()).toBeVisible();
  await card.locator("select").nth(0).selectOption("role.directory-auditor");
  await card.locator("select").nth(2).selectOption(me.user.id);
  await card.getByRole("button", { name: "Add role" }).click();
  const row = card.locator("tbody tr", { hasText: "directory-auditor" });
  await expect(row).toHaveCount(1);
  expect(await auditor()).toHaveLength(1);

  await row.getByRole("button", { name: "Remove" }).click();
  await expect(row).toHaveCount(0);
  expect(await auditor()).toHaveLength(0);
});

// spec/19-tenancy.md D77: a directory administrator adds someone by email;
// the account and its tenant role are there before they ever sign in.
test("users: add one by email before they sign in", async ({ page }) => {
  const CONNECTOR = "e2e-preadd";
  const EMAIL = "e2e-preadd@example.org";
  const gone = async () => {
    for (const u of ((await api<{ users?: any[] }>("/users")).users ?? []).filter((u) => u.email === EMAIL)) await del(`/users/${u.id}`);
    await del(`/connectors/${CONNECTOR}`);
  };
  await gone();
  try {
    await api("/connectors", {
      method: "POST",
      body: {
        connector: {
          id: CONNECTOR,
          display_name: "E2E SSO",
          jit: false,
          oidc: { issuer: "https://idp.example.org", client_id: "glidex", allowed_domains: ["example.org"] },
        },
      },
    });
    await page.goto("/directory/access");
    const users = page.locator("section", { has: page.getByRole("heading", { name: "Users" }) });
    await users.getByRole("button", { name: "Add user" }).click();
    const form = users.getByRole("form", { name: "Add user" });
    await form.getByLabel("Email").fill(EMAIL);
    await form.getByLabel("Role").selectOption("role.tenant-auditor");
    await form.getByLabel("Sign in with").selectOption(CONNECTOR);
    await form.getByRole("button", { name: "Add", exact: true }).click();
    await expect(page.getByRole("status")).toContainText(`Added ${EMAIL}`);
    const row = users.locator("tbody tr", { hasText: EMAIL });
    await expect(row).toContainText("not signed in yet");
    await expect(row).toContainText("E2E SSO");
    await expect(row).toContainText("e2e-preadd");
    const u = ((await api<{ users?: any[] }>("/users")).users ?? []).find((u) => u.email === EMAIL);
    expect(u).toMatchObject({ display_name: "e2e-preadd", pending_connector: CONNECTOR });

    // Twice is refused, with why.
    await users.getByRole("button", { name: "Add user" }).click();
    await form.getByLabel("Email").fill(EMAIL);
    await form.getByLabel("Sign in with").selectOption(CONNECTOR);
    await form.getByRole("button", { name: "Add", exact: true }).click();
    await expect(page.getByText(/already pre-added/)).toBeVisible();
  } finally {
    await gone();
  }
});
