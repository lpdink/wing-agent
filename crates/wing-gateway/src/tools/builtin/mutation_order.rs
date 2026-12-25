use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    future::Future,
    sync::{Arc, Mutex, Weak},
};

use tokio::sync::Notify;

use super::{CancellationToken, RequestContext, Result, cancelled};

#[derive(Clone, Eq, Hash, PartialEq)]
enum Key {
    Files(String, String),
    Todos(String),
}

impl Key {
    fn for_request(context: &RequestContext, name: &str) -> Option<Self> {
        match name {
            "Write" | "Edit" => Some(Self::Files(
                context.session_id.clone(),
                context.request_id.clone(),
            )),
            "TodoWrite" => Some(Self::Todos(context.session_id.clone())),
            _ => None,
        }
    }
}

type Queue = Mutex<VecDeque<Arc<Notify>>>;

tokio::task_local! {
    static BATCH_TURN: RefCell<Option<Turn>>;
}

#[derive(Default)]
pub(crate) struct Orders(Mutex<HashMap<Key, Weak<Queue>>>);

impl Orders {
    pub(crate) fn reserve(&self, context: &RequestContext, name: &str) -> Option<Turn> {
        Some(self.enqueue(Key::for_request(context, name)?))
    }

    pub(super) fn enter(&self, context: &RequestContext, name: &str) -> Option<Turn> {
        let key = Key::for_request(context, name)?;
        let reserved = BATCH_TURN
            .try_with(|slot| slot.borrow_mut().take_if(|turn| turn.key == key))
            .ok()
            .flatten();
        Some(reserved.unwrap_or_else(|| self.enqueue(key)))
    }

    fn enqueue(&self, key: Key) -> Turn {
        let mut queues = self.0.lock().unwrap();
        queues.retain(|_, queue| queue.strong_count() > 0);
        let queue = match queues.get(&key).and_then(Weak::upgrade) {
            Some(queue) => queue,
            None => {
                let queue = Arc::new(Queue::default());
                queues.insert(key.clone(), Arc::downgrade(&queue));
                queue
            }
        };
        let ready = Arc::new(Notify::new());
        {
            let mut entries = queue.lock().unwrap();
            if entries.is_empty() {
                ready.notify_one();
            }
            entries.push_back(ready.clone());
        }
        Turn { key, queue, ready }
    }
}

pub(crate) struct Turn {
    key: Key,
    queue: Arc<Queue>,
    ready: Arc<Notify>,
}

impl Turn {
    // SessionTools forwards on the same task until Builtins takes the reservation.
    pub(crate) async fn scope<T>(turn: Option<Self>, execution: impl Future<Output = T>) -> T {
        match turn {
            Some(turn) => BATCH_TURN.scope(RefCell::new(Some(turn)), execution).await,
            None => execution.await,
        }
    }

    pub(super) async fn wait(&self, cancel: &CancellationToken) -> Result<()> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(cancelled()),
            () = self.ready.notified() => Ok(()),
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut entries = self.queue.lock().unwrap();
        let position = entries
            .iter()
            .position(|ready| Arc::ptr_eq(ready, &self.ready))
            .expect("reserved mutation turn belongs to its queue");
        entries.remove(position);
        if position == 0
            && let Some(next) = entries.front()
        {
            next.notify_one();
        }
    }
}
