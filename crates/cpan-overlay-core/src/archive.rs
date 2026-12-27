//! Facts about an archive's actual bytes, as recorded in the manifest and
//! published in `CHECKSUMS`.

use std::io::{self, Read, Write};

use flate2::read::MultiGzDecoder;
use md5::Md5;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveInfo {
    pub size: u64,
    pub digests: Digests,
    /// Digests of the decompressed stream, for gzip archives only.
    pub ungz: Option<Digests>,
}

/// Lowercase hex digests of one byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Digests {
    pub md5: String,
    pub sha256: String,
}

/// Whether CHECKSUMS carries `-ungz` digests for this file, by the same
/// file name rule as CPAN::Checksums.
pub fn is_gzip_name(file_name: &str) -> bool {
    file_name.ends_with(".gz") || file_name.ends_with(".tgz")
}

/// Inspect the bytes of the archive called `file_name`. Fails if a gzip
/// archive does not decompress completely.
pub fn inspect(file_name: &str, bytes: &[u8]) -> io::Result<ArchiveInfo> {
    let (size, digests) = digest(bytes)?;
    let ungz = if is_gzip_name(file_name) {
        Some(digest(MultiGzDecoder::new(bytes))?.1)
    } else {
        None
    };
    Ok(ArchiveInfo {
        size,
        digests,
        ungz,
    })
}

/// Hash a stream without holding it in memory.
fn digest(mut from: impl Read) -> io::Result<(u64, Digests)> {
    struct Hashers(Md5, Sha256);
    impl Write for Hashers {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.update(buf);
            self.1.update(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut h = Hashers(Md5::new(), Sha256::new());
    let size = io::copy(&mut from, &mut h)?;
    Ok((
        size,
        Digests {
            md5: crate::hex(&h.0.finalize()),
            sha256: crate::hex(&h.1.finalize()),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TGZ: &[u8] = include_bytes!("../tests/fixtures/checksums/Personal-Tools-0.01.tar.gz");

    #[test]
    fn plain_archives_have_no_ungz_digests() {
        let info = inspect("Foo-1.0.zip", b"abc").unwrap();
        assert_eq!(info.size, 3);
        assert_eq!(info.digests.md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            info.digests.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(info.ungz, None);
    }

    #[test]
    fn damaged_gzip_is_an_error() {
        assert!(inspect("Foo-1.0.tar.gz", b"not gzip").is_err());
        assert!(inspect("Foo-1.0.tgz", &TGZ[..TGZ.len() - 9]).is_err());
    }
}
