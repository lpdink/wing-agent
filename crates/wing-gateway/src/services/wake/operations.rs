use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use tokio::sync::Notify;

use super::WakeService;
use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result};

#[derive(Clone, Copy)]
pub(super) enum Resource<'a> {
    Session(&'a str),
    ReadSession(&'a str),
    Trigger(i64),
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum Key {
    Session(String),
    Trigger(i64),
}

struct Access {
    key: Key,
    shared: bool,
}

impl From<Resource<'_>> for Access {
    fn from(resource: Resource<'_>) -> Self {
        match resource {
            Resource::Session(sid) | Resource::ReadSession(sid) => Self {
                key: Key::Session(sid.to_owned()),
                shared: matches!(resource, Resource::ReadSession(_)),
            },
            Resource::Trigger(id) => Self {
                key: Key::Trigger(id),
                shared: false,
            },
        }
    }
}

#[derive(Default)]
struct Hold {
    count: usize,
    exclusive: bool,
    waiting: bool,
    writer_waiting: bool,
    timer_waiting: bool,
}

#[derive(Default)]
pub(super) struct Operations {
    active: Mutex<HashMap<Key, Hold>>,
    released: Notify,
}

pub(super) struct Operation<'a> {
    service: &'a WakeService,
    access: Vec<Access>,
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        let mut active = self.service.operations.active.lock().unwrap();
        let mut waiting = false;
        let mut timers = false;
        for access in &self.access {
            let hold = active
                .get_mut(&access.key)
                .expect("admitted Wake operation");
            hold.count -= 1;
            if hold.count == 0 {
                waiting |= hold.waiting;
                timers |= hold.timer_waiting;
                active.remove(&access.key);
            }
        }
        drop(active);
        if waiting {
            self.service.operations.released.notify_waiters();
            self.service.activity.advance();
        }
        if timers {
            self.service.timers_changed.notify_one();
        }
    }
}

impl Operations {
    pub(super) fn exclude_timers(
        &self,
        triggers: &mut HashSet<i64>,
        targets: &mut HashSet<String>,
    ) {
        for (key, hold) in self
            .active
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|(_, hold)| hold.exclusive || hold.writer_waiting)
        {
            hold.timer_waiting = true;
            match key {
                Key::Session(sid) => targets.insert(sid.clone()),
                Key::Trigger(id) => triggers.insert(*id),
            };
        }
    }
}

impl WakeService {
    // Reserve all intersecting keys together. Only a read claim keeps a shared endpoint lease.
    pub(super) fn try_operation<'a>(&'a self, resources: &[Resource<'_>]) -> Option<Operation<'a>> {
        let access = resources
            .iter()
            .copied()
            .map(Access::from)
            .collect::<Vec<_>>();
        let mut active = self.operations.active.lock().unwrap();
        let mut busy = false;
        for access in &access {
            if let Some(hold) = active.get_mut(&access.key)
                && (!access.shared || hold.exclusive || hold.writer_waiting)
            {
                hold.waiting = true;
                hold.writer_waiting |= !access.shared;
                busy = true;
            }
        }
        if busy {
            return None;
        }
        for access in &access {
            let hold = active.entry(access.key.clone()).or_default();
            hold.count += 1;
            hold.exclusive |= !access.shared;
        }
        Some(Operation {
            service: self,
            access,
        })
    }

    pub(super) async fn operation<'a>(
        &'a self,
        resources: &[Resource<'_>],
        cancel: &CancellationToken,
    ) -> Result<Operation<'a>> {
        loop {
            let changed = self.operations.released.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if cancel.is_cancelled() {
                return Err(operation_cancelled());
            }
            if let Some(lease) = self.try_operation(resources) {
                return Ok(lease);
            }
            tokio::select! {
                () = cancel.cancelled() => return Err(operation_cancelled()),
                () = changed => {},
            }
        }
    }
}

fn operation_cancelled() -> GatewayError {
    GatewayError::new(
        ErrorKind::Cancelled,
        "Wake operation cancelled before admission",
    )
}
