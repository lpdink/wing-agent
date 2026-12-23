use std::{fs::File, io::Write};

use super::*;

#[cfg(unix)]
#[test]
fn image_capacity_reads_real_large_gif_and_honors_configured_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let name = dir.path().join("large.gif");
    let mut file = File::create(&name).unwrap();
    let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\0\0\0\xff\xff\xff\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0";
    file.write_all(gif).unwrap();
    file.write_all(b"\x21\xfe").unwrap();
    let block = [0xff; 65536];
    for _ in 0..1025 {
        file.write_all(&block).unwrap();
    }
    file.write_all(b"\0\x3b").unwrap();
    let size = file.metadata().unwrap().len();
    drop(file);
    let result = read_image(&name, size, 8000, &CancellationToken::new())
        .ok()
        .unwrap();
    assert_eq!(
        (result.1.bytes, result.1.width, result.1.height),
        (size as i64, 1, 1)
    );
    assert_eq!(result.2.len() as u64, size);
    assert_eq!(&result.2[..gif.len()], gif);
    assert_eq!(&result.2[result.2.len() - 2..], b"\0\x3b");
    assert!(
        matches!(read_image(&name, size - 1, 8000, &CancellationToken::new()),
        Err(super::super::Failure::Tool(detail)) if detail.contains("config images.max_bytes"))
    );
    eprintln!("image_capacity: legal GIF bytes={size}; old ceiling=67108864");
}

#[test]
fn malformed_and_padded_image_headers_have_bounded_dimension_parsing() {
    assert_eq!(
        jpeg_dimensions(
            b"\xff\xd8\xff\xff\xd0\xff\xe0\x00\x02\xff\xc0\x00\x07\x08\x00\x09\x00\x11"
        ),
        Some((17, 9))
    );
    assert_eq!(jpeg_dimensions(b"\xff\xd8\xff\xe0\x00\x01"), None);
    assert_eq!(
        jpeg_dimensions(b"\xff\xd8\xff\xda\xff\xc0\x00\x07\x08\x00\x09\x00\x11"),
        None
    );
    assert_eq!(jpeg_dimensions(b"\xff\xd8\xff\xd9"), None);
    assert_eq!(webp_dimensions(b"RIFF\0\0\0\0WEBPXXXX"), None);
}
