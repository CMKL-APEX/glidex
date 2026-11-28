//! The checkpoint controller (spec/33-agent-sandboxes.md §5.1, SB1 task 4):
//! on the VM's node, a checkpoint asked for is taken (pause, Cloud
//! Hypervisor snapshot into its directory, hyperstor snapshot group of the
//! VM's volumes, resume), and one asked to go is removed (its directory,
//! its group, then its record).

use super::queue::Key;
use crate::hypervisor::HypervisorType;
use crate::images::Disk;
use crate::models::{Vm, VmPhase};
use crate::sandbox::checkpoint::{self, Checkpoint, CheckpointDisk, CheckpointPhase};
use crate::state::{VmManager, VmManagerError};
use std::time::{Duration, Instant};

type Next = Result<Option<Duration>, VmManagerError>;

impl VmManager {
    /// Why `vm` can't be checkpointed now, if it can't (D1, D10, D15): it
    /// must run here on Cloud Hypervisor or Pylon, with no VFIO device, and
    /// all its disks on one hyperstor datastore. Also its disks, in the
    /// VM's order (root first).
    pub(crate) fn checkpoint_refusal(&self, vm: &Vm) -> Result<Vec<Disk>, String> {
        if !matches!(
            vm.hypervisor(),
            HypervisorType::CloudHypervisor | HypervisorType::Pylon
        ) {
            return Err(format!(
                "VM {} runs on {:?}: only Cloud Hypervisor and Pylon VMs can be checkpointed",
                vm.name,
                vm.hypervisor()
            ));
        }
        if vm.status.phase != VmPhase::Running {
            return Err(format!("VM {} is {}, not running", vm.name, vm.state()));
        }
        let c = vm.config();
        if !c.vfio_devices.is_empty() || !c.devices.is_empty() || c.gpus.is_some() {
            return Err(format!(
                "VM {} passes through PCI devices, which can't be checkpointed",
                vm.name
            ));
        }
        let Some(root) = &c.root_disk else {
            return Err(format!("VM {} has no managed root disk", vm.name));
        };
        let mut disks = Vec::new();
        for id in std::iter::once(root).chain(&c.data_disks) {
            let d = self
                .images
                .get_disk(id)
                .map_err(|e| format!("VM {}'s disk {id}: {e}", vm.name))?;
            if !self.images.is_hyperstor(&d) {
                return Err(format!(
                    "VM {}'s disk {} isn't on a hyperstor datastore, so it can't be checkpointed",
                    vm.name, d.name
                ));
            }
            disks.push(d);
        }
        if disks.iter().any(|d| d.datastore != disks[0].datastore) {
            return Err(format!(
                "VM {}'s disks are on more than one datastore",
                vm.name
            ));
        }
        Ok(disks)
    }

    /// One round for checkpoint `id`, on its node.
    pub async fn reconcile_checkpoint(&self, id: &str) -> Next {
        let db = self.database();
        let Some(c) = checkpoint::find(&db, id)
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?
        else {
            return Ok(None);
        };
        if c.node != self.local_node_id() {
            return Ok(None);
        }
        if c.deletion_requested_at.is_some() {
            return self.remove_checkpoint(c).await;
        }
        match c.phase {
            CheckpointPhase::Pending => self.take_checkpoint(c).await,
            // Still "taking" when this round starts: the control plane
            // stopped while it was (one round at a time takes it). Make
            // sure the VM isn't left paused, and give up on it.
            CheckpointPhase::Taking => {
                if let Some(vm) = self.vms.read().await.get(&c.vm).cloned() {
                    let api = crate::paths::vm_paths(&vm.id).api_socket;
                    let driver = crate::hypervisor::driver(vm.hypervisor());
                    let _ = tokio::task::spawn_blocking(move || driver.resume(&api)).await;
                }
                self.fail_checkpoint(
                    c,
                    "the control plane stopped while it was being taken".into(),
                )
                .await
            }
            CheckpointPhase::Ready | CheckpointPhase::Failed => Ok(None),
        }
    }

    async fn take_checkpoint(&self, mut c: Checkpoint) -> Next {
        let Some(vm) = self.vms.read().await.get(&c.vm).cloned() else {
            return self.fail_checkpoint(c, "its VM is gone".into()).await;
        };
        let placed_here = vm
            .status
            .placement
            .as_ref()
            .is_some_and(|p| p.node == self.local_node_id());
        if !placed_here {
            return self
                .fail_checkpoint(c, format!("VM {} no longer runs on this node", vm.name))
                .await;
        }
        let disks = match self.checkpoint_refusal(&vm) {
            Ok(d) => d,
            Err(why) => return self.fail_checkpoint(c, why).await,
        };
        c.phase = CheckpointPhase::Taking;
        checkpoint::put_status(&self.database(), &c)
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;

        let dir = checkpoint::dir_of(
            self.db_path().parent().unwrap_or(std::path::Path::new("/")),
            &c.id,
        );
        let api = crate::paths::vm_paths(&vm.id).api_socket;
        let driver = crate::hypervisor::driver(vm.hypervisor());
        let storage = self
            .images
            .driver(&disks[0])
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
        // Writing the memory takes about 0.5 s per GiB (§0.1): wait for
        // four times that, and at least a minute.
        let wait = Duration::from_secs(60.max(u64::from(vm.config().mem_size_mib) / 256));
        let name = format!("glidex checkpoint {}", c.id);
        let taken = tokio::task::spawn_blocking(move || {
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let refs: Vec<&Disk> = disks.iter().collect();
            let started = Instant::now();
            driver
                .pause(&api)
                .map_err(|e| format!("pausing the VM: {e}"))?;
            // Whatever happens next, the VM runs again.
            let held = driver
                .snapshot(&api, &dir, wait)
                .map_err(|e| format!("snapshotting the VM: {e}"))
                .and_then(|()| {
                    storage
                        .snapshot_group(&refs, &name)
                        .map_err(|e| format!("snapshotting its volumes: {e}"))
                });
            let resumed = driver
                .resume(&api)
                .map_err(|e| format!("resuming the VM: {e}"));
            let stall = started.elapsed();
            let group = match (held, resumed) {
                (Ok(g), Ok(())) => g,
                (Ok(g), Err(e)) => {
                    let _ = storage.delete_snapshot_group(&g.group);
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(e);
                }
                (Err(e), _) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(e);
                }
            };
            let disks = disks
                .iter()
                .map(|d| {
                    let volume = crate::datastore::hyperstor::volume_id(d);
                    let epoch = group.epochs[&volume];
                    CheckpointDisk {
                        disk: d.id.clone(),
                        volume,
                        epoch,
                    }
                })
                .collect::<Vec<_>>();
            Ok((group.group, disks, stall))
        })
        .await
        .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
        match taken {
            Ok((group, disks, stall)) => {
                c.phase = CheckpointPhase::Ready;
                c.group = Some(group);
                c.disks = disks;
                c.stall_ms = Some(stall.as_millis() as u64);
                c.taken_at = Some(crate::tenancy::now());
                c.message = None;
                checkpoint::put_status(&self.database(), &c)
                    .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
                tracing::info!(checkpoint = %c.id, vm = %vm.name, stall_ms = c.stall_ms, "checkpoint taken");
                Ok(None)
            }
            Err(why) => self.fail_checkpoint(c, why).await,
        }
    }

    async fn fail_checkpoint(&self, mut c: Checkpoint, why: String) -> Next {
        tracing::warn!(checkpoint = %c.id, "checkpoint not taken: {why}");
        c.phase = CheckpointPhase::Failed;
        c.message = Some(why);
        checkpoint::put_status(&self.database(), &c)
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
        Ok(None)
    }

    /// Its directory, its group, then its record. Forks still made from it
    /// were refused at the API (D21).
    async fn remove_checkpoint(&self, c: Checkpoint) -> Next {
        let dir = checkpoint::dir_of(
            self.db_path().parent().unwrap_or(std::path::Path::new("/")),
            &c.id,
        );
        let storage = match c.disks.first() {
            Some(d) => match self.images.get_disk(&d.disk) {
                Ok(disk) => Some(
                    self.images
                        .driver(&disk)
                        .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?,
                ),
                Err(_) => None,
            },
            None => None,
        };
        let group = c.group.clone();
        let removed = tokio::task::spawn_blocking(move || -> Result<(), String> {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            }
            if let (Some(g), Some(s)) = (group, storage) {
                s.delete_snapshot_group(&g).map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .await
        .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
        if let Err(why) = removed {
            tracing::warn!(checkpoint = %c.id, "removing a checkpoint: {why}");
            return Ok(Some(Duration::from_secs(30)));
        }
        checkpoint::remove(&self.database(), &c.id)
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
        Ok(None)
    }

    /// This node's checkpoints, for the controllers' first round.
    pub(crate) fn local_checkpoint_keys(&self) -> Vec<Key> {
        let me = self.local_node_id();
        checkpoint::list(&self.database())
            .unwrap_or_default()
            .into_iter()
            .filter(|c| c.node == me)
            .map(|c| Key::Checkpoint(c.id))
            .collect()
    }
}
