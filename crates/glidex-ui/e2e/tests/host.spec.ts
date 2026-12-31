// A standalone host is one node (`local`): the Cluster page says so and
// leads to its Host page, which a cluster node has too (spec/28-host-page.md
// W1). In a (mocked) cluster, another node's host-only calls name it (W2).
import { api, expect, rpcRoute, test } from "../fixtures";

test("a standalone host shows its node and its page", async ({ page }) => {
  await page.goto("/cluster");
  await expect(page.getByText("This host is standalone.")).toBeVisible();
  const card = page.getByTestId("this-host");
  await expect(card).toContainText(/CPUs/);
  await card.getByRole("link", { name: "Open this host's page" }).click();
  await expect(page).toHaveURL(/\/hosts\/[^/]+$/);
  await expect(page.getByRole("heading", { name: "Capacity" })).toBeVisible();
  // A standalone host isn't removed or detached from a cluster it isn't in.
  await expect(page.getByRole("button", { name: /^Remove/ })).toHaveCount(0);
  await expect(page.getByRole("button", { name: /^Detach/ })).toHaveCount(0);
});

test("the Host page has the host's networking, and the old address leads there", async ({ page }) => {
  const nodes = (await api<{ nodes?: any[] }>("/nodes")).nodes ?? [];
  const id = nodes[0]?.meta?.id;
  expect(id).toBeTruthy();
  await page.goto("/hosts");
  await expect(page).toHaveURL(new RegExp(`/hosts/${id}$`));
  await page.goto(`/cluster/nodes/${id}`);
  await expect(page).toHaveURL(new RegExp(`/hosts/${id}$`));
  await expect(page.getByRole("heading", { name: "Capacity" })).toBeVisible();
  const status = await api("/ovs/status");
  const section = page.getByRole("region", { name: "Host networking" });
  if (status?.netd?.available) {
    await expect(section.getByText("Open vSwitch:")).toBeVisible();
    if (status.netd.access === "NETD_ACCESS_FULL") await expect(section.getByRole("heading", { name: "glidex bridges" })).toBeVisible();
  } else {
    await expect(section.getByText(/glidex-netd is not reachable/)).toBeVisible();
  }
  // The Networking page keeps the networks and points here.
  await page.goto("/networking");
  await expect(page.getByText("Open vSwitch:")).toHaveCount(0);
  await page.getByTestId("host-networking-link").getByRole("link").click();
  await expect(page).toHaveURL(new RegExp(`/hosts/${id}$`));
});

test.describe("another node", () => {
  test.use({ ignoredConsoleErrors: /Failed to load resource/ });

  const S1 = "11111111-1111-4111-8111-111111111111";
  const A1 = "22222222-2222-4222-8222-222222222222";
  const node = (id: string, name: string, role: string) => ({
    meta: { id, name, created_at: "2026-09-21T14:13:20Z", generation: "1", resource_version: "1" },
    spec: { name, role },
    status: {
      phase: "NODE_PHASE_ACTIVE",
      ready: "CONDITION_STATUS_TRUE",
      versions: { glidex: "0.1.0" },
      capacity: { cpus: 8, memory_mib: "16384" },
      allocatable: { cpus: 7, memory_mib: "14336" },
      features: { kvm: true, hypervisors: ["cloudhypervisor"], arch: "x86_64" },
    },
  });

  test("its Host page asks the server for that node's networking", async ({ page }) => {
    const targets: Record<string, string | undefined> = {};
    await rpcRoute(page, "glidex.watch.v1.WatchService/Watch", () => ({
      error: { code: 14, reason: "too_many_watchers", message: "poll", httpStatus: 503 },
    }));
    await rpcRoute(page, "glidex.cluster.v1.NodeService/ListNodes", () => ({
      message: { nodes: [node(S1, "s1", "NODE_ROLE_SERVER"), node(A1, "a1", "NODE_ROLE_AGENT")] },
    }));
    await rpcRoute(page, "glidex.cluster.v1.NodeService/GetNode", (req) => (req.id === A1 ? { message: { node: node(A1, "a1", "NODE_ROLE_AGENT") } } : undefined));
    await rpcRoute(page, "glidex.cluster.v1.ClusterService/GetClusterStatus", () => ({
      message: { clustered: true, cluster_id: "c", node_id: S1, name: "s1", role: "NODE_ROLE_SERVER" },
    }));
    const host = "glidex.host.v1.HostNetworkService";
    await rpcRoute(page, `${host}/GetOvsStatus`, (_req, route) => {
      targets.GetOvsStatus = route.request().headers()["x-glidex-target-node"];
      return {
        message: {
          netd: { available: true, access: "NETD_ACCESS_FULL" },
          host: { ovs_installed: true, ovs_running: true, ovs_version: "3.9.9-a1" },
          // Two IPoIB ports in one subnet, one address held by another rule
          // (spec/09-networking.md §8.6).
          source_routes: {
            subnets: [
              {
                subnet: "10.40.1.0/24",
                managed: true,
                ports: [
                  { ifname: "ib0", table: 4200, addresses: [{ address: "10.40.1.5", state: "SOURCE_ADDRESS_STATE_OK" }], rp_filter: 1, arp_ignore: 1, arp_announce: 2 },
                  {
                    ifname: "ib1",
                    addresses: [{ address: "10.40.1.6", state: "SOURCE_ADDRESS_STATE_CONFLICT", conflict: "priority 100 from 10.40.1.6 lookup 101" }],
                  },
                ],
              },
            ],
          },
        },
      };
    });
    await rpcRoute(page, `${host}/ListBridges`, (_req, route) => {
      targets.ListBridges = route.request().headers()["x-glidex-target-node"];
      return { message: { bridges: [{ spec: { name: "gxbr-a1", datapath: "DATAPATH_SYSTEM" }, live: { ports: [] } }] } };
    });
    await rpcRoute(page, `${host}/ListUplinks`, (_req, route) => {
      targets.ListUplinks = route.request().headers()["x-glidex-target-node"];
      return { message: { uplinks: [] } };
    });

    await page.goto(`/hosts/${A1}`);
    const section = page.getByRole("region", { name: "Host networking" });
    await expect(section.getByText("3.9.9-a1")).toBeVisible();
    await expect(section.getByText("gxbr-a1")).toBeVisible();
    const shared = section.getByTestId("shared-subnets");
    await expect(shared.getByRole("row", { name: /ib0/ })).toContainText("10.40.1.0/24");
    await expect(shared.getByRole("row", { name: /ib0/ })).toContainText("4200");
    await expect(shared.getByRole("row", { name: /ib1/ })).toContainText("conflict");
    await expect(shared.getByRole("row", { name: /ib1/ })).toContainText("priority 100 from 10.40.1.6 lookup 101");
    await expect(shared.getByText(/leaves by another port/)).toBeVisible();
    await expect.poll(() => targets).toEqual({ GetOvsStatus: A1, ListBridges: A1, ListUplinks: A1 });
  });

  // spec/09-networking.md §8.7: RoCE changes on an uplink that is there, with
  // the rest of the request as the uplink is.
  test("RoCE is set on an uplink, shown, and turned off", async ({ page }) => {
    const sent: Record<string, unknown>[] = [];
    let roce: Record<string, unknown> | undefined;
    const uplink = () => ({
      record: { spec: { name: "br0", bridge: "gxbr-up", kind: "UPLINK_KIND_KERNEL", ifname: "br0", migrate_ip: true, roce } },
      phase: "UPLINK_PHASE_ACTIVE",
      live: { link_state: "up", warnings: roce ? ["RoCE peer n2 (192.0.2.12): not on the host"] : [] },
      roce: roce && {
        ...roce,
        state: "ROCE_STATE_OK",
        gid_v2: 3,
        peers: [
          { node: "n1", address: "192.0.2.11", mac: "02:00:00:00:00:01", state: "ROCE_STATE_OK" },
          { node: "n2", address: "192.0.2.12", mac: "02:00:00:00:00:02", state: "ROCE_STATE_MISSING" },
        ],
        dcb: roce.dcb && [
          { port: "p0", state: "ROCE_STATE_OK", trust: "DCB_TRUST_DSCP", pfc: [3], switch_pfc: { priorities: [3] } },
          { port: "p1", state: "ROCE_STATE_OK", trust: "DCB_TRUST_DSCP", pfc: [3] },
        ],
      },
    });
    await rpcRoute(page, "glidex.watch.v1.WatchService/Watch", () => ({
      error: { code: 14, reason: "too_many_watchers", message: "poll", httpStatus: 503 },
    }));
    await rpcRoute(page, "glidex.cluster.v1.NodeService/ListNodes", () => ({ message: { nodes: [node(S1, "s1", "NODE_ROLE_SERVER")] } }));
    await rpcRoute(page, "glidex.cluster.v1.NodeService/GetNode", () => ({ message: { node: node(S1, "s1", "NODE_ROLE_SERVER") } }));
    await rpcRoute(page, "glidex.cluster.v1.ClusterService/GetClusterStatus", () => ({
      message: { clustered: true, cluster_id: "c", node_id: S1, name: "s1", role: "NODE_ROLE_SERVER" },
    }));
    const host = "glidex.host.v1.HostNetworkService";
    await rpcRoute(page, `${host}/GetOvsStatus`, () => ({
      message: { netd: { available: true, access: "NETD_ACCESS_FULL" }, host: { ovs_installed: true, ovs_running: true } },
    }));
    await rpcRoute(page, `${host}/ListBridges`, () => ({
      message: { bridges: [{ spec: { name: "gxbr-up", datapath: "DATAPATH_SYSTEM" }, live: { ports: ["br0"] } }] },
    }));
    await rpcRoute(page, `${host}/ListUplinks`, () => ({ message: { uplinks: [uplink()] } }));
    await rpcRoute(page, `${host}/EnsureUplink`, (req) => {
      sent.push(req);
      roce = req.roce as typeof roce;
      return { message: { uplink: uplink() } };
    });

    await page.goto(`/hosts/${S1}`);
    const section = page.getByRole("region", { name: "Host networking" });
    await section.getByRole("button", { name: "RoCE…" }).click();
    const dialog = page.getByRole("dialog");
    await expect(dialog.getByRole("button", { name: "Save" })).toBeDisabled();
    await dialog.getByLabel("This host's RoCE address").fill("192.0.2.10");
    await dialog.getByLabel("Subnet of the hosts' RoCE addresses").fill("192.0.2.0/24");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(section.getByTestId("roce")).toHaveText(/192\.0\.2\.10 \(GID 3\) · 1 of 2 peers set up/);
    await expect(section.getByText("RoCE peer n2 (192.0.2.12): not on the host")).toBeVisible();
    expect(sent[0]).toMatchObject({ bridge: "gxbr-up", name: "br0", kind: "UPLINK_KIND_KERNEL", ifname: "br0", migrate_ip: true, roce: { address: "192.0.2.10", subnet: "192.0.2.0/24" } });

    expect((sent[0].roce as { dcb?: unknown }).dcb).toBeUndefined();

    // The NIC's PFC (§8.7.4); a mapping that isn't one can't be saved.
    await section.getByRole("button", { name: "RoCE…" }).click();
    await dialog.getByLabel("Set priority flow control").check();
    await dialog.getByLabel("DSCP:priority").fill("26");
    await expect(dialog.getByRole("button", { name: "Save" })).toBeDisabled();
    await dialog.getByLabel("DSCP:priority").fill("26:3, 48:6");
    await dialog.getByRole("button", { name: "Save" }).click();
    await expect(section.getByTestId("roce-port")).toHaveText(["p0 PFC 3 · trusts DSCP · switch PFC 3", "p1 PFC 3 · trusts DSCP · switch PFC unknown"]);
    expect(sent[1].roce).toMatchObject({
      address: "192.0.2.10",
      dcb: { trust: "DCB_TRUST_DSCP", pfc: [3], dscp: [{ dscp: 26, priority: 3 }, { dscp: 48, priority: 6 }] },
    });

    await section.getByRole("button", { name: "RoCE…" }).click();
    await expect(dialog.getByLabel("DSCP:priority")).toHaveValue("26:3,48:6");
    await dialog.getByRole("button", { name: "Turn off RoCE" }).click();
    await expect(section.getByTestId("roce")).toHaveCount(0);
    expect(sent[2].roce).toBeUndefined();
  });
});
