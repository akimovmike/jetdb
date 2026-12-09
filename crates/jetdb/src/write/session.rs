//! The write session: the page overlay of a database and its output.

use crate::file::{mask_header, PageReader};

use super::WriteError;

/// The bytes of the database as `reader` now reads, overlay included, in
/// their stored form: page 0 with its header encrypted again, the others raw
/// (a plain database has no per-page cipher).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "its only caller is the save path of phase P1")
)]
pub(crate) fn serialize(reader: &mut PageReader) -> Result<Vec<u8>, WriteError> {
    if !reader.is_plain() {
        return Err(WriteError::Unsupported(
            "a database with a page key or Office encryption".into(),
        ));
    }
    if reader.in_scope() {
        return Err(WriteError::Unsupported(
            "a staging scope is still open".into(),
        ));
    }
    let version = reader.header().version;
    let page_size = reader.format().page_size;
    let pages = reader.page_count();
    let mut out = Vec::with_capacity(pages as usize * page_size);
    for page in 0..pages {
        let bytes = reader.read_page(page)?;
        if page == 0 {
            let start = out.len();
            out.extend_from_slice(bytes);
            mask_header(&mut out[start..], version);
        } else {
            out.extend_from_slice(bytes);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::{Path, PathBuf};

    use super::super::tests::{load, reader};
    use super::*;
    use crate::file::FileError;
    use crate::format::JetVersion;

    const FLOOR_JET4: usize = 40;
    const FLOOR_ACE12: usize = 25;
    const FLOOR_ACE14: usize = 20;
    const PS: usize = 4096;
    /// Inside the header region the cipher covers.
    const MASKED: std::ops::Range<usize> = 0x18..0x18 + 128;

    fn corpus(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.path());
        for e in entries {
            let path = e.path();
            if path.is_dir() {
                corpus(&path, out);
            } else if matches!(
                path.extension().and_then(|x| x.to_str()),
                Some("mdb" | "accdb")
            ) {
                out.push(path);
            }
        }
    }

    #[test]
    fn serialize_every_page_through_overlay_is_byte_identical() {
        let mut files = Vec::new();
        corpus(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata"),
            &mut files,
        );
        let (mut jet4, mut ace12, mut ace14) = (0, 0, 0);
        for path in files {
            let bytes = std::fs::read(&path).unwrap();
            let mut r = match PageReader::open_reader(Cursor::new(bytes.clone())) {
                Ok(r) => r,
                Err(FileError::PasswordRequired) => continue,
                Err(e) => panic!("{}: {e}", path.display()),
            };
            if r.header().version.is_jet3() || !r.is_plain() {
                continue;
            }
            match r.header().version {
                JetVersion::Jet4 => jet4 += 1,
                JetVersion::Ace12 => ace12 += 1,
                JetVersion::Ace14 => ace14 += 1,
                _ => {}
            }
            r.begin();
            for page in 0..r.page_count() {
                let own = r.read_page_copy(page).unwrap();
                r.write_page(page, own).unwrap();
            }
            r.commit();
            assert_eq!(r.dirty_pages().len(), r.page_count() as usize);
            assert!(
                serialize(&mut r).unwrap() == bytes,
                "{}: output differs from the source",
                path.display()
            );
        }
        assert!(jet4 >= FLOOR_JET4, "only {jet4} Jet4 files");
        assert!(ace12 >= FLOOR_ACE12, "only {ace12} ACE12 files");
        assert!(ace14 >= FLOOR_ACE14, "only {ace14} ACE14 files");
    }

    #[test]
    fn serialize_emits_overlay_mutation_at_exact_offset() {
        let src = load("V2003/testV2003.mdb");
        let mut r = reader(src.clone());
        let k = 7;
        assert!(r.page_count() > k);
        let mut p0 = r.read_page_copy(0).unwrap();
        p0[0x300] ^= 0xFF;
        let mut pk = r.read_page_copy(k).unwrap();
        pk[100] ^= 0x55;
        r.begin();
        r.write_page(0, p0).unwrap();
        r.write_page(k, pk).unwrap();
        r.commit();
        let out = serialize(&mut r).unwrap();
        assert_eq!(out.len(), src.len());
        let diff: Vec<usize> = (0..src.len()).filter(|&i| out[i] != src[i]).collect();
        assert_eq!(diff, [0x300, k as usize * PS + 100]);
    }

    #[test]
    fn serialize_reencrypts_page0_header() {
        let src = load("V2003/testV2003.mdb");
        let mut r = reader(src.clone());
        let at = 0x18 + 40;
        let mut p0 = r.read_page_copy(0).unwrap();
        p0[at] ^= 0xFF;
        let plain = p0[at];
        r.begin();
        r.write_page(0, p0).unwrap();
        r.commit();
        let out = serialize(&mut r).unwrap();
        assert!(MASKED.contains(&at));
        // Stored masked: the byte is not the plaintext one.
        assert_ne!(out[at], plain);
        // Only the keystream bytes at the changed offset differ from the source.
        assert_eq!(out[at], src[at] ^ 0xFF);
        let mut reopened = reader(out);
        assert_eq!(reopened.read_page(0).unwrap()[at], plain);
    }

    #[test]
    fn serialize_refuses_an_open_scope_and_a_keyed_database() {
        let mut r = reader(load("V2003/testV2003.mdb"));
        r.begin();
        assert!(matches!(serialize(&mut r), Err(WriteError::Unsupported(_))));
        r.rollback();
        assert!(serialize(&mut r).is_ok());

        // A page key in the header, set through the header cipher.
        let mut bytes = load("V2003/testV2003.mdb");
        mask_header(&mut bytes[..PS], JetVersion::Jet4);
        bytes[crate::format::db_header::DB_KEY] = 1;
        mask_header(&mut bytes[..PS], JetVersion::Jet4);
        let mut keyed = reader(bytes);
        assert!(!keyed.is_plain());
        assert!(matches!(
            serialize(&mut keyed),
            Err(WriteError::Unsupported(_))
        ));
    }
}
