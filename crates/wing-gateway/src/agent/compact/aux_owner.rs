use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, Weak},
};

use crate::boundary::{CancellationToken, storage::HistoryLog};

static OWNERS: LazyLock<Mutex<HashMap<usize, Weak<AuxOwner>>>> = LazyLock::new(Mutex::default);

#[derive(Default)]
pub(in crate::agent) struct AuxOwner {
    pub(super) writes: tokio::sync::Mutex<()>,
    epoch: Mutex<CancellationToken>,
}

impl AuxOwner {
    pub(in crate::agent) fn for_log(log: &Arc<dyn HistoryLog>) -> Arc<Self> {
        let key = Arc::as_ptr(log).cast::<()>() as usize;
        let mut owners = OWNERS.lock().unwrap();
        if let Some(existing) = owners.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        owners.retain(|_, owner| owner.strong_count() != 0);
        let owner = Arc::new(Self::default());
        owners.insert(key, Arc::downgrade(&owner));
        owner
    }

    pub(super) fn advance(&self, _writes: &tokio::sync::MutexGuard<'_, ()>) -> CancellationToken {
        let mut epoch = self.epoch.lock().unwrap();
        epoch.cancel();
        *epoch = CancellationToken::new();
        epoch.clone()
    }
}
