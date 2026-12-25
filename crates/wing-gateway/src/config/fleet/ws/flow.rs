use std::{collections::VecDeque, io::Cursor};

use tokio_tungstenite::tungstenite::protocol::frame::{FrameHeader, coding::OpCode};

// websockets 17.4 Assembler pauses above 16 queued data frames and resumes at or below 4.
const HIGH: usize = 16;
const LOW: usize = HIGH / 4;

struct Payload {
    left: u64,
    data: bool,
    final_frame: bool,
}

#[derive(Default)]
pub(super) struct FrameFlow {
    header: [u8; 14],
    header_len: usize,
    payload: Option<Payload>,
    messages: VecDeque<usize>,
    partial: usize,
    queued: usize,
    paused: bool,
}

impl FrameFlow {
    pub fn observe(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.payload.is_none() {
                let available = bytes.len().min(self.header.len() - self.header_len);
                let end = self.header_len + available;
                self.header[self.header_len..end].copy_from_slice(&bytes[..available]);
                let mut cursor = Cursor::new(&self.header[..end]);
                let Ok(Some((header, left))) = FrameHeader::parse(&mut cursor) else {
                    self.header_len = end;
                    return;
                };
                bytes = &bytes[cursor.position() as usize - self.header_len..];
                self.header_len = 0;
                self.payload = Some(Payload {
                    left,
                    data: matches!(header.opcode, OpCode::Data(_)),
                    final_frame: header.is_final,
                });
            }
            let payload = self.payload.as_mut().unwrap();
            let count = payload.left.min(bytes.len() as u64) as usize;
            bytes = &bytes[count..];
            payload.left -= count as u64;
            if payload.left == 0 {
                let payload = self.payload.take().unwrap();
                if payload.data {
                    self.partial += 1;
                    self.queued += 1;
                    if payload.final_frame {
                        self.messages.push_back(std::mem::take(&mut self.partial));
                    }
                    self.paused |= self.queued > HIGH;
                }
            }
        }
    }

    pub fn consume_partial(&mut self) {
        // The app is already awaiting a message and consumes its fragments as they arrive.
        if self.messages.is_empty() {
            let count = std::mem::take(&mut self.partial);
            self.consume(count);
        }
    }

    pub fn consume_message(&mut self) {
        if let Some(count) = self.messages.pop_front() {
            self.consume(count);
        }
    }

    fn consume(&mut self, count: usize) {
        self.queued -= count;
        self.paused &= self.queued > LOW;
    }

    pub fn can_read(&self) -> bool {
        !self.paused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watermark_counts_fragments_and_resumes_below_four_queued_frames() {
        let mut flow = FrameFlow::default();
        for index in 0..17 {
            flow.observe(&[if index == 0 { 0x02 } else { 0 }, 1, b'x']);
            assert_eq!(flow.can_read(), index < 16);
        }
        flow.observe(&[0x80, 1, b'x']);
        for _ in 0..5 {
            flow.observe(&[0x82]);
            flow.observe(&[0]);
        }
        flow.consume_message();
        assert!(!flow.can_read());
        flow.consume_message();
        assert!(flow.can_read());
    }

    #[test]
    fn incomplete_message_awaited_by_app_does_not_pause_its_next_frame() {
        let mut flow = FrameFlow::default();
        flow.observe(&[0x02, 0]);
        for _ in 0..20 {
            flow.observe(&[0x00, 0]);
        }
        assert!(!flow.can_read());
        flow.consume_partial();
        assert!(flow.can_read());
        flow.observe(&[0x8a, 0, 0x80, 0]);
        flow.consume_message();
        assert_eq!(flow.queued, 0);
    }
}
