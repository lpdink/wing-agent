use uuid::Uuid;

// BASE PendingCompact.node_uuid is UUID v5 in NAMESPACE_OID. The workspace enables uuid's v4 only.
pub(super) fn candidate_id(start: &str, end: &str, timestamp: &str) -> Uuid {
    let mut input = Uuid::NAMESPACE_OID.as_bytes().to_vec();
    input.extend_from_slice(format!("wing.compact/{start}/{end}/{timestamp}").as_bytes());
    let bit_len = (input.len() as u64) * 8;
    input.push(0x80);
    let padding = (56 + 64 - input.len() % 64) % 64;
    input.resize(input.len() + padding, 0);
    input.extend_from_slice(&bit_len.to_be_bytes());

    let mut digest = [
        0x6745_2301u32,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    for block in input.as_chunks::<64>().0 {
        let mut words = [0u32; 80];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..80 {
            words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = digest;
        for (i, word) in words.into_iter().enumerate() {
            let (round, constant) = match i {
                0..20 => ((b & c) | (!b & d), 0x5a82_7999),
                20..40 => (b ^ c ^ d, 0x6ed9_eba1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(round)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(word);
            (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
        }
        for (state, value) in digest.iter_mut().zip([a, b, c, d, e]) {
            *state = state.wrapping_add(value);
        }
    }
    let mut bytes = [0; 16];
    for (slot, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(digest) {
        slot.copy_from_slice(&word.to_be_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}
