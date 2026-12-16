import { useCallback, useEffect, useState } from "react";
import * as api from "../api";
import type { ImageSettingsJson } from "../gen/glidex/cluster/v1/cluster_pb";
import { formatTimestamp, type Datastore } from "../types";
import { useSession } from "../session";
import { Card, ErrorBanner, errorMessage, primaryButton, selectClass } from "./ui";

/** Datastores every node can reach, which may hold the images' home copies. */
const canBeHome = (d: Datastore) => d.driver === "DATASTORE_DRIVER_SHARED_DIR" || d.driver === "DATASTORE_DRIVER_HYPERSTOR";

/** The images' home datastore (spec/36-image-service.md I6): shown to
 * whoever reads the cluster, set or cleared with `configureImages`. */
export default function ImageHome() {
  const { host } = useSession();
  const [settings, setSettings] = useState<ImageSettingsJson | null>(null);
  const [stores, setStores] = useState<Datastore[]>([]);
  const [choice, setChoice] = useState("");
  const [days, setDays] = useState("");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const canWrite = !!host.configureImages;

  const load = useCallback(() => {
    api
      .getImageSettings()
      .then((s) => {
        setSettings(s);
        setChoice(s.home ?? "");
        setDays(String(s.cache_idle_days ?? 7));
        setError(null);
      })
      .catch((e) => setError(errorMessage(e)));
  }, []);
  useEffect(load, [load]);
  useEffect(() => {
    if (!canWrite) return;
    api
      .listDatastores()
      .then((ds) => setStores(ds.filter(canBeHome)))
      .catch((e) => setError(errorMessage(e)));
  }, [canWrite]);

  if (!host.readCluster) return null;
  const home = settings?.home ?? "";
  const savedDays = String(settings?.cache_idle_days ?? 7);
  const daysValid = /^[0-9]+$/.test(days) && Number(days) >= 1 && Number(days) <= 3650;
  const save = async () => {
    setSaving(true);
    try {
      setSettings(await api.putImageSettings(choice, daysValid ? Number(days) : undefined));
      setError(null);
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setSaving(false);
    }
  };

  return (
    <Card title="Images' home">
      <ErrorBanner error={error} onDismiss={() => setError(null)} />
      <p className="text-sm text-gray-500 mb-2" data-testid="image-home">
        {home
          ? `Every ready image keeps a copy in ${settings?.home_name || home}, and nodes fill their copies from it.`
          : "None: a node fills its copy of an image from another node that has one."}
        {` A node's copy nothing there has used for ${savedDays} days goes, while the image is kept elsewhere.`}
        {settings?.updated_by ? ` Set by ${settings.updated_by}${settings.updated_at ? ` at ${formatTimestamp(settings.updated_at)}` : ""}.` : ""}
      </p>
      {canWrite && (
        <div className="flex items-center gap-2">
          <label className="text-sm text-gray-600" htmlFor="image-home-select">
            Home datastore
          </label>
          <select id="image-home-select" className={`${selectClass} max-w-xs`} value={choice} onChange={(e) => setChoice(e.target.value)}>
            <option value="">None</option>
            {stores.map((d) => (
              <option key={d.id} value={d.id}>
                {d.name} ({d.driver === "DATASTORE_DRIVER_HYPERSTOR" ? "hyperstor" : "shared-dir"})
              </option>
            ))}
          </select>
          <label className="text-sm text-gray-600" htmlFor="image-idle-days">
            Idle copies go after
          </label>
          <input
            id="image-idle-days"
            className={`${selectClass} w-20`}
            inputMode="numeric"
            value={days}
            onChange={(e) => setDays(e.target.value.trim())}
          />
          <span className="text-sm text-gray-600">days</span>
          <button className={primaryButton} disabled={saving || !daysValid || (choice === home && days === savedDays)} onClick={save}>
            Save
          </button>
        </div>
      )}
    </Card>
  );
}
