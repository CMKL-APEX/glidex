// OP4's operations in the UI (spec/34-operations.md, OP4 task 4): a node's
// page follows its evacuation (D33–D35), with each VM's outcome, Cancel and
// the VMs left at its end, and its detach (D36), with Abort; the Cluster
// page follows a CA rotation (D37) with no Cancel (D38). They are found by
// their target and shown from feature level 6 (D32). The cluster, its
// nodes and the operations are mocked in front of the scratch control plane.
import type { Page } from "@playwright/test";
import { expect, RpcCode, rpcRoute, test, type RpcReply } from "../fixtures";

// The mocked node's host-only calls reach a node the scratch control plane
// doesn't know: the browser logs each as a failed load.
test.use({ ignoredConsoleErrors: /Failed to load resource/ });

const ok = (message: unknown): RpcReply => ({ message });
const CLUSTER_SVC = "glidex.cluster.v1.ClusterService";
const NODE_SVC = "glidex.cluster.v1.NodeService";
const OPS = "glidex.operation.v1.OperationService";
const HOST_NET = "glidex.host.v1.HostNetworkService";

const S1 = "11111111-1111-4111-8111-111111111111";
const A1 = "22222222-2222-4222-8222-222222222222";
const EVAC = "0123456789abcdef";
const DETACH = "1123456789abcdef";
const ROTATE = "2123456789abcdef";
const CERT_UNTIL = "2033-05-18T03:33:20Z";

function node(id: string, name: string, role: "server" | "agent", phase = "NODE_PHASE_ACTIVE") {
  return {
    meta: { id, name, created_at: "2026-09-21T14:13:20Z", generation: "1", resource_version: "1" },
    spec: { name, role: role === "server" ? "NODE_ROLE_SERVER" : "NODE_ROLE_AGENT" },
    status: {
      phase,
      ready: "CONDITION_STATUS_TRUE",
      advertise: role === "server" ? "192.0.2.11:8842" : "192.0.2.12:8842",
      versions: { glidex: "0.1.0" },
      capacity: { cpus: 8, memory_mib: "16384" },
      allocatable: { cpus: 7, memory_mib: "14336" },
      features: { kvm: true, hypervisors: ["cloudhypervisor"], arch: "x86_64" },
    },
  };
}

const now = () => String(Math.floor(Date.now() / 1000));

type Asked = { method: string; req: any }[];

interface World {
  featureLevel: number;
  a1Phase?: string;
  /** The operations `ListOperations` answers, newest first. */
  operations: () => Record<string, unknown>[];
  /** `GetOperation`'s answer for an id. */
  get: (id: string) => { operation: Record<string, unknown>; children?: unknown[] } | undefined;
}

/** A two-node cluster at `featureLevel`, everything allowed, no live
 * stream (the pages poll), and the operations as `world` answers them. */
async function mock(page: Page, world: World): Promise<Asked> {
  const asked: Asked = [];
  const record = (method: string) => (req: any) => asked.push({ method, req });
  await rpcRoute(page, "glidex.access.v1.AuthzService/Allowed", (req) =>
    ok({ allowed: (req.resources ?? []).map(() => ({ actions: req.actions ?? [] })) }),
  );
  await rpcRoute(page, "glidex.watch.v1.WatchService/Watch", () => ({
    error: { code: RpcCode.UNAVAILABLE, reason: "too_many_watchers", message: "poll", httpStatus: 503 },
  }));
  const nodes = () => [node(S1, "s1", "server"), node(A1, "a1", "agent", world.a1Phase)];
  await rpcRoute(page, `${NODE_SVC}/ListNodes`, () => ok({ nodes: nodes() }));
  await rpcRoute(page, `${NODE_SVC}/GetNode`, (req) => ok({ node: nodes().find((n) => n.meta.id === req.id) }));
  await rpcRoute(page, `${NODE_SVC}/ListDepartures`, () => ok({}));
  await rpcRoute(page, `${CLUSTER_SVC}/GetOvnOverview`, () => ok({}));
  await rpcRoute(page, "glidex.cluster.v1.ImportService/ListImports", () => ok({}));
  await rpcRoute(page, `${CLUSTER_SVC}/GetClusterStatus`, () =>
    ok({
      clustered: true,
      cluster_id: "c0ffee00-0000-4000-8000-000000000001",
      node_id: S1,
      name: "s1",
      role: "NODE_ROLE_SERVER",
      feature_level: world.featureLevel,
      ca: { signing: "ab".repeat(32), not_after: CERT_UNTIL },
      nodes: [
        { id: S1, name: "s1", role: "NODE_ROLE_SERVER", phase: "NODE_PHASE_ACTIVE", ready: "CONDITION_STATUS_TRUE", cert: { current_ca: true, not_after: CERT_UNTIL } },
        { id: A1, name: "a1", role: "NODE_ROLE_AGENT", phase: "NODE_PHASE_ACTIVE", ready: "CONDITION_STATUS_TRUE", cert: { current_ca: true, not_after: CERT_UNTIL } },
      ],
    }),
  );
  // The node's own networking, quietly: its netd isn't reachable.
  await rpcRoute(page, `${HOST_NET}/GetOvsStatus`, () => ok({ netd: { available: false } }));
  await rpcRoute(page, `${HOST_NET}/ListBridges`, () => ok({ bridges: [] }));
  await rpcRoute(page, `${HOST_NET}/ListUplinks`, () => ok({ uplinks: [] }));

  await rpcRoute(page, `${OPS}/ListOperations`, (req) => {
    record("ListOperations")(req);
    return ok({ operations: world.operations().filter((o) => (!req.kind || o.kind === req.kind) && (!req.target || o.target === req.target)) });
  });
  await rpcRoute(page, `${OPS}/GetOperation`, (req) => {
    record("GetOperation")(req);
    const v = world.get(req.id);
    return v ? ok(v) : { error: { code: RpcCode.NOT_FOUND, reason: "not_found", message: "no such operation", httpStatus: 404 } };
  });
  await rpcRoute(page, `${OPS}/CancelOperation`, (req) => {
    record("CancelOperation")(req);
    return ok({ operation: { ...world.get(req.id)?.operation, cancel_requested_by: "api:someone" } });
  });
  return asked;
}

const sent = (asked: Asked, method: string) => asked.filter((a) => a.method === method).map((a) => a.req);

function evacuation(extra: Record<string, unknown> = {}) {
  return {
    id: EVAC,
    kind: "evacuate",
    target: `node:${A1}`,
    state: "OPERATION_STATE_RUNNING",
    phase: "migrating",
    unit: "vms",
    done: "1",
    total: "3",
    message: "migrating web off a1; 1 of 3 dealt with",
    started_unix: now(),
    created_by: "api:someone",
    ...extra,
  };
}

const CHILDREN = [
  { vm: "v-db", name: "db", operation: "aaaaaaaaaaaaaaaa", outcome: "moved", reason: "to node s1" },
  { vm: "v-web", name: "web", operation: "bbbbbbbbbbbbbbbb", outcome: "migrating" },
  { vm: "v-gpu", name: "gpu", outcome: "waiting" },
];

test("Evacuate starts the node's evacuation, which its page follows and cancels", async ({ page }) => {
  let started = false;
  let op: Record<string, unknown> = evacuation();
  const asked = await mock(page, {
    featureLevel: 6,
    operations: () => (started ? [op] : []),
    get: (id) => (id === EVAC ? { operation: op, children: CHILDREN } : undefined),
  });
  await rpcRoute(page, `${NODE_SVC}/EvacuateNode`, (req) => {
    asked.push({ method: "EvacuateNode", req });
    started = true;
    return ok({ node: "a1", phase: "NODE_PHASE_DRAINING", operation: op, children: CHILDREN });
  });

  await page.goto(`/hosts/${A1}`);
  await page.getByLabel("Operations on a1", { exact: true }).selectOption({ label: "Evacuate…" });
  await expect(page.getByRole("heading", { name: "Evacuate a1" })).toBeVisible();
  await page.getByRole("button", { name: "Evacuate", exact: true }).click();
  await expect.poll(() => sent(asked, "EvacuateNode")).toEqual([expect.objectContaining({ id: A1 })]);

  const status = page.getByTestId("node-evacuation");
  await expect(status).toContainText("Evacuating a1: migrating.");
  await expect(status.getByTestId("node-evacuation-message")).toHaveText("migrating web off a1; 1 of 3 dealt with");
  await expect(status.getByTestId("node-evacuation-progress")).toContainText("1 of 3 VMs dealt with");
  await expect(status.getByRole("progressbar")).toHaveAttribute("aria-valuenow", "1");
  const rows = status.getByTestId("evacuation-children");
  await expect(rows.getByRole("row", { name: /db/ })).toContainText("moved");
  await expect(rows.getByRole("row", { name: /db/ })).toContainText("to node s1");
  await expect(rows.getByRole("row", { name: /web/ })).toContainText("bbbbbbbbbbbbbbbb");
  await expect(rows.getByRole("row", { name: /gpu/ })).toContainText("waiting");
  await expect(rows.getByRole("link", { name: "web" })).toHaveAttribute("href", "/vms/v-web");

  // Cancel goes through the operation; once it records the ask, the button
  // says so and can't be pressed again.
  await status.getByRole("button", { name: "Cancel evacuation" }).click();
  await expect.poll(() => sent(asked, "CancelOperation")).toEqual([expect.objectContaining({ id: EVAC })]);
  op = evacuation({ phase: "cancelling", cancel_requested_by: "api:someone", message: "cancelling: waiting for the migration of web to end" });
  const cancelling = status.getByRole("button", { name: "Cancelling…" });
  await expect(cancelling).toBeVisible({ timeout: 10_000 });
  await expect(cancelling).toBeDisabled();
});

test("an evacuation that left VMs lists them and why, and the stopped ones", async ({ page }) => {
  const message =
    "gpu (it passes through a device); started here during the evacuation: none; stopped, still placed here: old (`gxctl place` moves one)";
  const op = evacuation({
    state: "OPERATION_STATE_FAILED",
    phase: "left",
    done: "3",
    total: "3",
    message,
    finished_unix: now(),
  });
  const children = [
    { vm: "v-db", name: "db", operation: "aaaaaaaaaaaaaaaa", outcome: "moved", reason: "to node s1" },
    { vm: "v-web", name: "web", operation: "bbbbbbbbbbbbbbbb", outcome: "moved", reason: "to node s1" },
    { vm: "v-gpu", name: "gpu", outcome: "left", reason: "it passes through a device" },
  ];
  await mock(page, {
    featureLevel: 6,
    a1Phase: "NODE_PHASE_DRAINING",
    operations: () => [op],
    get: (id) => (id === EVAC ? { operation: op, children } : undefined),
  });
  await page.goto(`/hosts/${A1}`);
  const status = page.getByTestId("node-evacuation");
  await expect(status).toContainText("The evacuation of a1 left VMs on it.");
  await expect(status.getByTestId("node-evacuation-message")).toContainText("stopped, still placed here: old");
  const rows = status.getByTestId("evacuation-children");
  await expect(rows.getByRole("row", { name: /gpu/ })).toContainText("left");
  await expect(rows.getByRole("row", { name: /gpu/ })).toContainText("it passes through a device");
  await expect(status.getByRole("button", { name: "Cancel evacuation" })).toHaveCount(0);
  await status.getByRole("button", { name: "Dismiss" }).click();
  await expect(status).toHaveCount(0);
});

test("below feature level 6 there is no Evacuate, and no operation is looked for", async ({ page }) => {
  const asked = await mock(page, { featureLevel: 5, operations: () => [evacuation()], get: () => undefined });
  await page.goto(`/hosts/${A1}`);
  const menu = page.getByLabel("Operations on a1", { exact: true });
  await expect(menu.locator("option", { hasText: "Drain" })).toHaveCount(1);
  await expect(menu.locator("option", { hasText: "Evacuate…" })).toHaveCount(0);
  await expect(page.getByTestId("node-evacuation")).toHaveCount(0);
  expect(sent(asked, "ListOperations")).toEqual([]);
});

test("a node's detach is followed on its page, and aborted through its operation", async ({ page }) => {
  let op: Record<string, unknown> = {
    id: DETACH,
    kind: "detach",
    target: `node:${A1}`,
    state: "OPERATION_STATE_RUNNING",
    phase: "frozen",
    message: "waiting for a1 to take its bundle",
    started_unix: now(),
    created_by: "api:someone",
  };
  const asked = await mock(page, {
    featureLevel: 6,
    a1Phase: "NODE_PHASE_DEPARTING",
    operations: () => [op],
    get: (id) => (id === DETACH ? { operation: op } : undefined),
  });
  await page.goto(`/hosts/${A1}`);
  const status = page.getByTestId("node-detach");
  await expect(status).toContainText("Detaching a1: frozen.");
  await expect(status.getByTestId("node-detach-message")).toHaveText("waiting for a1 to take its bundle");
  expect(sent(asked, "ListOperations")).toContainEqual(expect.objectContaining({ kind: "detach", target: `node:${A1}` }));

  await status.getByRole("button", { name: "Abort the detach" }).click();
  await expect.poll(() => sent(asked, "CancelOperation")).toEqual([expect.objectContaining({ id: DETACH })]);
  op = { ...op, state: "OPERATION_STATE_CANCELLED", phase: "aborted", message: "aborted; a1 stays in the cluster", finished_unix: now(), cancel_requested_by: "api:someone" };
  await expect(status).toContainText("The detach of a1 was aborted.", { timeout: 10_000 });
  await expect(status.getByRole("button", { name: "Abort the detach" })).toHaveCount(0);
});

test("the Cluster page follows a CA rotation, with no Cancel", async ({ page }) => {
  const op = {
    id: ROTATE,
    kind: "rotate-ca",
    target: "cluster",
    state: "OPERATION_STATE_RUNNING",
    phase: "renewing",
    unit: "nodes",
    done: "1",
    total: "2",
    message: "the old CA retires by 2026-12-13T10:00:00Z",
    started_unix: now(),
    created_by: "system:ca",
  };
  const asked = await mock(page, { featureLevel: 6, operations: () => [op], get: (id) => (id === ROTATE ? { operation: op } : undefined) });
  await page.goto("/cluster");
  const status = page.getByTestId("ca-rotation");
  await expect(status).toContainText("Rotating the cluster CA: renewing. It can't be cancelled.");
  await expect(status).toContainText("started by system:ca");
  await expect(status.getByTestId("ca-rotation-progress")).toContainText("1 of 2 nodes renewed under the new CA");
  await expect(status.getByTestId("ca-rotation-message")).toHaveText("the old CA retires by 2026-12-13T10:00:00Z");
  await expect(status.getByRole("button")).toHaveCount(0);
  expect(sent(asked, "ListOperations")).toContainEqual(expect.objectContaining({ kind: "rotate-ca", target: "cluster" }));
  expect(sent(asked, "CancelOperation")).toEqual([]);
});
