//! A VM's folder on a shared datastore (spec/39-vm-folders.md §3):
//! `<datastore>/vms/<vm id>/`, with the files the user gave at create and
//! `vm.json`, a copy of the VM's settings that glidex never reads (D3).

use crate::datastore::record::{self, Datastore};
use crate::models::{Vm, VmConfig, VmFolder};
use crate::state::{VmManager, VmManagerError, invalid};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The feature level a VM's folder needs (spec/39-vm-folders.md §8): a node
/// below it would drop the folder from the record, and start the VM from
/// the creating server's paths.
pub const VM_FOLDER_FEATURE_LEVEL: u32 = 11;

const MIB: u64 = 1 << 20;
/// A seed's limit (§3).
const SEED_MAX: u64 = 16 * MIB;
/// The limit of a VM's boot files together (§3).
const BOOT_MAX: u64 = 1024 * MIB;

const SEED: &str = "seed.img";
const KERNEL: &str = "boot/kernel";
const INITRD: &str = "boot/initrd";
/// The firmware under its own name, and the pristine UEFI variables shipped
/// beside an OVMF code image, which QEMU needs to make the VM's own.
const FIRMWARE: &str = "boot/firmware";
const RECORD: &str = "vm.json";

/// An uploaded seed: the image, or the image in gzip, which most seeds are
/// much smaller in (they are mostly empty).
pub(crate) fn unpack_seed(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    let over = || format!("the seed is over the limit of {} MiB", SEED_MAX / MIB);
    let image = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .take(SEED_MAX + 1)
            .read_to_end(&mut out)
            .map_err(|e| format!("the seed's gzip doesn't read: {e}"))?;
        out
    } else {
        bytes
    };
    if image.is_empty() {
        return Err("the seed is empty".into());
    }
    if image.len() as u64 > SEED_MAX {
        return Err(over());
    }
    Ok(image)
}

fn utf8(p: PathBuf) -> String {
    p.to_string_lossy().into_owned()
}

fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Writes `dst` from `src`: under a temporary name, flushed, renamed.
/// More than `max` bytes is an error, and nothing is left. Returns its size.
fn write_file(mut src: impl Read, dst: &Path, max: u64) -> std::io::Result<u64> {
    let mut tmp = dst.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut write = || -> std::io::Result<u64> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        let n = std::io::copy(&mut (&mut src).take(max + 1), &mut f)?;
        if n > max {
            return Err(std::io::Error::other(format!(
                "it is over the limit of {} MiB",
                max / MIB
            )));
        }
        f.flush()?;
        f.sync_all()?;
        std::fs::rename(&tmp, dst)?;
        Ok(n)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Copies a file the user named into the folder.
fn copy_in(src: &str, dst: &Path, max: u64) -> std::io::Result<u64> {
    // Asked before the open, which would wait on a FIFO.
    if !std::fs::metadata(src)?.is_file() {
        return Err(std::io::Error::other("it is not a file"));
    }
    write_file(std::fs::File::open(src)?, dst, max)
}

/// Copies the seed and boot files `config` names into `dir`, and has
/// `config` name the copies. `seed`: an uploaded one. Without `boot`, the
/// boot files stay where they are (Q8). Blocks.
fn copy_files(
    config: &mut VmConfig,
    dir: &Path,
    folder: &mut VmFolder,
    seed: Option<&[u8]>,
    boot: bool,
) -> Result<(), String> {
    private_dir(&dir.join("boot")).map_err(|e| format!("{}: {e}", dir.display()))?;
    if let Some(bytes) = seed {
        let dst = dir.join(SEED);
        write_file(bytes, &dst, SEED_MAX)
            .map_err(|e| format!("writing the seed to the VM's folder: {e}"))?;
        config.cloud_init_path = Some(utf8(dst));
        folder.seed = true;
    }
    let mut room = BOOT_MAX;
    let mut take = |what: &str, path: &mut String, name: &str, max: Option<u64>| {
        let dst = dir.join(name);
        let n = copy_in(path, &dst, max.unwrap_or(room))
            .map_err(|e| format!("its {what} {path} can't be copied to the VM's folder: {e}"))?;
        if max.is_none() {
            room -= n;
        }
        *path = utf8(dst);
        Ok::<(), String>(())
    };
    if seed.is_none()
        && let Some(p) = &mut config.cloud_init_path
    {
        take("cloud-init seed", p, SEED, Some(SEED_MAX))?;
        folder.seed = true;
    }
    if !boot {
        return Ok(());
    }
    // An image's file reaches every node by itself (a fork's config names
    // its parent's).
    if config.kernel_image.is_none() && !config.kernel_image_path.is_empty() {
        take("kernel", &mut config.kernel_image_path, KERNEL, None)?;
        folder.kernel = true;
        if let Some(p) = &mut config.initrd_path {
            take("initramfs", p, INITRD, None)?;
            folder.initrd = true;
        }
    }
    if config.firmware_image.is_none()
        && let Some(p) = &mut config.firmware_path
    {
        let named = |p: &Path| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .ok_or_else(|| format!("its firmware {} names no file", p.display()))
        };
        let code = PathBuf::from(p.as_str());
        let name = named(&code)?;
        private_dir(&dir.join(FIRMWARE)).map_err(|e| format!("{}: {e}", dir.display()))?;
        take("firmware", p, &format!("{FIRMWARE}/{name}"), None)?;
        folder.firmware = Some(name);
        if let Some(vars) = crate::hypervisor::qemu::ovmf_vars_template(&code) {
            let name = named(&vars)?;
            take(
                "firmware's variables",
                &mut utf8(vars),
                &format!("{FIRMWARE}/{name}"),
                None,
            )?;
        }
    }
    Ok(())
}

/// The folder's `vm.json`: the settings, as the record has them. They hold
/// no secret: a credential is only named.
fn record_of(vm: &Vm) -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "id": vm.id,
        "name": vm.name,
        "project": vm.project,
        "created_at": vm.created_at,
        "generation": vm.generation,
        "spec": vm.spec,
    })
}

impl VmManager {
    /// Whether every node keeps a VM's folder when it writes the VM:
    /// agents too, which write their VMs' status.
    fn vm_folders_supported(&self) -> bool {
        self.below_level(VM_FOLDER_FEATURE_LEVEL).is_none()
    }

    /// VM `vm`'s folder as this node reaches it, `None` if it has none.
    /// The error says that its datastore isn't here now.
    pub(crate) fn vm_folder_dir(&self, vm: &Vm) -> Result<Option<PathBuf>, VmManagerError> {
        let Some(f) = &vm.spec.folder else {
            return Ok(None);
        };
        let ds = record::find(&self.database(), &f.datastore)?.ok_or_else(|| {
            VmManagerError::FolderUnreachable(format!(
                "VM {}'s folder is on datastore {}, which is gone",
                vm.name, f.datastore
            ))
        })?;
        self.home_reached(&ds).map_err(|why| {
            VmManagerError::FolderUnreachable(format!(
                "VM {}'s folder is on datastore {}, which this node doesn't reach: {why}",
                vm.name, ds.name
            ))
        })?;
        Ok(Some(self.folder_path(&ds, &vm.id)))
    }

    /// This node's path to VM `vm_id`'s folder on `ds`. A standalone host
    /// without a home has the folders of uploaded seeds on `local`, next to
    /// its database (D17).
    fn folder_path(&self, ds: &Datastore, vm_id: &str) -> PathBuf {
        if ds.is_builtin() {
            return self.data_dir.join("vm-folders").join(vm_id);
        }
        Path::new(ds.path_for(&self.local_node_id()))
            .join("vms")
            .join(vm_id)
    }

    /// Looked at now, not as last reported: an unmounted filesystem leaves
    /// an empty directory, which a folder must not be written in.
    fn home_reached(&self, ds: &Datastore) -> Result<(), String> {
        if ds.is_builtin() {
            return Ok(());
        }
        let cluster = self
            .cluster()
            .map(|c| c.identity.cluster_id.clone())
            .unwrap_or_default();
        let row = crate::datastore::probe::probe(
            ds,
            &self.local_node_id(),
            &cluster,
            false,
            &record::root(),
            crate::tenancy::now(),
        );
        if row.reachable {
            Ok(())
        } else {
            Err(format!("{} {}", row.reason, row.message))
        }
    }

    /// A new VM's folder, on the home of VM folders, or on its parent's for
    /// a fork; with the files `config` names copied into it (D6). `None`
    /// without a home. The caller removes it ([`Self::drop_folder`]) if the
    /// VM isn't recorded.
    pub(crate) async fn new_folder(
        &self,
        vm_id: &str,
        config: &mut VmConfig,
        fork_of: Option<&str>,
        seed: Option<Arc<Vec<u8>>>,
    ) -> Result<Option<VmFolder>, VmManagerError> {
        let db = self.database();
        let parents = match fork_of {
            Some(id) => self.vms.read().await.get(id).and_then(|p| {
                p.spec
                    .folder
                    .as_ref()
                    .and_then(|f| record::find(&db, &f.datastore).ok().flatten())
            }),
            None => None,
        };
        let clustered = self.cluster().is_some();
        let home = record::default_for_vms(&db)?
            .or(parents)
            // Set on a standalone host that became a cluster's server since.
            .filter(|ds| !clustered || ds.is_shared());
        let ds = match home {
            Some(ds) if self.vm_folders_supported() => ds,
            // An upload has nowhere to go without a folder (D17).
            Some(_) if seed.is_some() => {
                return Err(invalid(
                    "a seed can be uploaded once every node of the cluster runs a release that has VM folders",
                ));
            }
            None if seed.is_some() && clustered => {
                return Err(invalid(
                    "a seed can't be uploaded: no datastore is set as the home of VM folders (an administrator sets one: gxctl datastore set <datastore> --vm-folders)",
                ));
            }
            None if seed.is_some() => Datastore::local(),
            _ => return Ok(None),
        };
        // A fork of a VM with no seed of its own needs none there.
        if ds.is_builtin() && seed.is_none() && config.cloud_init_path.is_none() {
            return Ok(None);
        }
        let mut folder = VmFolder {
            datastore: ds.id.clone(),
            ..Default::default()
        };
        let (me, id, mut c) = (self.arc(), vm_id.to_string(), config.clone());
        let (c, folder) = tokio::task::spawn_blocking(move || {
            me.home_reached(&ds).map_err(|why| {
                format!(
                    "datastore {}, the home of VM folders, isn't reached from this server: {why}",
                    ds.name
                )
            })?;
            let dir = me.folder_path(&ds, &id);
            let seed = seed.as_ref().map(|s| s.as_slice());
            let r = copy_files(&mut c, &dir, &mut folder, seed, !ds.is_builtin());
            if r.is_err() {
                let _ = std::fs::remove_dir_all(&dir);
            }
            r.map(|()| (c, folder))
        })
        .await
        .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?
        .map_err(invalid)?;
        *config = c;
        Ok(Some(folder))
    }

    /// Removes a folder whose VM wasn't recorded.
    pub(crate) async fn drop_folder(&self, vm_id: &str, folder: &VmFolder) {
        let Ok(Some(ds)) = record::find(&self.database(), &folder.datastore) else {
            return;
        };
        let dir = self.folder_path(&ds, vm_id);
        if let Err(e) = remove(dir.clone()).await {
            tracing::warn!(dir = %dir.display(), "removing the folder of a VM that wasn't created: {e}");
        }
    }

    /// Removes a deleted VM's folder. An error keeps the VM's record, and
    /// the removal is tried again (§3).
    pub(crate) async fn remove_folder(&self, vm: &Vm) -> Result<(), VmManagerError> {
        let me = self.arc();
        let v = vm.clone();
        let dir = tokio::task::spawn_blocking(move || me.vm_folder_dir(&v))
            .await
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))??;
        let Some(dir) = dir else { return Ok(()) };
        remove(dir).await.map_err(|e| {
            VmManagerError::FolderUnreachable(format!("removing VM {}'s folder: {e}", vm.name))
        })
    }

    /// Has `config` name the folder's files by this node's paths; the
    /// record has the creating server's.
    pub(crate) fn localize_folder(
        &self,
        vm: &Vm,
        config: &mut VmConfig,
    ) -> Result<(), VmManagerError> {
        let (Some(f), Some(dir)) = (&vm.spec.folder, self.vm_folder_dir(vm)?) else {
            return Ok(());
        };
        if f.seed {
            config.cloud_init_path = Some(utf8(dir.join(SEED)));
        }
        // A kernel image set since then is the one to boot.
        if f.kernel && config.kernel_image.is_none() {
            config.kernel_image_path = utf8(dir.join(KERNEL));
            config.initrd_path = f.initrd.then(|| utf8(dir.join(INITRD)));
        }
        if let Some(name) = &f.firmware {
            config.firmware_path = Some(utf8(dir.join(FIRMWARE).join(name)));
        }
        Ok(())
    }

    /// At launch: the folder's files for `config`, its seed copied to
    /// `seed`, the runtime path the guest opens (D4).
    pub(crate) async fn launch_folder(
        &self,
        vm: &Vm,
        config: &mut VmConfig,
        seed: &str,
    ) -> Result<(), VmManagerError> {
        if vm.spec.folder.is_none() {
            return Ok(());
        }
        let (me, v, mut c, seed) = (self.arc(), vm.clone(), config.clone(), seed.to_string());
        *config = tokio::task::spawn_blocking(move || {
            me.localize_folder(&v, &mut c)?;
            if v.spec.folder.as_ref().is_some_and(|f| f.seed)
                && let Some(from) = c.cloud_init_path.take()
            {
                copy_in(&from, Path::new(&seed), SEED_MAX).map_err(|e| {
                    VmManagerError::FolderUnreachable(format!(
                        "VM {}'s cloud-init seed {from}: {e}",
                        v.name
                    ))
                })?;
                c.cloud_init_path = Some(seed);
            }
            Ok::<_, VmManagerError>(c)
        })
        .await
        .map_err(|e| VmManagerError::PersistenceError(e.to_string()))??;
        Ok(())
    }

    /// Writes `vm.json` after a change of the VM's settings, on the node
    /// the VM is placed on. Only a copy, so the VM's controller doesn't wait
    /// for it: a failure is logged, and a later round tries again.
    pub(crate) fn write_folder_record(&self, vm: &Vm) {
        if vm.spec.folder.is_none() {
            return;
        }
        {
            let mut written = self.folders_written.lock().unwrap();
            if written.get(&vm.id) == Some(&vm.generation) {
                return;
            }
            written.insert(vm.id.clone(), vm.generation);
        }
        let (me, v) = (self.arc(), vm.clone());
        tokio::spawn(async move {
            // One at a time, in order; one a newer change passed is left out.
            let _one = me.folder_writes.lock().await;
            let newest = |me: &VmManager| {
                me.folders_written.lock().unwrap().get(&v.id) == Some(&v.generation)
            };
            if !newest(&me) {
                return;
            }
            let (m, w) = (me.clone(), v.clone());
            let r = tokio::task::spawn_blocking(move || m.write_record(&w))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            if let Err(e) = r {
                tracing::warn!(vm = %v.name, "writing its folder's vm.json: {e}");
                if newest(&me) {
                    me.folders_written.lock().unwrap().remove(&v.id);
                }
            }
        });
    }

    fn write_record(&self, vm: &Vm) -> Result<(), String> {
        let dir = self
            .vm_folder_dir(vm)
            .map_err(|e| e.to_string())?
            .ok_or("no folder")?;
        let bytes = serde_json::to_vec_pretty(&record_of(vm)).map_err(|e| e.to_string())?;
        write_file(bytes.as_slice(), &dir.join(RECORD), 16 * MIB)
            .map(|_| ())
            .map_err(|e| format!("{}: {e}", dir.display()))
    }
}

async fn remove(dir: PathBuf) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    })
    .await
    .map_err(std::io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(v: serde_json::Value) -> VmConfig {
        let mut c = serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": 256, "rootfs_path": "/r", "kernel_args": "" });
        c.as_object_mut()
            .unwrap()
            .extend(v.as_object().unwrap().clone());
        serde_json::from_value(c).unwrap()
    }

    #[test]
    fn files_are_copied_whole_or_not_at_all() {
        let t = tempfile::tempdir().unwrap();
        let dst = t.path().join("f");
        assert_eq!(write_file(&b"12345"[..], &dst, 5).unwrap(), 5);
        let e = write_file(&b"123456"[..], &dst, 5).unwrap_err();
        assert!(e.to_string().contains("over the limit"), "{e}");
        assert_eq!(std::fs::read(&dst).unwrap(), b"12345");
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 1);
        assert!(copy_in(t.path().to_str().unwrap(), &dst, 5).is_err());
    }

    #[test]
    fn a_seed_is_unpacked_to_its_limit() {
        let gz = |n: u64| {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            std::io::copy(&mut std::io::repeat(0).take(n), &mut e).unwrap();
            e.finish().unwrap()
        };
        assert_eq!(unpack_seed(b"raw".to_vec()).unwrap(), b"raw");
        assert_eq!(unpack_seed(gz(SEED_MAX)).unwrap().len() as u64, SEED_MAX);
        for over in [gz(SEED_MAX + 1), gz(2 * SEED_MAX)] {
            assert!(unpack_seed(over).unwrap_err().contains("16 MiB"));
        }
        let mut cut = gz(1000);
        cut.truncate(12);
        assert!(unpack_seed(cut).is_err());
        assert!(unpack_seed(Vec::new()).is_err());
    }

    #[test]
    fn a_folder_takes_the_users_files_and_no_images() {
        let t = tempfile::tempdir().unwrap();
        let src = |n: &str| {
            let p = t.path().join(n);
            std::fs::write(&p, n).unwrap();
            utf8(p)
        };
        let dir = t.path().join("vms/v1");
        // QEMU finds the pristine variables beside the code image.
        let mut c = config(serde_json::json!({
            "cloud_init_path": src("seed"), "firmware_path": src("OVMF_CODE_4M.secboot.fd") }));
        src("OVMF_VARS_4M.secboot.fd");
        let mut f = VmFolder::default();
        copy_files(&mut c, &dir, &mut f, None, true).unwrap();
        assert!(f.seed && !f.kernel && !f.initrd, "{f:?}");
        assert_eq!(f.firmware.as_deref(), Some("OVMF_CODE_4M.secboot.fd"));
        assert_eq!(c.cloud_init_path, Some(utf8(dir.join(SEED))));
        let code = dir.join(FIRMWARE).join("OVMF_CODE_4M.secboot.fd");
        assert_eq!(c.firmware_path, Some(utf8(code.clone())));
        let vars = crate::hypervisor::qemu::ovmf_vars_template(&code).unwrap();
        assert_eq!(std::fs::read(vars).unwrap(), b"OVMF_VARS_4M.secboot.fd");

        // Images' files stay where they are: they may not even be here.
        let mut c = config(serde_json::json!({
            "kernel_image": "k", "kernel_image_path": "/none/k", "initrd_path": "/none/i" }));
        let mut f = VmFolder::default();
        copy_files(&mut c, &t.path().join("vms/v2"), &mut f, None, true).unwrap();
        assert_eq!(f, VmFolder::default());
        assert_eq!(c.kernel_image_path, "/none/k");

        let mut c = config(serde_json::json!({ "kernel_image_path": "/none/k" }));
        let e = copy_files(&mut c, &t.path().join("vms/v3"), &mut f, None, true).unwrap_err();
        assert!(e.contains("its kernel /none/k"), "{e}");
    }
}
