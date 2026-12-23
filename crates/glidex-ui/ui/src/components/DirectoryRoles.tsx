import { useCallback, useEffect, useState } from "react";
import * as api from "../api";
import type { Binding, TenantBinding } from "../types";
import { DIRECTORY_ROLES } from "../types";
import { Loading } from "./Loading";
import AddBindingForm from "./AddBindingForm";
import { BindingTable, Card, type Directory, ErrorBanner, errorMessage } from "./ui";
import { useSession } from "../session";

const EMPTY: Directory = { users: [], teams: [] };

/** Directory roles (`/directories/{id}/bindings`, spec/19-tenancy.md D101):
 * who runs this directory's tenants, users and connectors, or reads them. */
export default function DirectoryRoles({ dir }: { dir: Directory | null }) {
  const { host, me } = useSession();
  const directory = me.directory_id || "local";
  const [bindings, setBindings] = useState<Binding[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(() => {
    if (!host.readDirectoryBindings) return;
    api
      .listDirectoryBindings(directory)
      .then((bs) => setBindings(bs.map((b) => asBinding(directory, b))))
      .catch((e) => setError(errorMessage(e)));
  }, [host.readDirectoryBindings, directory]);
  useEffect(() => {
    refresh();
  }, [refresh]);

  if (!host.readDirectoryBindings) return null;
  return (
    <Card title="Directory roles">
      <ErrorBanner error={error} onDismiss={() => setError(null)} />
      <p className="mb-3 text-sm text-gray-500">
        Directory-admin runs this directory&apos;s tenants, users, teams and connectors; directory-auditor reads them.
        Only members of the directory&apos;s owner tenant can hold them, and the last directory-admin stays. System
        roles below run the hosts and give none of these.
      </p>
      {bindings === null ? (
        <Loading />
      ) : (
        <BindingTable
          bindings={bindings}
          dir={dir ?? EMPTY}
          onRemove={
            host.manageDirectoryBindings
              ? (b) =>
                  confirm(`Remove ${b.role} from this principal?`) &&
                  api
                    .removeDirectoryBinding(directory, b.id)
                    .then(refresh)
                    .catch((e) => setError(errorMessage(e)))
              : undefined
          }
        />
      )}
      {host.manageDirectoryBindings && (
        <AddBindingForm
          roles={DIRECTORY_ROLES}
          dir={dir}
          emails
          onAdd={async (role, principal) => {
            await api.addDirectoryBinding(directory, role, principal);
            refresh();
          }}
        />
      )}
    </Card>
  );
}

/** A directory role link in the shape the shared binding table shows. */
function asBinding(directory: string, b: TenantBinding): Binding {
  return {
    id: b.id,
    role: b.role,
    principal: b.principal,
    resource: { type: "Directory", id: directory },
    created_by: b.created_by,
    created_at: b.created_at,
    principal_name: b.principal_name || undefined,
  };
}
