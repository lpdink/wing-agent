use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
};

use tokio::sync::Notify;

use super::{CancellationToken, RequestContext, Result, cancelled};

#[derive(Eq, Hash, PartialEq)]
enum Key {
    Files(String, String),
    Todos(String),
}

type Queue = Mutex<VecDeque<Arc<Notify>>>;

#[derive(Default)]
pub(super) struct Orders(Mutex<HashMap<Key, Weak<Queue>>>);

impl Orders {
    pub(super) fn reserve(&self, context: &RequestContext, name: &str) -> Option<Turn> {
        let key = match name {
            "Write" | "Edit" => Key::Files(context.session_id.clone(), context.request_id.clone()),
            "TodoWrite" => Key::Todos(context.session_id.clone()),
            _ => return None,
        };
        let mut queues = self.0.lock().unwrap();
        queues.retain(|_, queue| queue.strong_count() > 0);
        let queue = match queues.get(&key).and_then(Weak::upgrade) {
            Some(queue) => queue,
            None => {
                let queue = Arc::new(Queue::default());
                queues.insert(key, Arc::downgrade(&queue));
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
        Some(Turn { queue, ready })
    }
}

pub(super) struct Turn {
    queue: Arc<Queue>,
    ready: Arc<Notify>,
}

impl Turn {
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
