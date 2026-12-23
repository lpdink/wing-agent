use std::collections::VecDeque;

use bytes::{Bytes, BytesMut};

const BYTE_LIMIT: usize = 8 * 1024 * 1024;
const LINE_LIMIT: usize = 5_000;
const BLOCK: usize = 8 * 1024;
const RESET: &[u8] = b"\x1b[0m\x1b[2J\x1b[H";
const TRUNCATED: &[u8] = "\x1b[2m—— 更早的历史已滚出 ——\x1b[0m\r\n".as_bytes();

#[derive(Default)]
pub(super) struct History {
    chunks: VecDeque<Bytes>,
    tail: BytesMut,
    lines: VecDeque<u64>,
    head: u64,
    start: u64,
    end: u64,
}

pub(super) struct Replay {
    pub truncated: bool,
    chunks: Vec<Bytes>,
    skip: usize,
}

impl Replay {
    pub fn into_bytes(self) -> Bytes {
        let prefix_len = RESET.len() + if self.truncated { TRUNCATED.len() } else { 0 };
        let len = self.chunks.iter().map(Bytes::len).sum::<usize>() - self.skip;
        let mut replay = BytesMut::with_capacity(prefix_len + len);
        replay.extend_from_slice(RESET);
        if self.truncated {
            replay.extend_from_slice(TRUNCATED);
        }
        for (index, chunk) in self.chunks.into_iter().enumerate() {
            let skip = if index == 0 { self.skip } else { 0 };
            replay.extend_from_slice(&chunk[skip..]);
        }
        replay.freeze()
    }
}

impl History {
    pub fn append(&mut self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        if self.tail.len() + data.len() > BLOCK && !self.tail.is_empty() {
            self.chunks
                .push_back(std::mem::take(&mut self.tail).freeze());
        }
        let last = data[data.len() - 1];
        self.lines
            .extend(memchr::memchr_iter(b'\n', &data).map(|i| self.end + i as u64));
        self.end += data.len() as u64;
        if data.len() >= BLOCK {
            self.chunks.push_back(data);
        } else {
            self.tail.extend_from_slice(&data);
        }

        let mut start = self.start.max(self.end.saturating_sub(BYTE_LIMIT as u64));
        let mut line_boundary = None;
        while self.lines.front().is_some_and(|&line| line < start) {
            line_boundary = self.lines.pop_front().map(|line| line + 1);
        }
        if start > self.start
            && line_boundary != Some(start)
            && let Some(line) = self.lines.pop_front()
        {
            start = line + 1;
        }
        let partial = usize::from(start < self.end && last != b'\n');
        while self.lines.len() + partial > LINE_LIMIT {
            start = self.lines.pop_front().expect("line over budget") + 1;
        }

        // Avoid beginning replay in a UTF-8 continuation sequence, even across blocks.
        while let Some(chunk) = self.chunks.front() {
            let end = self.head + chunk.len() as u64;
            start = skip_continuations(start, self.head, chunk);
            if start < end {
                break;
            }
            self.chunks.pop_front();
            self.head = end;
        }
        if self.chunks.is_empty() {
            start = skip_continuations(start, self.head, &self.tail);
        }
        self.start = start;
    }

    pub fn snapshot(&self) -> Replay {
        let mut chunks: Vec<_> = self.chunks.iter().cloned().collect();
        if !self.tail.is_empty() {
            chunks.push(Bytes::copy_from_slice(&self.tail));
        }
        Replay {
            truncated: self.start != 0,
            chunks,
            skip: (self.start - self.head) as usize,
        }
    }
}

fn skip_continuations(mut start: u64, head: u64, chunk: &[u8]) -> u64 {
    while start > 0
        && chunk
            .get((start - head) as usize)
            .is_some_and(|byte| byte & 0xc0 == 0x80)
    {
        start += 1;
    }
    start
}
