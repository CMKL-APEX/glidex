//! Where images keep their home copy, as a cluster setting
//! (spec/36-image-service.md I6, §7): `images.home`, a `shared-dir` or
//! `hyperstor` datastore, in the replicated `Meta` table. Unset, copies
//! work as without it.

use crate::datastore::record::{Datastore, DatastoreError, DriverSpec};
use crate::store::{Db, Origin, TableId};
use redb::ReadableTable as _;
use serde::{Deserialize, Serialize};

pub const KEY: &str = "image_settings";

/// `images.cache_idle_days` when unset (spec/36-image-service.md I7, I17).
pub const DEFAULT_IDLE_DAYS: u32 = 7;
/// The most it may be set to: ten years.
pub const MAX_IDLE_DAYS: u32 = 3650;

impl ImageClusterSettings {
    /// The days a node's unneeded copy waits before it is idle.
    pub fn idle_days(&self) -> u32 {
        self.cache_idle_days.unwrap_or(DEFAULT_IDLE_DAYS)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageClusterSettings {
    /// The home datastore's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// Days after which a node's copy nothing there needs is let go
    /// (I17); unset: [`DEFAULT_IDLE_DAYS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_idle_days: Option<u32>,
    #[serde(default)]
    pub updated_by: String,
    #[serde(default)]
    pub updated_at: u64,
}

/// Whether datastore `ds` may be the home: one whose files or volumes
/// every node can reach.
pub fn can_be_home(ds: &Datastore) -> Result<(), DatastoreError> {
    match ds.driver {
        DriverSpec::SharedDir { .. } | DriverSpec::Hyperstor { .. } => Ok(()),
        _ => Err(DatastoreError::Invalid(format!(
            "{} can't be the images' home: it must be a shared-dir or hyperstor datastore",
            ds.name
        ))),
    }
}

pub fn read(db: &Db) -> ImageClusterSettings {
    let read = || -> Option<ImageClusterSettings> {
        let txn = db.begin_read().ok()?;
        let t = txn.open_table(TableId::Meta.definition()).ok()?;
        serde_json::from_slice(t.get(KEY).ok()??.value()).ok()
    };
    read().unwrap_or_default()
}

/// Writes `s`, its home checked in the same write: it exists and may be
/// the home ([`can_be_home`]), so a datastore deleted meanwhile can't
/// become it.
pub fn write(db: &Db, s: &ImageClusterSettings) -> Result<(), DatastoreError> {
    let v = serde_json::to_vec(s)?;
    db.write(Origin::Api, |tx| -> Result<(), DatastoreError> {
        if let Some(home) = &s.home {
            let stores = tx.open_table(TableId::Datastores.definition())?;
            let ds: Datastore = match stores.get(home.as_str())? {
                Some(v) => serde_json::from_slice(v.value())?,
                None => return Err(DatastoreError::NotFound(home.clone())),
            };
            can_be_home(&ds)?;
        }
        tx.open_table(TableId::Meta.definition())?
            .insert(KEY, v.as_slice())?;
        Ok(())
    })
}

/// The home named by the setting's stored value, for checks made inside
/// another write (its `Meta` table's [`KEY`]).
pub fn home_of(value: &[u8]) -> Option<String> {
    serde_json::from_slice::<ImageClusterSettings>(value)
        .ok()?
        .home
}

/// Whether a write touched the setting (`Meta`'s key).
pub fn is_key(table: TableId, key: &[u8]) -> bool {
    table == TableId::Meta && key == KEY.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unset_home_reads_as_none_and_the_setting_round_trips() {
        let back: ImageClusterSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(back, ImageClusterSettings::default());
        assert_eq!(back.idle_days(), DEFAULT_IDLE_DAYS);
        let s = ImageClusterSettings {
            home: Some("ds-1".into()),
            cache_idle_days: Some(3),
            updated_by: "admin".into(),
            updated_at: 7,
        };
        let back: ImageClusterSettings =
            serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }
}
