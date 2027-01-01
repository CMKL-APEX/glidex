import { lazy, Suspense, useEffect, useState } from "react";
import { Link, NavLink, Navigate, useParams } from "react-router-dom";
import * as api from "../api";
import type { Tenant } from "../types";
import { Loading } from "../components/Loading";
import { Card, Field, PageHeader, errorMessage, inputClass, secondaryButton } from "../components/ui";
import { useSession, useTenantLabel } from "../session";

const Tenants = lazy(() => import("./Tenants"));
const Access = lazy(() => import("./Access"));
const Connectors = lazy(() => import("./Connectors"));
const Policies = lazy(() => import("./Policies"));
const DirectorySettings = lazy(() => import("./DirectorySettings"));
const DirectoryClusters = lazy(() => import("./DirectoryClusters"));

/** What the directory page's tabs are, and who sees each. */
export function directoryTabs(host: Record<string, boolean>, readsATenant: boolean, tenants = "Tenants") {
  return [
    { id: "overview", label: "Overview", show: true },
    { id: "tenants", label: tenants, show: host.listTenants || host.createTenant || readsATenant },
    { id: "access", label: "Users & roles", show: host.listUsers || host.listTeams || host.readSystemBindings || host.readDirectoryBindings },
    { id: "connectors", label: "Connectors", show: host.listConnectors },
    { id: "policies", label: "Policies", show: host.readPolicy },
    { id: "clusters", label: "Clusters", show: host.readDirectoryClusters },
    { id: "settings", label: "Settings", show: host.readDirectorySettings },
  ].filter((t) => t.show);
}

/** The directory (spec/19-tenancy.md §15): its tenants, users, teams and
 *  roles, login connectors and policies, one page with a tab each. */
export default function Directory() {
  const { tab = "overview" } = useParams<{ tab: string }>();
  const { host } = useSession();
  const label = useTenantLabel();
  const tabs = directoryTabs(host, true, label.many);
  if (!tabs.some((t) => t.id === tab)) return <Navigate to="/directory" replace />;
  return (
    <div>
      <nav className="mb-6 flex flex-wrap gap-1 border-b border-gray-200" aria-label="Directory">
        {tabs.map((t) => (
          <NavLink
            key={t.id}
            to={t.id === "overview" ? "/directory" : `/directory/${t.id}`}
            end
            className={({ isActive }) =>
              `px-4 py-2 text-sm -mb-px border-b-2 ${
                isActive ? "border-sky-600 text-sky-700 font-medium" : "border-transparent text-gray-600 hover:text-gray-900"
              }`
            }
          >
            {t.label}
          </NavLink>
        ))}
      </nav>
      <Suspense fallback={<Loading />}>
        {tab === "overview" && <Overview />}
        {tab === "tenants" && <Tenants />}
        {tab === "access" && <Access />}
        {tab === "connectors" && <Connectors />}
        {tab === "policies" && <Policies />}
        {tab === "clusters" && <DirectoryClusters />}
        {tab === "settings" && <DirectorySettings />}
      </Suspense>
    </div>
  );
}

/** The directory itself: whose it is, and what lives where. */
function Overview() {
  const { me, host } = useSession();
  const label = useTenantLabel();
  const [tenants, setTenants] = useState<Tenant[] | null>(null);
  const [counts, setCounts] = useState<{ users?: number; teams?: number; connectors?: number }>({});
  useEffect(() => {
    api
      .listTenants()
      .then(setTenants)
      .catch(() => setTenants(null));
    if (host.listUsers) api.listUsers().then((u) => setCounts((c) => ({ ...c, users: u.length }))).catch(() => {});
    if (host.listTeams) api.listTeams().then((t) => setCounts((c) => ({ ...c, teams: t.length }))).catch(() => {});
    if (host.listConnectors) api.listConnectors().then((x) => setCounts((c) => ({ ...c, connectors: x.length }))).catch(() => {});
  }, [host.listUsers, host.listTeams, host.listConnectors]);
  const owner = tenants?.find((t) => t.owns_directory);
  return (
    <div>
      <PageHeader title="Directory" subtitle={`Who can sign in, how, and to which ${label.many.toLowerCase()}.`} />
      <div className="grid grid-cols-1 lg:grid-cols-2 gap-6">
        <Card title="This directory">
          <dl className="grid grid-cols-2 gap-x-4 gap-y-2 text-sm" data-testid="directory-overview">
            <dt className="text-gray-500">Directory</dt>
            <dd className="font-mono">{me.directory_id ?? "local"}</dd>
            <dt className="text-gray-500">Owned by</dt>
            <dd>{owner ? <Link to={`/tenants/${owner.id}`} className="text-sky-700 hover:underline">{owner.display_name || owner.slug}</Link> : "—"}</dd>
            <dt className="text-gray-500">{label.many}</dt>
            <dd>{tenants ? tenants.length : "—"}</dd>
            {counts.users !== undefined && (
              <>
                <dt className="text-gray-500">Users</dt>
                <dd>{counts.users}</dd>
              </>
            )}
            {counts.teams !== undefined && (
              <>
                <dt className="text-gray-500">Teams</dt>
                <dd>{counts.teams}</dd>
              </>
            )}
            {counts.connectors !== undefined && (
              <>
                <dt className="text-gray-500">Login connectors</dt>
                <dd>{counts.connectors}</dd>
              </>
            )}
          </dl>
        </Card>
        <KubernetesCard />
        <VaultCard />
        <Card title="What lives where">
          <ul className="text-sm text-gray-700 space-y-2 list-disc pl-5">
            <li>
              <strong>The directory</strong> holds users, their sign-in methods, teams, login connectors, tenants and their
              projects, tenant and project roles, and tokens. Every server of a cluster has the same copy.
            </li>
            <li>
              <strong>This cluster</strong> holds the system roles (on the whole cluster, or some on one host), its site policies,
              admissions, and the VMs, disks and networks that run on it.
            </li>
            <li>
              Local accounts belong to one host: in a cluster, <em>alice</em> on one host isn't <em>alice</em> on another
              unless the site shares its accounts.
            </li>
            <li>
              <strong>Clusters of other organizations</strong> take this directory's tenants once they opt in: with an offer each, or
              with none for a cluster the directory trusts as a whole (the Clusters tab).
            </li>
          </ul>
        </Card>
      </div>
    </div>
  );
}

/** The authenticator configuration a Kubernetes API server needs to accept
 *  this directory's VM identity tokens (spec/29-workload-identity.md W21):
 *  public facts, so anyone signed in may copy it. */
function KubernetesCard() {
  const [audience, setAudience] = useState("");
  const [project, setProject] = useState("");
  const [out, setOut] = useState<api.KubernetesAuthentication | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const show = async (e: React.FormEvent) => {
    e.preventDefault();
    setError(null);
    setCopied(false);
    const [t, p] = project.includes("/") ? project.split("/", 2) : ["", ""];
    try {
      setOut(await api.getKubernetesAuthentication({ audience: audience.trim(), tenant: t, project: p }));
    } catch (err) {
      setOut(null);
      setError(errorMessage(err));
    }
  };
  const text = out ? `${out.authentication_configuration ?? ""}---\n${out.role_binding ?? ""}` : "";
  return (
    <Card title="Kubernetes">
      <p className="text-sm text-gray-600">
        Let a Kubernetes cluster accept this directory&apos;s VMs by their identity tokens: give its API server this
        authenticator configuration (<span className="font-mono text-xs">--authentication-config</span>), then bind
        RBAC roles to <span className="font-mono text-xs">glidex:project:&lt;tenant&gt;/&lt;project&gt;</span> or to one VM.
      </p>
      <form onSubmit={show} className="mt-3 space-y-3" data-testid="kubernetes-form">
        <Field label="Audience (the API server's URL)" htmlFor="k8s-audience">
          <input
            id="k8s-audience"
            className={inputClass}
            value={audience}
            onChange={(e) => setAudience(e.target.value)}
            placeholder="https://k8s.example.com:6443"
            required
          />
        </Field>
        <Field label="Project for the example binding (tenant/project, optional)" htmlFor="k8s-project">
          <input
            id="k8s-project"
            className={inputClass}
            value={project}
            onChange={(e) => setProject(e.target.value)}
            placeholder="acme/web"
          />
        </Field>
        <button type="submit" className={secondaryButton}>
          Show configuration
        </button>
      </form>
      {error && <p className="mt-2 text-sm text-red-600">{error}</p>}
      {out && (
        <div className="mt-3">
          <pre className="p-2 bg-gray-50 rounded-sm text-xs overflow-x-auto" data-testid="kubernetes-config">
            {text}
          </pre>
          <button
            type="button"
            className={`mt-2 ${secondaryButton}`}
            onClick={() => navigator.clipboard?.writeText(text).then(() => setCopied(true)).catch(() => {})}
          >
            {copied ? "Copied" : "Copy"}
          </button>
          <p className="mt-2 text-xs text-gray-500">
            If the API server doesn&apos;t trust the issuer&apos;s certificate, add it as{" "}
            <span className="font-mono">certificateAuthority</span> (or use{" "}
            <span className="font-mono">gxctl directory kubernetes-auth --ca-file</span>).
          </p>
        </div>
      )}
    </Card>
  );
}

/** The commands that let a Vault or OpenBao JWT auth mount accept this
 *  directory's VM identity tokens, with a role for one project's VMs
 *  (spec/29-workload-identity.md W25): public facts, as the Kubernetes card. */
function VaultCard() {
  const [audience, setAudience] = useState("");
  const [project, setProject] = useState("");
  const [out, setOut] = useState<api.VaultAuthentication | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const show = async (e: React.FormEvent) => {
    e.preventDefault();
    setError(null);
    setCopied(false);
    const [t, p] = project.includes("/") ? project.split("/", 2) : ["", project];
    try {
      setOut(await api.getVaultAuthentication({ audience: audience.trim(), tenant: t.trim(), project: p.trim() }));
    } catch (err) {
      setOut(null);
      setError(errorMessage(err));
    }
  };
  // The same two writes `gxctl directory vault-auth` prints.
  const text = out
    ? `# bao auth enable jwt   (once, if the mount doesn't exist yet)\n` +
      `bao write auth/jwt/config - <<'GLIDEX'\n${(out.config ?? "").trimEnd()}\nGLIDEX\n` +
      `bao write auth/jwt/role/${out.role_name ?? ""} - <<'GLIDEX'\n${(out.role ?? "").trimEnd()}\nGLIDEX\n`
    : "";
  return (
    <Card title="Vault and OpenBao">
      <p className="text-sm text-gray-600">
        Let a Vault or OpenBao server log in one project&apos;s VMs by their identity tokens: a JWT auth mount that reads
        this directory&apos;s keys, and a role that admits only that project&apos;s VMs, each as its own entity.
      </p>
      <form onSubmit={show} className="mt-3 space-y-3" data-testid="vault-form">
        <Field label="Audience (what the guests ask for)" htmlFor="vault-audience">
          <input
            id="vault-audience"
            className={inputClass}
            value={audience}
            onChange={(e) => setAudience(e.target.value)}
            placeholder="vault.example.com"
            required
          />
        </Field>
        <Field label="Project (tenant/project)" htmlFor="vault-project">
          <input
            id="vault-project"
            className={inputClass}
            value={project}
            onChange={(e) => setProject(e.target.value)}
            placeholder="acme/web"
            required
          />
        </Field>
        <button type="submit" className={secondaryButton}>
          Show commands
        </button>
      </form>
      {error && <p className="mt-2 text-sm text-red-600">{error}</p>}
      {out && (
        <div className="mt-3">
          <pre className="p-2 bg-gray-50 rounded-sm text-xs overflow-x-auto" data-testid="vault-config">
            {text}
          </pre>
          <button
            type="button"
            className={`mt-2 ${secondaryButton}`}
            onClick={() => navigator.clipboard?.writeText(text).then(() => setCopied(true)).catch(() => {})}
          >
            {copied ? "Copied" : "Copy"}
          </button>
          <p className="mt-2 text-xs text-gray-500">
            Use <span className="font-mono">vault</span> for <span className="font-mono">bao</span> with HashiCorp
            Vault. If the server doesn&apos;t trust the issuer&apos;s certificate, or for another mount, role name or
            policies, use <span className="font-mono">gxctl directory vault-auth</span>.
          </p>
        </div>
      )}
    </Card>
  );
}
