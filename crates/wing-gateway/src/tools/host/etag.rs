//! Starlette FileResponse hashes the textual stat tuple with MD5 for its opaque ETag.

use chrono::{DateTime, Utc};

const SHIFT: [u32; 16] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
// RFC 1321 T[i], in round order.
#[rustfmt::skip]
const TABLE: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

pub(super) fn stat_timestamp(time: DateTime<Utc>) -> f64 {
    time.timestamp() as f64 + f64::from(time.timestamp_subsec_nanos()) * 1e-9
}

pub(super) fn workspace_etag(time: DateTime<Utc>, size: u64) -> String {
    let seconds = stat_timestamp(time);
    // Python and Rust use the shortest round-trippable decimal, with different exponent padding.
    let mut timestamp = format!("{seconds:?}");
    if let Some((mantissa, exponent)) = timestamp.split_once('e') {
        let exponent: i32 = exponent.parse().expect("f64 exponent is an integer");
        timestamp = format!("{mantissa}e{exponent:+03}");
    }
    let tuple = format!("{timestamp}-{size}");
    let digest = stat_tuple_digest(tuple.as_bytes());
    format!(
        "\"{:08x}{:08x}{:08x}{:08x}\"",
        digest[0], digest[1], digest[2], digest[3]
    )
}

fn stat_tuple_digest(tuple: &[u8]) -> [u32; 4] {
    // A finite filesystem timestamp and u64 size fit within one padded block.
    let mut block = [0; 64];
    block[..tuple.len()].copy_from_slice(tuple);
    block[tuple.len()] = 0x80;
    block[56..].copy_from_slice(&(tuple.len() as u64 * 8).to_le_bytes());
    let mut words = [0; 16];
    for (word, chunk) in words.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*chunk);
    }
    let initial: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let [mut a, mut b, mut c, mut d] = initial;
    for (i, constant) in TABLE.into_iter().enumerate() {
        let (bits, word) = match i / 16 {
            0 => ((b & c) | (!b & d), i),
            1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
            2 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let next = a
            .wrapping_add(bits)
            .wrapping_add(constant)
            .wrapping_add(words[word])
            .rotate_left(SHIFT[(i / 16) * 4 + i % 4]);
        [a, b, c, d] = [d, b.wrapping_add(next), b, c];
    }
    std::array::from_fn(|i| [a, b, c, d][i].wrapping_add(initial[i]).swap_bytes())
}
