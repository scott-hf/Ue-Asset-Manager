//! A `BufReader` whose seeks keep the buffer.
//!
//! `ZipArchive::new` (zip 8.1) seeks to the position it is already at after every central directory entry, and
//! `std::io::BufReader::seek` drops its buffer on every call. With a 1 MiB buffer a 150,000 entry pack then read
//! 147 GB just to open (measured 2026-12-30 on scott-server). `seek_relative` keeps what is still inside.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub(crate) struct KeepBuf<R> {
    inner: BufReader<R>,
    pos: u64,
}

impl<R: Read + Seek> KeepBuf<R> {
    /// `r` must be at its start.
    pub(crate) fn new(r: R) -> Self {
        KeepBuf {
            inner: BufReader::with_capacity(1 << 20, r),
            pos: 0,
        }
    }
}

/// The one way to open a zip on disk for `ZipArchive`.
pub(crate) fn open(path: &Path) -> io::Result<KeepBuf<File>> {
    Ok(KeepBuf::new(File::open(path)?))
}

impl<R: Read> Read for KeepBuf<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Seek> Seek for KeepBuf<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(_) => None,
        };
        let step = target.and_then(|t| i64::try_from(i128::from(t) - i128::from(self.pos)).ok());
        self.pos = match (target, step) {
            (Some(t), Some(d)) => {
                self.inner.seek_relative(d)?;
                t
            }
            _ => self.inner.seek(to)?,
        };
        Ok(self.pos)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Cursor, Write};
    use std::rc::Rc;

    struct Counting(Cursor<Vec<u8>>, Rc<Cell<u64>>);
    impl Read for Counting {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(b)?;
            self.1.set(self.1.get() + n as u64);
            Ok(n)
        }
    }
    impl Seek for Counting {
        fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
            self.0.seek(p)
        }
    }

    #[test]
    fn opening_a_zip_with_many_entries_reads_its_directory_once() {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for i in 0..2000 {
            w.start_file(
                format!("Content/A{i}.uasset"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            w.write_all(&[i as u8; 64]).unwrap();
        }
        let bytes = w.finish().unwrap().into_inner();
        let len = bytes.len() as u64;
        let read = Rc::new(Cell::new(0));
        let mut z =
            zip::ZipArchive::new(KeepBuf::new(Counting(Cursor::new(bytes), read.clone()))).unwrap();
        assert!(
            read.get() < 4 * len,
            "{} read of a {len} byte zip",
            read.get()
        );
        let mut got = Vec::new();
        z.by_index(1999).unwrap().read_to_end(&mut got).unwrap();
        assert_eq!(got, [1999usize as u8; 64]);
    }

    #[test]
    fn seeks_land_where_a_plain_cursor_lands() {
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let (mut a, mut b) = (KeepBuf::new(Cursor::new(data.clone())), Cursor::new(data));
        for to in [
            SeekFrom::Start(10),
            SeekFrom::Start(2_500_000),
            SeekFrom::Current(-1_700_000),
            SeekFrom::End(-5),
            SeekFrom::Current(-3),
            SeekFrom::Start(0),
            SeekFrom::Start(3_000_010),
            SeekFrom::Start(4),
        ] {
            assert_eq!(a.seek(to).unwrap(), b.seek(to).unwrap());
            let (mut x, mut y) = ([0u8; 7], [0u8; 7]);
            assert_eq!(a.read(&mut x).unwrap(), b.read(&mut y).unwrap());
            assert_eq!(x, y);
            assert_eq!(a.stream_position().unwrap(), b.stream_position().unwrap());
        }
        assert!(a.seek(SeekFrom::Current(-10_000_000)).is_err());
    }
}
