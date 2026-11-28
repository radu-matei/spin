//! Directory-backed storage for the reserved stateful instance-db label.
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use spin_factor_sqlite::{Connection, ConnectionCreator, InstanceDatabase, PreparedInstance};
use spin_world::spin::sqlite3_1_0::sqlite;
use tokio::sync::RwLock;

use crate::{InProcConnection, InProcDatabaseLocation};

pub struct LocalInstanceDatabases(pub PathBuf);

#[derive(Default)]
pub(super) struct Owner {
    pub operations: Arc<RwLock<()>>,
    connections: Mutex<Vec<Weak<Mutex<rusqlite::Connection>>>>,
}

impl Owner {
    pub fn register(&self, connection: &Arc<Mutex<rusqlite::Connection>>) {
        let mut live = self.connections.lock().unwrap();
        live.retain(|weak| weak.strong_count() > 0);
        live.push(Arc::downgrade(connection));
    }
}

#[async_trait]
impl InstanceDatabase for Owner {
    async fn quiesce(&self) -> anyhow::Result<()> {
        // Every native operation holds a reader through completion, including
        // blocking jobs whose original guest future has been cancelled.
        drop(self.operations.write().await);
        Ok(())
    }

    fn has_open_transactions(&self) -> bool {
        self.connections
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|conn| !conn.lock().unwrap().is_autocommit())
    }
}

#[async_trait]
impl ConnectionCreator for LocalInstanceDatabases {
    fn supports_instances(&self) -> bool {
        true
    }

    async fn prepare_instance(
        &self,
        component: &str,
        instance: &str,
    ) -> anyhow::Result<PreparedInstance> {
        let mut key = Sha256::new();
        key.update([1]);
        for part in [component, instance] {
            key.update((part.len() as u64).to_be_bytes());
            key.update(part.as_bytes());
        }
        let path = self.0.join(format!("{:x}.db", key.finalize()));
        let location = InProcDatabaseLocation::from_path(Some(path))?;
        let owner = Arc::new(Owner::default());
        let database = owner.clone();
        let creator = move || {
            let mut connection = InProcConnection::new(location.clone(), false)?;
            connection.owner = Some(owner.clone());
            Ok(Arc::new(connection) as Arc<dyn Connection>)
        };
        Ok(PreparedInstance {
            creator: Arc::new(creator),
            database,
        })
    }

    async fn create_connection(&self, _: &str) -> Result<Arc<dyn Connection>, sqlite::Error> {
        Err(sqlite::Error::AccessDenied)
    }
}
