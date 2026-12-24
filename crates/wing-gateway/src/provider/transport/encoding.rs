use std::io;

use bytes::Bytes;
use flate2::{Decompress, FlushDecompress, Status};

use super::http_client::Error;

#[derive(Clone, Copy)]
pub(super) enum Coding {
    Gzip,
    Deflate,
}

impl Coding {
    pub(super) fn parse(token: &[u8]) -> Option<Self> {
        if token.eq_ignore_ascii_case(b"gzip") {
            Some(Self::Gzip)
        } else if token.eq_ignore_ascii_case(b"deflate") {
            Some(Self::Deflate)
        } else {
            None
        }
    }
}

pub(super) struct Decoder {
    inner: Decompress,
    first_deflate: bool,
    finished: bool,
}

impl Decoder {
    pub(super) fn new(coding: Coding) -> Self {
        match coding {
            Coding::Gzip => Self {
                inner: Decompress::new_gzip(15),
                first_deflate: false,
                finished: false,
            },
            Coding::Deflate => Self {
                inner: Decompress::new(true),
                first_deflate: true,
                finished: false,
            },
        }
    }

    pub(super) fn decode(&mut self, bytes: Bytes, eof: bool) -> Result<Bytes, Error> {
        let first = std::mem::take(&mut self.first_deflate);
        let mut result = self.inflate(&bytes, FlushDecompress::None);
        if result.is_err() && first {
            self.inner = Decompress::new(false);
            result = self.inflate(&bytes, FlushDecompress::None);
        }
        let mut output = result?;
        if eof {
            output.extend(self.inflate(&[], FlushDecompress::Sync)?);
        }
        Ok(output.into())
    }

    fn inflate(&mut self, mut input: &[u8], flush: FlushDecompress) -> Result<Vec<u8>, Error> {
        let mut output = Vec::new();
        while !self.finished {
            output.reserve(8192);
            let before = self.inner.total_in();
            let written = output.len();
            let status = self
                .inner
                .decompress_vec(input, &mut output, flush)
                .map_err(|error| Error::Decode(io::Error::other(error)))?;
            let used = (self.inner.total_in() - before) as usize;
            input = &input[used..];
            self.finished = status == Status::StreamEnd;
            if used == 0 && output.len() == written {
                break;
            }
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::{
        Compression,
        write::{DeflateEncoder, GzEncoder, ZlibEncoder},
    };

    use super::*;

    #[test]
    fn decodes_the_first_gzip_member_without_requiring_a_footer_at_http_eof() {
        let mut first = GzEncoder::new(Vec::new(), Compression::default());
        first.write_all(b"first").unwrap();
        let first = first.finish().unwrap();
        let mut second = GzEncoder::new(Vec::new(), Compression::default());
        second.write_all(b"second").unwrap();
        for bytes in [
            &[first.as_slice(), &second.finish().unwrap()].concat()[..],
            &first[..first.len() - 4],
        ] {
            assert_eq!(
                Decoder::new(Coding::Gzip)
                    .decode(Bytes::copy_from_slice(bytes), true)
                    .unwrap(),
                "first"
            );
        }
        let mut invalid = first;
        let footer = invalid.len() - 8;
        invalid[footer] ^= 1;
        assert!(matches!(
            Decoder::new(Coding::Gzip).decode(invalid.into(), true),
            Err(Error::Decode(_))
        ));
    }

    #[test]
    fn deflate_accepts_zlib_and_raw_members() {
        let mut wrapped = ZlibEncoder::new(Vec::new(), Compression::default());
        wrapped.write_all(b"deflate").unwrap();
        let mut raw = DeflateEncoder::new(Vec::new(), Compression::default());
        raw.write_all(b"deflate").unwrap();
        for bytes in [wrapped.finish().unwrap(), raw.finish().unwrap()] {
            assert_eq!(
                Decoder::new(Coding::Deflate)
                    .decode(bytes.into(), true)
                    .unwrap(),
                "deflate"
            );
        }
    }
}
