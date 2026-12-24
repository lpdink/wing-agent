use std::sync::{Arc, Mutex};

use crate::boundary::CancellationToken;

#[derive(Default)]
pub(crate) struct WakeWrite(Mutex<Phase>);

#[derive(Default)]
enum Phase {
    #[default]
    Queued,
    Writing(CancellationToken),
    Closed,
}

impl WakeWrite {
    pub(crate) fn begin(self: &Arc<Self>) -> Option<Attempt> {
        let mut phase = self.0.lock().unwrap();
        if !matches!(*phase, Phase::Queued) {
            return None;
        }
        *phase = Phase::Writing(CancellationToken::new());
        Some(Attempt {
            write: self.clone(),
            retained: false,
        })
    }

    pub(crate) fn pending(&self) -> Option<CancellationToken> {
        match &*self.0.lock().unwrap() {
            Phase::Writing(settled) => Some(settled.clone()),
            _ => None,
        }
    }

    pub(crate) fn close(&self) {
        let old = std::mem::replace(&mut *self.0.lock().unwrap(), Phase::Closed);
        if let Phase::Writing(settled) = old {
            settled.cancel();
        }
    }
}

pub(crate) struct Attempt {
    write: Arc<WakeWrite>,
    retained: bool,
}

impl Attempt {
    pub(crate) fn retain(mut self) {
        self.retained = true;
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if self.retained {
            return;
        }
        let old = {
            let mut phase = self.write.0.lock().unwrap();
            if !matches!(*phase, Phase::Writing(_)) {
                return;
            }
            std::mem::take(&mut *phase)
        };
        if let Phase::Writing(settled) = old {
            settled.cancel();
        }
    }
}
