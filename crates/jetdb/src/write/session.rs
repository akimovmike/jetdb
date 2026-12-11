//! The write session: the page overlay of a database and its output.

use std::collections::BTreeSet;
use std::io::{Cursor, Write};
#[cfg(any(unix, windows, test))]
use std::io::{Read, Seek, SeekFrom};
#[cfg(any(unix, windows))]
use std::path::{Path, PathBuf};

#[cfg(any(unix, windows, test))]
use sha2::{Digest, Sha256};

use super::edit::{self, RowId};
use super::fsck::{fsck, gate, FsckReport};
use super::pages::{empty_data_page, parse_data_page, Pages, TYPE_DATA};
use super::{caps, tdef_raw, umap, WriteError};
use crate::catalog::{find_table, read_catalog};
use crate::data::Value;
#[cfg(any(unix, windows, test))]
use crate::file::MAX_PAGES;
use crate::file::{mask_header, FileError, PageReader};
use crate::table::TableDef;

/// The most bytes a database can have (2 GiB).
#[cfg(any(unix, windows, test))]
const MAX_BYTES: u64 = MAX_PAGES as u64 * 4096;

/// Where a session's bytes came from, to tell the source file from a
/// destination later.
#[cfg(any(unix, windows))]
struct SourceId {
    canonical: PathBuf,
    #[cfg(unix)]
    dev_ino: (u64, u64),
    /// Permission bits of the source, which its output is created with.
    #[cfg(unix)]
    mode: u32,
}

/// A database opened for writing: a private in-memory copy of its bytes, with
/// the changes staged over it. The source is never modified, and edits made
/// to it after the session opened do not reach the output.
pub struct WriteSession {
    pub(super) reader: PageReader,
    #[cfg(any(unix, windows))]
    source: Option<SourceId>,
    pub(super) source_report: FsckReport,
}

impl WriteSession {
    /// Open the database at `path` for writing.
    ///
    /// Reads the whole file once into memory (it is read twice and compared,
    /// so a file that changes under the read is refused) and keeps no handle.
    /// Refuses a database that Access may have open (its `.ldb` or `.laccdb`
    /// lock file sits next to it), and any that [`from_bytes`](Self::from_bytes)
    /// refuses.
    #[cfg(any(unix, windows))]
    pub fn open(path: impl AsRef<Path>) -> Result<Self, WriteError> {
        let path = path.as_ref();
        if let Some(lock) = lock_path(path) {
            if lock.exists() {
                return Err(WriteError::Locked(lock));
            }
        }
        // Before `File::open`, which waits on a FIFO until something writes to it.
        if !std::fs::metadata(path)?.is_file() {
            return Err(WriteError::Unsupported(
                "a path that is not a regular file".into(),
            ));
        }
        let mut file = std::fs::File::open(path)?;
        let m1 = file.metadata()?;
        if !m1.is_file() {
            return Err(WriteError::Unsupported(
                "a path that is not a regular file".into(),
            ));
        }
        if m1.len() > MAX_BYTES {
            return Err(WriteError::Unsupported(
                "a file over 2 GiB, the most Access allows".into(),
            ));
        }
        let bytes = snapshot(&mut file)?;
        let m2 = file.metadata()?;
        if m1.len() != m2.len() || m1.modified().ok() != m2.modified().ok() {
            return Err(WriteError::SourceChanged);
        }
        drop(file);
        let source = SourceId {
            canonical: std::fs::canonicalize(path)?,
            #[cfg(unix)]
            dev_ino: {
                use std::os::unix::fs::MetadataExt;
                (m2.dev(), m2.ino())
            },
            #[cfg(unix)]
            mode: {
                use std::os::unix::fs::PermissionsExt;
                m2.permissions().mode() & 0o777
            },
        };
        Self::start(bytes, Some(source))
    }

    /// Start a session over the bytes of a database.
    ///
    /// Refuses, with [`WriteError::Unsupported`], a database with Office
    /// encryption or a page key, and any version but Jet4, ACE12 and ACE14.
    /// Refuses with [`WriteError::Refused`] a database whose own consistency
    /// check has findings that no save could ever get past.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, WriteError> {
        Self::start(
            bytes,
            #[cfg(any(unix, windows))]
            None,
        )
    }

    fn start(
        bytes: Vec<u8>,
        #[cfg(any(unix, windows))] source: Option<SourceId>,
    ) -> Result<Self, WriteError> {
        let mut reader = PageReader::open_reader(Cursor::new(bytes)).map_err(|e| match e {
            FileError::PasswordRequired | FileError::UnsupportedEncryption { .. } => {
                WriteError::Unsupported("a database with Office encryption".into())
            }
            e => WriteError::File(e),
        })?;
        let header = reader.header();
        if header.version.is_jet3() {
            return Err(WriteError::Unsupported(
                "a Jet3 (Access 97) database".into(),
            ));
        }
        if header.db_key != 0 {
            return Err(WriteError::Unsupported("a database with a page key".into()));
        }
        caps::cohort(header.version)?;
        let source_report = fsck(&mut reader)?;
        gate(
            &source_report,
            &source_report,
            &BTreeSet::new(),
            &BTreeSet::new(),
        )
        .map_err(WriteError::Refused)?;
        Ok(Self {
            reader,
            #[cfg(any(unix, windows))]
            source,
            source_report,
        })
    }

    /// Write the output to `out` once it has passed the save gate.
    ///
    /// The bytes are serialized, checked by fsck and the gate, and only then
    /// written, so a refused save writes nothing. The sink is not atomic: a
    /// write error can leave a partial stream, which the caller must discard.
    /// Only [`save`](Self::save) publishes atomically.
    ///
    /// Refuses with [`WriteError::Refused`] the findings the gate rejects, and
    /// with [`WriteError::Unsupported`] while a staging scope is open.
    pub fn save_to(&mut self, out: &mut impl Write) -> Result<(), WriteError> {
        let bytes = self.checked_output()?;
        out.write_all(&bytes)?;
        Ok(())
    }

    /// The serialized output, after fsck and the gate passed on those very
    /// bytes (not on the overlay view), so nothing can change between the
    /// check and the write.
    fn checked_output(&mut self) -> Result<Vec<u8>, WriteError> {
        let bytes = serialize(&mut self.reader)?;
        let report = fsck(&mut PageReader::open_reader(Cursor::new(bytes.clone()))?)?;
        let rebuilt = BTreeSet::new();
        gate(
            &report,
            &self.source_report,
            &self.reader.dirty_pages(),
            &rebuilt,
        )
        .map_err(WriteError::Refused)?;
        Ok(bytes)
    }

    /// Save the output as the file `dest`, once it has passed the save gate.
    ///
    /// The bytes go to a temporary file next to `dest`, which is synced and
    /// then published: without `overwrite` by a hard link, which fails when
    /// `dest` exists ([`WriteError::DestExists`]), so nothing is replaced; with
    /// it by a rename. A failure removes the temporary file. On unix the
    /// output has the permission bits of the source (of `dest` when it is
    /// replaced), so it is never more permissive than its input.
    ///
    /// Refuses with [`WriteError::DestIsSource`] an `overwrite` onto the
    /// source file (by path, or on unix by inode, through a link), with
    /// [`WriteError::Locked`] a `dest` with an Access lock file next to it,
    /// and with [`WriteError::Io`] a file system without hard links (FAT, SMB)
    /// when `overwrite` is off.
    #[cfg(any(unix, windows))]
    pub fn save(&mut self, dest: impl AsRef<Path>, overwrite: bool) -> Result<(), WriteError> {
        let dest = dest.as_ref();
        if overwrite && self.is_source(dest)? {
            return Err(WriteError::DestIsSource);
        }
        if let Some(lock) = lock_path(dest) {
            if lock.exists() {
                return Err(WriteError::Locked(lock));
            }
        }
        let bytes = self.checked_output()?;
        let dir = match dest.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let name = dest
            .file_name()
            .ok_or_else(|| WriteError::Unsupported("a destination with no file name".into()))?
            .to_string_lossy();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let existing = overwrite
                .then(|| std::fs::metadata(dest).ok())
                .flatten()
                .map(|m| m.permissions().mode() & 0o777);
            let source = self.source.as_ref().map(|s| s.mode);
            if let Some(mode) = existing.or(source) {
                options.mode(mode);
            }
        }
        let (tmp, file) = 'create: {
            for i in 0..100 {
                let tmp = dir.join(format!(".{name}.{i}.jetdb-tmp"));
                match options.open(&tmp) {
                    Ok(file) => break 'create (tmp, file),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            return Err(WriteError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "no free temporary file name",
            )));
        };
        // ponytail: no Drop guard, so a panic between here and the publish can
        // leave the temporary file behind; add one if that is ever seen.
        let published = (|| -> Result<(), WriteError> {
            let mut file = file;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            if overwrite {
                std::fs::rename(&tmp, dest)?;
            } else {
                // ponytail: no replace on any OS; fails with `Io` where hard
                // links are unsupported (FAT, SMB). Windows cannot tell a hard
                // link to the source, which is safe because nothing is replaced.
                match std::fs::hard_link(&tmp, dest) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Err(WriteError::DestExists)
                    }
                    Err(e) => return Err(e.into()),
                }
                std::fs::remove_file(&tmp)?;
            }
            #[cfg(unix)]
            std::fs::File::open(dir)?.sync_all()?;
            Ok(())
        })();
        if published.is_err() {
            // Already gone after a rename; any other failure leaves it here.
            let _ = std::fs::remove_file(&tmp);
        }
        published
    }

    /// Whether `dest` is the file this session was opened from: the same
    /// inode on unix (a link counts), the same canonical path otherwise. When
    /// the question cannot be answered, it is an error, so a save refuses.
    #[cfg(any(unix, windows))]
    fn is_source(&self, dest: &Path) -> Result<bool, WriteError> {
        let Some(source) = &self.source else {
            return Ok(false);
        };
        #[cfg(unix)]
        if let Ok(m) = std::fs::metadata(dest) {
            use std::os::unix::fs::MetadataExt;
            if (m.dev(), m.ino()) == source.dev_ino {
                return Ok(true);
            }
        }
        let canonical = match std::fs::canonicalize(dest) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let name = dest.file_name().ok_or_else(|| {
                    WriteError::Unsupported("a destination with no file name".into())
                })?;
                let dir = match dest.parent() {
                    Some(p) if !p.as_os_str().is_empty() => p,
                    _ => Path::new("."),
                };
                std::fs::canonicalize(dir)?.join(name)
            }
            Err(e) => return Err(e.into()),
        };
        Ok(canonical == source.canonical)
    }

    /// The catalog of the session's snapshot, with the pending edits: the
    /// objects a caller decides policy on, read from the same bytes it edits.
    pub fn catalog(&mut self) -> Result<Vec<crate::catalog::CatalogEntry>, WriteError> {
        Ok(read_catalog(&mut self.reader)?)
    }

    /// The definition of the local table `table` as the session sees it now,
    /// with the pending edits. Refuses an unknown name and a linked table with
    /// [`WriteError::Unsupported`].
    pub fn table_def(&mut self, table: &str) -> Result<TableDef, WriteError> {
        edit::table_def(self, table)
    }

    /// The live rows of `table` in (page, slot) order of their header slots,
    /// the values in the order of [`TableDef::columns`], read through the
    /// pending edits. A moved row is listed under the id of its stub.
    ///
    /// A row that counts as live but cannot be read is an error, never
    /// skipped, so a caller that selects rows by value cannot miss one.
    pub fn rows(&mut self, table: &str) -> Result<Vec<(RowId, Vec<Value>)>, WriteError> {
        edit::rows(self, table)
    }

    /// Add one row to `table`. A column not in `values` is NULL (a Boolean,
    /// false). Returns the id of the new row.
    ///
    /// Refuses with [`WriteError::Unsupported`], before anything changes, a
    /// table with an index, a rule, a calculated, AutoNumber or complex
    /// column and the like (see docs/write-plan-p2.md, "Refusals"), a column
    /// that is unknown or given twice, no value at all, a Required column or
    /// one with a default that is not given, and a row over 4060 bytes. A
    /// failure leaves the session as it was. Findings of other tables that
    /// share a usage-map page with this one refuse at the save, not here.
    pub fn insert(&mut self, table: &str, values: &[(&str, Value)]) -> Result<RowId, WriteError> {
        edit::insert(self, table, values)
    }

    /// Set the columns `set` of the rows `ids` of `table`, all or none, and
    /// give how many rows were changed.
    ///
    /// The ids are those of [`rows`](Self::rows) and stay the ids of their
    /// rows: a row that does not grow is rewritten where it is, one that does
    /// moves behind a stub in its slot. Every byte of a row that no set
    /// column owns is kept, so the keys of its indexes stay as they are; that
    /// is why a column of any index cannot be set. The old long values of a
    /// Memo or OLE column that is set are left orphaned.
    ///
    /// Refuses with [`WriteError::Unsupported`], before anything changes, an
    /// id that is not a live row of the table (see [`delete`](Self::delete)),
    /// an id given twice or none at all, no column to set, a column that is
    /// unknown, given twice, in an index, an AutoNumber, a complex, a
    /// hyperlink or an AppendOnly column, one with a ValidationRule, and the
    /// tables and values [`insert`](Self::insert) refuses, a table with a
    /// calculated column included. A row too short to have a set column is
    /// refused too.
    pub fn update(
        &mut self,
        table: &str,
        ids: &[RowId],
        set: &[(&str, Value)],
    ) -> Result<usize, WriteError> {
        edit::update(self, table, ids, set)
    }

    /// Delete the rows `ids` of `table`, all or none, and give how many.
    ///
    /// Each id must be the header slot of a live row of the table (a stub
    /// for a moved row; a moved row's own slot is no id); an id given twice,
    /// an empty list and any other slot are refused. The slots are flagged
    /// deleted and their bytes kept; the stub's target is flagged too. Long
    /// values are left where they are.
    pub fn delete(&mut self, table: &str, ids: &[RowId]) -> Result<usize, WriteError> {
        edit::delete(self, table, ids)
    }

    /// Run `f` as one all-or-nothing step: if it fails, every page it wrote
    /// or appended is restored. A panic leaves the scope open, so a save
    /// refuses afterwards.
    pub(crate) fn staged<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, WriteError>,
    ) -> Result<T, WriteError> {
        self.reader.begin();
        match f(self) {
            Ok(v) => {
                self.reader.commit();
                Ok(v)
            }
            Err(e) => {
                self.reader.rollback();
                Err(e)
            }
        }
    }

    /// Append `content` as a new page, mark it allocated in the global map and
    /// add it to each usage map (by `pg_row`), as one staged step. Pages are
    /// only ever appended, never reused, so no allocator state exists besides
    /// the pages themselves.
    pub(crate) fn alloc_page(&mut self, content: Vec<u8>, maps: &[u32]) -> Result<u32, WriteError> {
        self.staged(|s| {
            let n = s.reader.append_page(content)?;
            s.clear_global(n)?;
            for &map in maps {
                s.map_add(map, n)?;
            }
            Ok(n)
        })
    }

    /// Give `table` a new empty data page, in its owned-pages map and, when it
    /// has one, its free-space map. Returns the page number.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "only tests append by table name; `insert` appends through `place_row`"
        )
    )]
    pub(crate) fn append_empty_data_page(&mut self, table: &str) -> Result<u32, WriteError> {
        let tdef = find_table(&read_catalog(&mut self.reader)?, table)?.table_page;
        let raw = tdef_raw::parse(&mut Pages::new(&mut self.reader), tdef)
            .map_err(|e| WriteError::Unsupported(format!("table {table}: {e}")))?;
        if raw.owned_map == 0 {
            return Err(WriteError::Unsupported(format!(
                "table {table} has no owned-pages map"
            )));
        }
        let mut maps = vec![raw.owned_map];
        if raw.free_map != 0 {
            maps.push(raw.free_map);
        }
        let page = empty_data_page(self.reader.format().page_size, tdef);
        self.alloc_page(page, &maps)
    }

    /// The page a new row of `len` bytes goes to, for the table or column
    /// whose usage maps are the rows `owned` and `free` (0: no free-space
    /// map) and whose pages carry `owner` in their header (the tdef page, or
    /// the tag "LVAL" for a long value). `new_page` is the empty page to
    /// append when no page takes the row. Jackcess `findFreeRowSpace`.
    ///
    /// The candidate is the highest page of the owned map that the free map
    /// also has, or the highest owned page when there is no free map. Only it
    /// is tried:
    /// - none: a new page is appended;
    /// - it is no data page of `owner`, or its offset table is unsound: the
    ///   write is refused, never put around it;
    /// - it has `len + 2` free bytes and under 255 rows: it is the answer;
    /// - else it leaves the free map and a new page is appended.
    ///
    /// The caller reads the page again before it writes the row: an append
    /// repacks page 1.
    pub(crate) fn place_row(
        &mut self,
        owned: u32,
        free: u32,
        owner: u32,
        len: usize,
        new_page: Vec<u8>,
    ) -> Result<u32, WriteError> {
        let owned_pages = umap::decode(&mut Pages::new(&mut self.reader), owned)
            .map_err(|e| WriteError::Unsupported(format!("owned-pages map: {e}")))?
            .pages;
        let cand = if free == 0 {
            owned_pages.last().copied()
        } else {
            let free_pages = umap::decode(&mut Pages::new(&mut self.reader), free)
                .map_err(|e| WriteError::Unsupported(format!("free-space map: {e}")))?
                .pages;
            owned_pages
                .iter()
                .rev()
                .find(|p| free_pages.contains(p))
                .copied()
        };
        let maps: Vec<u32> = [owned, free].into_iter().filter(|&m| m != 0).collect();
        let Some(cand) = cand else {
            return self.alloc_page(new_page, &maps);
        };
        let page = self.reader.read_page_copy(cand)?;
        let refuse = |why: &str| {
            WriteError::Unsupported(format!(
                "candidate page {cand} for a new row: {why}; nothing is placed around it"
            ))
        };
        if page[0] != TYPE_DATA {
            return Err(refuse(&format!("it has type {:#x}", page[0])));
        }
        let owner_found = u32::from_le_bytes([page[4], page[5], page[6], page[7]]);
        if owner_found != owner {
            return Err(refuse(&format!(
                "its owner is {owner_found:#x}, not {owner:#x}"
            )));
        }
        let parsed = parse_data_page(&page);
        if !parsed.defects.is_empty() {
            return Err(refuse("its row offset table is unsound"));
        }
        if usize::from(parsed.free) >= len + 2 && parsed.slots.len() < 255 {
            return Ok(cand);
        }
        self.staged(|s| {
            if free != 0 {
                s.map_remove(free, cand)?;
            }
            s.alloc_page(new_page, &maps)
        })
    }

    /// Remove page `n` from the usage map in row `pg_row`: clear its bit, in
    /// the row of an inline map or in the type-0x05 page of a reference map.
    /// A page the map does not have stays absent. Like `map_add`, it needs an
    /// open staging scope.
    pub(crate) fn map_remove(&mut self, pg_row: u32, n: u32) -> Result<(), WriteError> {
        let (host, mut page, start, end) = self.map_row(pg_row)?;
        match page[start] {
            0 => {
                if umap::inline_set(&mut page[start..end], n, false) {
                    self.reader.write_page(host, page)?;
                }
                Ok(())
            }
            1 => {
                let (_, ptr) = umap::reference_slot(&page[start..end], n)?;
                if ptr == 0 {
                    return Ok(());
                }
                let mut map = self.reader.read_page_copy(ptr)?;
                if map[0] != 0x05 {
                    return Err(WriteError::Unsupported(format!(
                        "usage map pointer to page {ptr}, which is not a bitmap page"
                    )));
                }
                umap::map_page_clear(&mut map, n);
                self.reader.write_page(ptr, map)?;
                Ok(())
            }
            t => Err(WriteError::Unsupported(format!("a usage map of type {t}"))),
        }
    }

    /// A copy of the data page holding the map row `pg_row`, and the byte
    /// range of the row in it.
    fn map_row(&mut self, pg_row: u32) -> Result<(u32, Vec<u8>, usize, usize), WriteError> {
        let host = pg_row >> 8;
        let page = self.reader.read_page_copy(host)?;
        let (start, end) = umap::row_span(&page, (pg_row & 0xFF) as usize)?;
        Ok((host, page, start, end))
    }

    /// Mark page `n` allocated in the global map (page 1, row 0), growing the
    /// map when `n` is past its coverage. Growth repacks page 1, so a caller
    /// that holds a copy of that page or a byte range in it must read it
    /// again afterwards.
    fn clear_global(&mut self, n: u32) -> Result<(), WriteError> {
        let (host, mut page, start, end) = self.map_row(1 << 8)?;
        if page[start] == 0 && umap::inline_set(&mut page[start..end], n, false) {
            return self.reader.write_page(host, page).map_err(Into::into);
        }
        umap::grow_global(&mut page, n)?;
        self.reader.write_page(host, page)?;
        Ok(())
    }

    /// Add page `n` to the usage map in row `pg_row`, rewriting the row in
    /// place. An inline map that cannot reach `n` becomes a reference map.
    fn map_add(&mut self, pg_row: u32, n: u32) -> Result<(), WriteError> {
        let (host, mut page, start, end) = self.map_row(pg_row)?;
        match page[start] {
            0 => {
                if umap::inline_set(&mut page[start..end], n, true) {
                    self.reader.write_page(host, page)?;
                    return Ok(());
                }
                let old = umap::inline_pages(&page[start..end])?;
                umap::promote_to_reference(&mut page[start..end], &old)?;
                self.reader.write_page(host, page)?;
                for p in old.into_iter().chain([n]) {
                    self.reference_add(pg_row, p)?;
                }
                Ok(())
            }
            1 => self.reference_add(pg_row, n),
            t => Err(WriteError::Unsupported(format!("a usage map of type {t}"))),
        }
    }

    /// Add page `n` to the reference map in row `pg_row`: its bit in the
    /// bitmap page of its slot, which a first use appends (one level only:
    /// the bitmap page is in no owned map).
    fn reference_add(&mut self, pg_row: u32, n: u32) -> Result<(), WriteError> {
        let (_, page, start, end) = self.map_row(pg_row)?;
        let (slot, mut ptr) = umap::reference_slot(&page[start..end], n)?;
        if ptr == 0 {
            ptr = self.reader.append_page(umap::new_map_page())?;
            self.clear_global(ptr)?;
            // Read the row again: the global map may live on the same page.
            let (host, mut page, start, end) = self.map_row(pg_row)?;
            umap::set_pointer(&mut page[start..end], slot, ptr);
            self.reader.write_page(host, page)?;
        }
        let mut map = self.reader.read_page_copy(ptr)?;
        if map[0] != 0x05 {
            return Err(WriteError::Unsupported(format!(
                "usage map pointer to page {ptr}, which is not a bitmap page"
            )));
        }
        umap::map_page_set(&mut map, n);
        self.reader.write_page(ptr, map)?;
        Ok(())
    }
}

/// The lock file Access keeps next to a database: `.ldb` for .mdb, `.laccdb`
/// for .accdb, with the same stem. `None` for any other extension.
#[cfg(any(unix, windows))]
fn lock_path(path: &Path) -> Option<PathBuf> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let lock = match ext.as_str() {
        "mdb" => "ldb",
        "accdb" => "laccdb",
        _ => return None,
    };
    Some(path.with_extension(lock))
}

/// All the bytes of `r`, read twice: once into memory and once more to hash,
/// so a source that changes between the passes is `SourceChanged`. Neither
/// pass reads more than the 2 GiB Access allows.
#[cfg(any(unix, windows, test))]
fn snapshot(r: &mut (impl Read + Seek)) -> Result<Vec<u8>, WriteError> {
    let mut bytes = Vec::new();
    r.by_ref().take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(WriteError::Unsupported(
            "a file over 2 GiB, the most Access allows".into(),
        ));
    }
    let first = Sha256::digest(&bytes);
    r.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; 1 << 16];
    let mut limited = r.by_ref().take(MAX_BYTES + 1);
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    if total != bytes.len() as u64 || hasher.finalize() != first {
        return Err(WriteError::SourceChanged);
    }
    Ok(bytes)
}

/// The bytes of the database as `reader` now reads, overlay included, in
/// their stored form: page 0 with its header encrypted again, the others raw
/// (a plain database has no per-page cipher).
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
#[path = "tests_alloc.rs"]
mod tests_alloc;
#[cfg(test)]
#[path = "tests_edit.rs"]
mod tests_edit;
#[cfg(test)]
#[path = "tests_fixtures.rs"]
mod tests_fixtures;
#[cfg(test)]
#[path = "tests_place.rs"]
mod tests_place;
#[cfg(test)]
#[path = "tests_save.rs"]
mod tests_save;
#[cfg(all(test, any(unix, windows)))]
#[path = "tests_vm.rs"]
mod tests_vm;

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::{Path, PathBuf};

    use super::super::tests::{load, reader};
    use super::super::FindingKind;
    use super::*;
    use crate::file::FileError;
    use crate::format::JetVersion;

    const FLOOR_JET4: usize = 40;
    const FLOOR_ACE12: usize = 25;
    const FLOOR_ACE14: usize = 20;
    const PS: usize = 4096;
    /// Inside the header region the cipher covers.
    const MASKED: std::ops::Range<usize> = 0x18..0x18 + 128;

    pub(super) fn corpus(dir: &Path, out: &mut Vec<PathBuf>) {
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

    const CLEAN_JET4: &str = "V2000/testPromotionV2000.mdb";
    const CLEAN_ACE12: &str = "V2007/testV2007.accdb";
    const CLEAN_ACE14: &str = "V2010/testV2010.accdb";

    fn unsupported(r: Result<WriteSession, WriteError>, what: &str) {
        match r {
            Err(WriteError::Unsupported(m)) => assert!(m.contains(what), "{m}"),
            Err(e) => panic!("expected Unsupported({what}), got {e}"),
            Ok(_) => panic!("expected Unsupported({what}), got a session"),
        }
    }

    #[test]
    fn open_refuses_jet3() {
        unsupported(
            WriteSession::from_bytes(load("V1997/testV1997.mdb")),
            "Access 97",
        );
    }

    #[test]
    fn open_refuses_office_encryption() {
        unsupported(
            WriteSession::from_bytes(load("db2007-enc.accdb")),
            "Office encryption",
        );
    }

    #[test]
    fn open_refuses_db_key() {
        let mut bytes = load(CLEAN_JET4);
        mask_header(&mut bytes[..PS], JetVersion::Jet4);
        bytes[crate::format::db_header::DB_KEY] = 1;
        mask_header(&mut bytes[..PS], JetVersion::Jet4);
        // The explicit check answers before fsck could refuse the garbled pages.
        unsupported(WriteSession::from_bytes(bytes), "page key");
    }

    #[test]
    fn open_refuses_ace16_cohort() {
        unsupported(
            WriteSession::from_bytes(load("V2016/bigIntTestV2016.accdb")),
            "Ace16",
        );
        unsupported(
            WriteSession::from_bytes(load("V2019/extDateTestV2019.accdb")),
            "Ace17",
        );
    }

    #[test]
    fn open_rejects_unknown_version_byte() {
        let mut bytes = load(CLEAN_JET4);
        bytes[crate::format::db_header::VERSION] = 0xFF;
        assert!(matches!(
            WriteSession::from_bytes(bytes),
            Err(WriteError::File(_))
        ));
    }

    #[test]
    fn open_refuses_ref_global_map() {
        let Err(WriteError::Refused(findings)) =
            WriteSession::from_bytes(load("V2000/testRefGlobalV2000.mdb"))
        else {
            panic!("expected Refused");
        };
        assert!(findings
            .iter()
            .any(|f| f.kind == FindingKind::NotSaveEligible));
    }

    #[test]
    fn from_bytes_accepts_clean_and_leak_files() {
        for name in [CLEAN_JET4, CLEAN_ACE12, CLEAN_ACE14] {
            let s = WriteSession::from_bytes(load(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(s.source_report.save_eligible, "{name}");
        }
        // testV2003.mdb carries inherited PageLeak warnings that belong to no
        // object: the gate admits them while their pages stay untouched.
        let s = WriteSession::from_bytes(load("V2003/testV2003.mdb")).unwrap();
        assert!(s.source_report.save_eligible);
        assert!(s
            .source_report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::PageLeak && f.object.is_none()));
    }

    /// A `Read + Seek` over `inner` that lets `change` edit the bytes once the
    /// first pass has reached the end.
    struct ChangesAtEof {
        inner: Cursor<Vec<u8>>,
        change: Option<fn(&mut Vec<u8>)>,
    }

    impl Read for ChangesAtEof {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            if n == 0 {
                if let Some(change) = self.change.take() {
                    change(self.inner.get_mut());
                }
            }
            Ok(n)
        }
    }

    impl Seek for ChangesAtEof {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn snapshot_detects_change_between_passes() {
        let data: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let mut stable = ChangesAtEof {
            inner: Cursor::new(data.clone()),
            change: None,
        };
        assert!(snapshot(&mut stable).unwrap() == data);
        let edits: [fn(&mut Vec<u8>); 2] = [|d| d[0] ^= 1, |d| d.push(0)];
        for change in edits {
            let mut r = ChangesAtEof {
                inner: Cursor::new(data.clone()),
                change: Some(change),
            };
            assert!(matches!(snapshot(&mut r), Err(WriteError::SourceChanged)));
        }
    }

    #[cfg(any(unix, windows))]
    fn tmp_dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(format!("session-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn open_refuses_lock_file_ldb_and_laccdb() {
        let dir = tmp_dir("lock");
        for (fixture, file, lock) in [
            (CLEAN_JET4, "a.mdb", "a.ldb"),
            (CLEAN_ACE12, "b.accdb", "b.laccdb"),
            (CLEAN_JET4, "C.MDB", "C.ldb"),
        ] {
            let path = dir.join(file);
            std::fs::write(&path, load(fixture)).unwrap();
            let lock = dir.join(lock);
            std::fs::write(&lock, b"").unwrap();
            match WriteSession::open(&path) {
                Err(e @ WriteError::Locked(_)) => {
                    let WriteError::Locked(p) = &e else {
                        unreachable!()
                    };
                    assert_eq!(p, &lock);
                    assert!(e.to_string().contains("stale"), "{e}");
                }
                _ => panic!("{file}: expected Locked"),
            }
            std::fs::remove_file(&lock).unwrap();
            assert!(WriteSession::open(&path).is_ok(), "{file} without its lock");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn open_refuses_a_path_that_is_not_a_file() {
        let dir = tmp_dir("notfile");
        unsupported(WriteSession::open(&dir), "regular file");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn session_isolates_source_edits_after_open() {
        let dir = tmp_dir("isolate");
        let original = load(CLEAN_JET4);
        let path = dir.join("a.mdb");
        std::fs::write(&path, &original).unwrap();
        let mut s = WriteSession::open(&path).unwrap();
        let id = s.source.as_ref().unwrap();
        assert_eq!(id.canonical, std::fs::canonicalize(&path).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::metadata(&path).unwrap();
            assert_eq!(id.dev_ino, (m.dev(), m.ino()));
        }
        std::fs::write(&path, vec![0xAB; original.len()]).unwrap();
        assert!(serialize(&mut s.reader).unwrap() == original);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn source_hash_unchanged_by_session() {
        let dir = tmp_dir("hash");
        let path = dir.join("a.accdb");
        std::fs::write(&path, load(CLEAN_ACE12)).unwrap();
        let before = (
            Sha256::digest(std::fs::read(&path).unwrap()),
            std::fs::metadata(&path).unwrap().modified().unwrap(),
        );
        let mut s = WriteSession::open(&path).unwrap();
        let mut p = s.reader.read_page_copy(5).unwrap();
        p[10] ^= 0xFF;
        s.reader.begin();
        s.reader.write_page(5, p).unwrap();
        s.reader.commit();
        assert!(serialize(&mut s.reader).unwrap() != std::fs::read(&path).unwrap());
        let after = (
            Sha256::digest(std::fs::read(&path).unwrap()),
            std::fs::metadata(&path).unwrap().modified().unwrap(),
        );
        assert!(before == after);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
