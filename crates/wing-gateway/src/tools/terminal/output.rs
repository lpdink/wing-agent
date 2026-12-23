use std::{collections::VecDeque, sync::Mutex};

use bytes::{Bytes, BytesMut};
use tokio::sync::Notify;

use super::process::Exit;

const BLOCK: usize = 64 * 1024;
const CAPACITY: usize = 4 * 1024 * 1024;

pub(super) enum Output {
    Data(Bytes),
    Exit(Exit),
}

#[derive(Default)]
pub(super) struct ViewerOutput {
    queued: Mutex<Queued>,
    ready: Notify,
}

#[derive(Default)]
struct Queued {
    bytes: usize,
    chunks: VecDeque<BytesMut>,
    exit: Option<Exit>,
}

impl ViewerOutput {
    pub(super) fn send(&self, output: Output) -> bool {
        let mut queued = self.queued.lock().unwrap();
        match output {
            Output::Data(data) => {
                if queued.bytes + data.len() > CAPACITY {
                    return false;
                }
                queued.bytes += data.len();
                let mut remaining = data.as_ref();
                if let Some(tail) = queued.chunks.back_mut() {
                    let (part, rest) =
                        remaining.split_at((BLOCK - tail.len()).min(remaining.len()));
                    tail.extend_from_slice(part);
                    remaining = rest;
                }
                for chunk in remaining.chunks(BLOCK) {
                    let mut block = BytesMut::with_capacity(BLOCK);
                    block.extend_from_slice(chunk);
                    queued.chunks.push_back(block);
                }
            }
            Output::Exit(exit) => queued.exit = Some(exit),
        }
        self.ready.notify_one();
        true
    }

    pub(super) async fn recv(&self) -> Output {
        loop {
            {
                let mut queued = self.queued.lock().unwrap();
                if let Some(data) = queued.chunks.pop_front() {
                    queued.bytes -= data.len();
                    return Output::Data(data.freeze());
                }
                if let Some(exit) = queued.exit.take() {
                    return Output::Exit(exit);
                }
            }
            self.ready.notified().await;
        }
    }
}

#[cfg(test)]
mod tests;
