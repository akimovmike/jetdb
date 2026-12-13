//! Strict, read-only consistency checker for Jet4/ACE files (phase PC-1:
//! pages, tables and rows), and the save gate that reads its reports.
//!
//! The checker walks raw page bytes itself. It never relies on the lenient
//! read path (skipped rows, long values read as `Null`), and every walk
//! tracks the pages it has visited, so a hostile file cannot make it loop.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::pages::{Pages, FLAG_STUB, FLAG_TARGET, PAGE_SIZE};
use super::rows::{self, Cell};
use super::tdef_raw::{self, RawTdef};
use super::umap::{self, UsageMap};
use crate::file::{DbHeader, FileError, PageReader, MAX_PAGES};
use crate::format::{db_header, JetVersion, ObjectType};
use crate::table::{read_table_def, TableDef};

mod indexes;
pub(in crate::write) use indexes::index_digests;

/// How serious a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// A property every real Access file has is broken.
    Error,
    /// A loose statistic or a leak: real Access files show these.
    Warning,
    /// A check could not run.
    Unchecked,
}

/// One variant per distinct check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum FindingKind {
    // The file and page 0.
    FileSizeNotPageMultiple,
    Page0Signature,
    Page0Version,
    Page0Header,
    Page0Encrypted,
    UnsupportedVersion,
    UnknownPageType,
    FileTooLarge,
    GlobalMapUnchecked,
    // The catalog and the table definitions.
    CatalogRowUndecodable,
    TdefUnparseable,
    TdefIndexMapping,
    UsageMapInvalid,
    TableRowsUnchecked,
    // Page roles.
    PageDoubleOwner,
    OwnedPageFree,
    PageTypeWrongForRole,
    FreeMapPageNotOwned,
    PageLeak,
    Type8PageNotFree,
    IndexRootNotInMap,
    // Data pages and rows.
    DataPageHeader,
    DataPageOwner,
    DataPageFreeSpace,
    RowOffsetInvalid,
    StubTargetInvalid,
    TargetWithoutStub,
    TargetMultipleStubs,
    RowDecode,
    RowCountMismatch,
    // Long values.
    LvalPageNotInMap,
    LvalCycle,
    LvalMalformed,
    LvalLength,
    LvalChainPageShared,
    // Indexes.
    IndexRootUnchecked,
    IndexLimit,
    IndexPageMalformed,
    IndexFreeSpace,
    IndexPrefixCount,
    IndexLevel,
    IndexOrder,
    IndexNodeEntry,
    IndexLeafChain,
    IndexChildPointer,
    IndexPagesMismatch,
    IndexUsageMapMissing,
    IndexRowPointer,
    IndexCardinality,
    IndexCardinalityUnchecked,
    IndexUnique,
    IndexUniqueUnchecked,
    IndexKeyMismatch,
    IndexKeyUnchecked,
    /// A rebuilt index whose scope is missing or not `checked`.
    IndexNotVerified,
    // The report itself.
    TooManyFindings,
    NotSaveEligible,
}

/// One thing the checker found.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub severity: Severity,
    pub kind: FindingKind,
    /// The table the finding belongs to, if any.
    pub object: Option<String>,
    pub page: Option<u32>,
    /// The real index (its number in the table definition) the finding is
    /// about, for a finding raised by an index check; the save gate then
    /// scopes it to that index instead of the whole table.
    pub index: Option<u16>,
    pub detail: String,
}

/// What the save gate compares to let an index finding through: where the
/// index lives, and a digest of what its entries must point at.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexScope {
    /// The root page of the index.
    pub root: u32,
    /// The table-definition chain, the pages of the usage map of the index
    /// and the bitmap pages of that map. The page that hosts the map row is
    /// not in it: a write that grows the owned-pages map rewrites the host,
    /// and the checker recomputes the findings that depend on it.
    pub pages: BTreeSet<u32>,
    /// SHA-256 over the row pointers of the table and the raw key columns of
    /// this index, in `(page, slot)` order of the header slots; `None` when a row could
    /// not be resolved or keyed.
    pub digest: Option<[u8; 32]>,
    /// The index is fully verified: its tree walked with no defect and
    /// chained at every non-root node level, every entry compared with its
    /// row's key with no mismatch, and the entry count exactly what the live
    /// rows require (or the index is verified empty). The gate demands it of
    /// every rebuilt index.
    pub checked: bool,
}

/// Counts of what the checker walked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FsckStats {
    pub pages: u32,
    pub tables: u32,
    pub data_pages: u32,
    pub live_rows: u64,
    pub stubs: u64,
    /// Real indexes in the file.
    pub indexes: u32,
    /// Indexes whose tree was walked (the root is an index page).
    pub indexes_walked: u32,
    /// Indexes whose leaf keys were compared with the rows.
    pub indexes_key_checked: u32,
    /// Indexes with checkable keys but nothing to compare, because the table
    /// has no row the index must hold (no rows, or every row skipped by an
    /// index that ignores all-null rows).
    pub indexes_verified_empty: u32,
    /// Leaf entries read, and those whose key was compared with a row.
    pub index_entries: u64,
    pub index_entries_key_checked: u64,
}

#[derive(Debug, Clone)]
pub struct FsckReport {
    pub findings: Vec<Finding>,
    pub stats: FsckStats,
    /// `false` when a file-level check could not run (for example the global
    /// map), so the gate refuses the file.
    pub save_eligible: bool,
    /// Every page each object owns or hosts.
    pub object_pages: BTreeMap<String, BTreeSet<u32>>,
    /// The gate scope of each real index, by (table name, index number).
    pub index_scopes: BTreeMap<(String, u16), IndexScope>,
}

/// A defect found while decoding a row.
pub(super) struct Defect {
    pub kind: FindingKind,
    pub detail: String,
}

/// The `(page, row, cells)` of decoded rows.
type CatalogRows = Vec<(u32, u16, Vec<Cell>)>;

const MAX_FINDINGS: usize = 10_000;
/// The catalog is the table definition on page 2.
const CATALOG_PAGE: u32 = 2;
/// Owner field of an LVAL page: the ASCII bytes "LVAL".
const LVAL_TAG: u32 = 0x4C41_564C;

/// What a page is used for, exclusively.
#[derive(Debug, Clone, PartialEq)]
enum RoleKind {
    Tdef,
    Data,
    Lval(u16),
    Index(usize),
    /// A type-0x05 page of the usage map with this serial number.
    MapPage(u32),
}

#[derive(Debug, Clone, PartialEq)]
struct Role {
    /// The tdef page of the owning table.
    table: u32,
    kind: RoleKind,
}

/// The free pages of an inline global map row `[0][start u32][bits]`.
/// Every Access file in the corpus (102 of 102 with an inline map) carries
/// set bits past its last page, because the bitmap is padded to whole bytes
/// of a larger range; those bits are dropped here and are harmless as long as
/// the page allocator of phase P1 bounds itself by the page count. A start
/// or bit number that doesn't fit a page number is an error.
pub(super) fn decode_global_map(row: &[u8], page_count: u32) -> Result<BTreeSet<u32>, String> {
    let start = u32::from_le_bytes([row[1], row[2], row[3], row[4]]);
    let mut free = BTreeSet::new();
    for (i, &byte) in row[5..].iter().enumerate() {
        for bit in 0..8u32 {
            if byte & (1 << bit) == 0 {
                continue;
            }
            let page = u32::try_from(i)
                .ok()
                .and_then(|i| i.checked_mul(8))
                .and_then(|n| n.checked_add(bit))
                .and_then(|n| n.checked_add(start))
                .ok_or_else(|| {
                    format!(
                        "global map bit {} from start {start} overflows a page number",
                        8 * i as u64 + u64::from(bit)
                    )
                })?;
            if page < page_count {
                free.insert(page);
            }
        }
    }
    Ok(free)
}

/// Check the typed cells of an MSysObjects row (`[Id, ParentId, Name, Type,
/// Flags]` column positions); a table row gives `(name, tdef page)`.
fn catalog_row(cells: &[Cell], cols: [usize; 5]) -> Result<Option<(String, u32)>, &'static str> {
    let [id, parent, name, ty, flags] = cols;
    let id_v = cells[id].int().ok_or("Id is not a Long")?;
    cells[parent].int().ok_or("ParentId is not a Long")?;
    let Cell::Text(name) = &cells[name] else {
        return Err("Name is not Text");
    };
    if name.is_empty() {
        return Err("Name is empty");
    }
    let ty = cells[ty].int().ok_or("Type is not an Integer")?;
    let ty = ObjectType::try_from(ty as i32).map_err(|_| "Type is not a known object type")?;
    cells[flags].int().ok_or("Flags is not a Long")?;
    Ok((ty == ObjectType::Table).then(|| (name.clone(), (id_v & 0x00FF_FFFF) as u32)))
}

impl RoleKind {
    fn accepts(&self, page_type: u8) -> bool {
        match self {
            Self::Tdef => page_type == 0x02,
            Self::Data | Self::Lval(_) => page_type == 0x01,
            Self::Index(_) => page_type == 0x03 || page_type == 0x04,
            Self::MapPage(_) => page_type == 0x05,
        }
    }
}

/// Everything the checker learned about one table.
struct TableInfo {
    name: String,
    page: u32,
    raw: Option<RawTdef>,
    def: Option<TableDef>,
    owned: Option<UsageMap>,
    /// The long-value pages of each memo / OLE column, by column number.
    lval_pages: BTreeMap<u16, BTreeSet<u32>>,
    /// The pages of the usage map of each real index, by index number.
    index_pages: BTreeMap<usize, BTreeSet<u32>>,
    /// The bitmap pages of the usage map of each real index, by index number
    /// (empty for an inline map).
    index_map_pages: BTreeMap<usize, BTreeSet<u32>>,
}

struct Checker<'a> {
    pc: Pages<'a>,
    types: Vec<u8>,
    findings: Vec<Finding>,
    full: bool,
    save_eligible: bool,
    /// Pages the global map marks free; `None` when it can't be read.
    free: Option<BTreeSet<u32>>,
    tables: Vec<Rc<TableInfo>>,
    roles: BTreeMap<u32, Vec<Role>>,
    /// Pages holding usage-map rows, with the tdef pages of the tables whose
    /// maps they hold (0 for the global map).
    hosts: BTreeMap<u32, BTreeSet<u32>>,
    names: BTreeMap<u32, String>,
    /// Index pages entered by the tree walks so far.
    walked: BTreeSet<u32>,
    map_serial: u32,
    object_pages: BTreeMap<String, BTreeSet<u32>>,
    index_scopes: BTreeMap<(String, u16), IndexScope>,
    stats: FsckStats,
}

/// Check the file behind `reader`. A `FileError` means the file can't be
/// checked at all; a defect inside one object is a finding.
pub fn fsck(reader: &mut PageReader) -> Result<FsckReport, FileError> {
    let open = reader.header().clone();
    let file_size = reader.file_size();
    if open.version.is_jet3() {
        return Ok(FsckReport {
            findings: vec![Finding {
                severity: Severity::Unchecked,
                kind: FindingKind::UnsupportedVersion,
                object: None,
                page: None,
                index: None,
                detail: "Jet3 files are not checked".into(),
            }],
            stats: FsckStats::default(),
            save_eligible: false,
            object_pages: BTreeMap::new(),
            index_scopes: BTreeMap::new(),
        });
    }
    if reader.page_count() > MAX_PAGES {
        return Ok(FsckReport {
            findings: vec![Finding {
                severity: Severity::Error,
                kind: FindingKind::FileTooLarge,
                object: None,
                page: None,
                index: None,
                detail: format!(
                    "the file has {} pages, Access files stop at {MAX_PAGES} (2 GiB)",
                    reader.page_count()
                ),
            }],
            stats: FsckStats::default(),
            save_eligible: false,
            object_pages: BTreeMap::new(),
            index_scopes: BTreeMap::new(),
        });
    }
    let page0 = reader.read_page_copy(0)?;
    let mut pc = Pages::new(reader);
    let count = pc.count;
    let mut types = Vec::with_capacity(count as usize);
    for p in 0..count {
        types.push(pc.page_type(p)?);
    }
    let mut ck = Checker {
        pc,
        types,
        findings: Vec::new(),
        full: false,
        save_eligible: true,
        free: None,
        tables: Vec::new(),
        roles: BTreeMap::new(),
        hosts: BTreeMap::new(),
        names: BTreeMap::new(),
        walked: BTreeSet::new(),
        map_serial: 0,
        object_pages: BTreeMap::new(),
        index_scopes: BTreeMap::new(),
        stats: FsckStats {
            pages: count,
            ..FsckStats::default()
        },
    };
    if !file_size.is_multiple_of(PAGE_SIZE as u64) {
        ck.add(
            Severity::Error,
            FindingKind::FileSizeNotPageMultiple,
            None,
            None,
            format!("file is {file_size} bytes, not a multiple of {PAGE_SIZE}"),
        );
    }
    let (page0_findings, eligible) = check_page0(&page0, &open);
    ck.save_eligible &= eligible;
    for f in page0_findings {
        ck.push(f);
    }
    ck.census();
    ck.global_map();
    ck.run_tables();
    ck.check_roles();
    ck.check_data_pages();
    ck.walk_all_rows();
    Ok(ck.finish())
}

/// Check `page0`, the bytes `read_page(0)` returns now, against `open`, the
/// header parsed when the file was opened. Gives the findings and whether
/// the file may be saved.
pub(super) fn check_page0(page0: &[u8], open: &DbHeader) -> (Vec<Finding>, bool) {
    let mut out = Vec::new();
    let mut eligible = true;
    let mut add = |severity, kind, detail: String| {
        out.push(Finding {
            severity,
            kind,
            object: None,
            page: Some(0),
            index: None,
            detail,
        });
    };
    if page0.len() != PAGE_SIZE {
        add(
            Severity::Error,
            FindingKind::Page0Header,
            format!("page 0 is {} bytes", page0.len()),
        );
        return (out, false);
    }
    let signature = &page0[db_header::SIGNATURE..db_header::SIGNATURE + 16];
    let is_jet = signature == db_header::SIGNATURE_JET;
    let is_ace = signature == db_header::SIGNATURE_ACE;
    if !is_jet && !is_ace {
        add(
            Severity::Error,
            FindingKind::Page0Signature,
            "page 0 has no Standard Jet DB or Standard ACE DB signature".into(),
        );
    }
    let version = match JetVersion::from_byte(page0[db_header::VERSION]) {
        Ok(v) if v == open.version && !v.is_jet3() => v,
        Ok(v) => {
            add(
                Severity::Error,
                FindingKind::Page0Version,
                format!(
                    "page 0 says version {}, the file was opened as {}",
                    v.short_name(),
                    open.version.short_name()
                ),
            );
            return (out, false);
        }
        Err(e) => {
            add(Severity::Error, FindingKind::Page0Version, e.to_string());
            return (out, false);
        }
    };
    if (is_ace && !version.is_accdb()) || (is_jet && version.is_accdb()) {
        add(
            Severity::Error,
            FindingKind::Page0Signature,
            format!(
                "the signature does not match version {}",
                version.short_name()
            ),
        );
    }
    let header = DbHeader::from_page0(page0, version);
    if header.format.page_size != open.format.page_size {
        add(
            Severity::Error,
            FindingKind::Page0Header,
            "page 0 gives another page size than at open".into(),
        );
    }
    if header.db_key != 0 {
        eligible = false;
        add(
            Severity::Unchecked,
            FindingKind::Page0Encrypted,
            "the file has a database key (RC4 page encryption)".into(),
        );
    }
    if version.is_accdb() {
        match crate::crypto::parse_encryption_info(page0) {
            Ok(None) => {}
            Ok(Some(_)) => {
                eligible = false;
                add(
                    Severity::Unchecked,
                    FindingKind::Page0Encrypted,
                    "the file has Office encryption".into(),
                );
            }
            Err(e) => add(Severity::Error, FindingKind::Page0Header, e.to_string()),
        }
    }
    let eligible = eligible && out.iter().all(|f| f.severity != Severity::Error);
    (out, eligible)
}

impl Checker<'_> {
    fn push(&mut self, f: Finding) {
        if self.full {
            return;
        }
        if self.findings.len() >= MAX_FINDINGS {
            self.full = true;
            self.findings.push(Finding {
                severity: Severity::Error,
                kind: FindingKind::TooManyFindings,
                object: None,
                page: None,
                index: None,
                detail: format!("more than {MAX_FINDINGS} findings, the rest are dropped"),
            });
            return;
        }
        self.findings.push(f);
    }

    fn add(
        &mut self,
        severity: Severity,
        kind: FindingKind,
        object: Option<&str>,
        page: Option<u32>,
        detail: impl Into<String>,
    ) {
        self.push(Finding {
            severity,
            kind,
            object: object.map(str::to_string),
            page,
            index: None,
            detail: detail.into(),
        });
    }

    fn finish(mut self) -> FsckReport {
        self.findings.sort();
        self.findings.dedup();
        FsckReport {
            findings: self.findings,
            stats: self.stats,
            save_eligible: self.save_eligible,
            object_pages: self.object_pages,
            index_scopes: self.index_scopes,
        }
    }

    /// The type byte of every page; unknown types can't be checked. Type
    /// 0x09 is known only with the profile seen in the corpus (byte 1 is
    /// 0x01, like a data page); anything else about it is not understood.
    fn census(&mut self) {
        for p in 1..self.types.len() {
            let t = self.types[p];
            let known = match t {
                0..=5 | 8 => true,
                9 => self
                    .pc
                    .get(p as u32)
                    .is_ok_and(|page| page.bytes[1] == 0x01),
                _ => false,
            };
            if !known {
                self.add(
                    Severity::Unchecked,
                    FindingKind::UnknownPageType,
                    None,
                    Some(p as u32),
                    format!("page type {t:#x}"),
                );
            }
        }
    }

    /// The global map is page 1 row 0; a set bit means the page is free.
    fn global_map(&mut self) {
        self.hosts.entry(1).or_default().insert(0);
        let unchecked = |ck: &mut Self, why: String| {
            ck.save_eligible = false;
            ck.add(
                Severity::Unchecked,
                FindingKind::GlobalMapUnchecked,
                None,
                Some(1),
                why,
            );
        };
        let row = match self.pc.row(1 << 8) {
            Ok(r) => r,
            Err(e) => return unchecked(self, e),
        };
        let bytes = row.bytes();
        if bytes.first() != Some(&0) || bytes.len() < 5 {
            let t = bytes.first().map_or("none".to_string(), |t| t.to_string());
            return unchecked(self, format!("global map of type {t} is not an inline map (the one reference-type sample, testRefGlobalV2000, ends in a non-page pointer)"));
        }
        match decode_global_map(bytes, self.pc.count) {
            Ok(free) => self.free = Some(free),
            Err(why) => {
                self.save_eligible = false;
                self.add(
                    Severity::Error,
                    FindingKind::UsageMapInvalid,
                    None,
                    Some(1),
                    why,
                );
            }
        }
    }

    fn name_of(&self, table: u32) -> Option<String> {
        self.names.get(&table).cloned()
    }

    fn add_role(&mut self, page: u32, table: u32, kind: RoleKind) {
        self.roles
            .entry(page)
            .or_default()
            .push(Role { table, kind });
        if let Some(name) = self.name_of(table) {
            self.object_pages.entry(name).or_default().insert(page);
        }
    }

    fn add_host(&mut self, page: u32, table: u32) {
        self.hosts.entry(page).or_default().insert(table);
        if let Some(name) = self.name_of(table) {
            self.object_pages.entry(name).or_default().insert(page);
        }
    }

    /// Decode the map in `pg_row`; a failure is an `Error` of the table.
    fn decode_map(&mut self, t: &TableInfo, what: &str, pg_row: u32) -> Option<UsageMap> {
        match umap::decode(&mut self.pc, pg_row) {
            Ok(m) => Some(m),
            Err(e) => {
                self.add(
                    Severity::Error,
                    FindingKind::UsageMapInvalid,
                    Some(&t.name),
                    Some(t.page),
                    format!("{what}: {e}"),
                );
                None
            }
        }
    }

    /// Register the pages of a decoded map: its host and, for a reference
    /// map, its bitmap pages.
    fn register_map(&mut self, table: u32, m: &UsageMap) {
        self.add_host(m.host, table);
        for &p in &m.map_pages {
            self.map_serial += 1;
            let serial = self.map_serial;
            self.add_role(p, table, RoleKind::MapPage(serial));
        }
    }

    /// Read the catalog, then every table it lists.
    fn run_tables(&mut self) {
        self.analyze_table("MSysObjects", CATALOG_PAGE);
        let catalog = Rc::clone(&self.tables[0]);
        let (rows, live) = self.walk_rows(&catalog, true);
        self.check_indexes(&catalog, live);
        let seeds = self.catalog_tables(&catalog, &rows);
        let mut seen = BTreeSet::from([CATALOG_PAGE]);
        for (name, page) in seeds {
            if seen.insert(page) {
                self.analyze_table(&name, page);
            }
        }
        self.stats.tables = self.tables.len() as u32;
    }

    /// Read every live catalog row strictly and give the `(name, tdef page)`
    /// of each table.
    fn catalog_tables(
        &mut self,
        catalog: &TableInfo,
        rows: &[(u32, u16, Vec<Cell>)],
    ) -> Vec<(String, u32)> {
        let Some(def) = &catalog.def else {
            return Vec::new();
        };
        let col = |name: &str| def.columns.iter().position(|c| c.name == name);
        let (Some(id), Some(parent), Some(name), Some(ty), Some(flags)) = (
            col("Id"),
            col("ParentId"),
            col("Name"),
            col("Type"),
            col("Flags"),
        ) else {
            self.add(
                Severity::Error,
                FindingKind::CatalogRowUndecodable,
                Some(&catalog.name),
                None,
                "MSysObjects lacks one of Id, ParentId, Name, Type, Flags",
            );
            return Vec::new();
        };
        let mut tables = Vec::new();
        for (page, row, cells) in rows {
            match catalog_row(cells, [id, parent, name, ty, flags]) {
                Ok(Some(table)) => tables.push(table),
                Ok(None) => {}
                Err(why) => self.add(
                    Severity::Error,
                    FindingKind::CatalogRowUndecodable,
                    Some(&catalog.name),
                    Some(*page),
                    format!("row {row}: {why}"),
                ),
            }
        }
        tables
    }

    /// Parse the table at `page` and register the pages it owns.
    fn analyze_table(&mut self, name: &str, page: u32) {
        self.names.entry(page).or_insert_with(|| name.to_string());
        let mut t = TableInfo {
            name: name.to_string(),
            page,
            raw: None,
            def: None,
            owned: None,
            lval_pages: BTreeMap::new(),
            index_pages: BTreeMap::new(),
            index_map_pages: BTreeMap::new(),
        };
        match tdef_raw::parse(&mut self.pc, page) {
            Ok(raw) => t.raw = Some(raw),
            Err(e) => self.add(
                Severity::Error,
                FindingKind::TdefUnparseable,
                Some(name),
                Some(page),
                e,
            ),
        }
        match read_table_def(self.pc.reader(), name, page) {
            Ok(d) => t.def = Some(d),
            Err(e) if t.raw.is_some() => self.add(
                Severity::Error,
                FindingKind::TdefUnparseable,
                Some(name),
                Some(page),
                format!("the read model rejects the table: {e}"),
            ),
            Err(_) => {}
        }
        match t.raw.clone() {
            Some(raw) => self.register_table(&mut t, raw),
            None => self.add_role(page, page, RoleKind::Tdef),
        }
        self.tables.push(Rc::new(t));
    }

    fn register_table(&mut self, t: &mut TableInfo, raw: RawTdef) {
        let table = t.page;
        for &p in &raw.chain {
            self.add_role(p, table, RoleKind::Tdef);
        }
        for problem in raw.index_problems() {
            self.add(
                Severity::Error,
                FindingKind::TdefIndexMapping,
                Some(&t.name),
                Some(table),
                problem,
            );
        }
        if raw.owned_map != 0 {
            t.owned = self.decode_map(t, "owned-pages map", raw.owned_map);
        } else {
            self.add(
                Severity::Error,
                FindingKind::UsageMapInvalid,
                Some(&t.name),
                Some(table),
                "table has no owned-pages map",
            );
        }
        if let Some(m) = t.owned.clone() {
            self.register_map(table, &m);
            for &p in &m.pages {
                self.add_role(p, table, RoleKind::Data);
            }
        }
        if raw.free_map != 0 {
            if let Some(m) = self.decode_map(t, "free-space map", raw.free_map) {
                self.register_map(table, &m);
                if let Some(owned) = &t.owned {
                    for &p in m.pages.difference(&owned.pages) {
                        self.add(
                            Severity::Error,
                            FindingKind::FreeMapPageNotOwned,
                            Some(&t.name),
                            Some(p),
                            "free-space map names a page the table does not own",
                        );
                    }
                }
            }
        }
        for l in &raw.lval {
            if l.owned != 0 {
                let what = format!("owned map of long-value column {}", l.col_num);
                if let Some(m) = self.decode_map(t, &what, l.owned) {
                    self.register_map(table, &m);
                    for &p in &m.pages {
                        self.add_role(p, table, RoleKind::Lval(l.col_num));
                    }
                    t.lval_pages.insert(l.col_num, m.pages);
                }
            }
            if l.free != 0 {
                let what = format!("free map of long-value column {}", l.col_num);
                if let Some(m) = self.decode_map(t, &what, l.free) {
                    self.register_map(table, &m);
                }
            }
        }
        for (i, idx) in raw.real_idxs.iter().enumerate() {
            if idx.usage_map == 0 {
                self.add(
                    Severity::Error,
                    FindingKind::IndexUsageMapMissing,
                    Some(&t.name),
                    Some(idx.root),
                    format!("index {i} has no usage map pointer"),
                );
                continue;
            }
            let what = format!("usage map of index {i}");
            if let Some(m) = self.decode_map(t, &what, idx.usage_map) {
                self.register_map(table, &m);
                for &p in &m.pages {
                    self.add_role(p, table, RoleKind::Index(i));
                }
                t.index_pages.insert(i, m.pages.clone());
                t.index_map_pages
                    .insert(i, m.map_pages.iter().copied().collect());
                if !m.pages.contains(&idx.root) {
                    self.add(
                        Severity::Error,
                        FindingKind::IndexRootNotInMap,
                        Some(&t.name),
                        Some(idx.root),
                        format!("root of index {i} is not in the usage map of the index"),
                    );
                }
            }
        }
    }

    /// Exclusive owners, types, and the global map against the roles.
    fn check_roles(&mut self) {
        let roles = std::mem::take(&mut self.roles);
        for (&page, rs) in &roles {
            let object = self.name_of(rs[0].table);
            if rs.len() > 1 {
                self.add(
                    Severity::Error,
                    FindingKind::PageDoubleOwner,
                    object.as_deref(),
                    Some(page),
                    format!("page has several owners: {rs:?}"),
                );
            }
            // A role page outside the file was already reported as unreadable.
            let Some(&ty) = self.types.get(page as usize) else {
                continue;
            };
            for r in rs {
                if !r.kind.accepts(ty) {
                    self.add(
                        Severity::Error,
                        FindingKind::PageTypeWrongForRole,
                        self.name_of(r.table).as_deref(),
                        Some(page),
                        format!("page of type {ty:#x} is used as {:?}", r.kind),
                    );
                }
            }
            if self.free.as_ref().is_some_and(|f| f.contains(&page)) {
                self.add(
                    Severity::Error,
                    FindingKind::OwnedPageFree,
                    object.as_deref(),
                    Some(page),
                    "page is in use but the global map marks it free",
                );
            }
        }
        for (&page, owners) in &self.hosts.clone() {
            let Some(&ty) = self.types.get(page as usize) else {
                continue;
            };
            let object = owners.iter().find_map(|&t| self.name_of(t));
            if ty != 0x01 {
                self.add(
                    Severity::Error,
                    FindingKind::PageTypeWrongForRole,
                    object.as_deref(),
                    Some(page),
                    format!("page of type {ty:#x} hosts usage-map rows"),
                );
            }
            if !roles.contains_key(&page) && self.free.as_ref().is_some_and(|f| f.contains(&page)) {
                self.add(
                    Severity::Error,
                    FindingKind::OwnedPageFree,
                    object.as_deref(),
                    Some(page),
                    "page hosts usage-map rows but the global map marks it free",
                );
            }
        }
        if let Some(free) = self.free.clone() {
            for p in 2..self.types.len() as u32 {
                if free.contains(&p) {
                    continue;
                }
                if self.types[p as usize] == 8 {
                    self.add(
                        Severity::Error,
                        FindingKind::Type8PageNotFree,
                        None,
                        Some(p),
                        "page of type 0x08 is not free in the global map",
                    );
                } else if !roles.contains_key(&p) && !self.hosts.contains_key(&p) {
                    self.report_leak(p);
                }
            }
        }
        self.roles = roles;
    }

    /// An allocated page nothing owns. The owner field of the page, when it
    /// names a table, attaches the leak to that table.
    fn report_leak(&mut self, p: u32) {
        let page = self.pc.get(p).expect("page was read by the census");
        let ty = page.page_type();
        let owner = (ty != 0 && ty != 5).then(|| {
            u32::from_le_bytes([page.bytes[4], page.bytes[5], page.bytes[6], page.bytes[7]])
        });
        let object = owner.and_then(|o| self.name_of(o));
        if let Some(name) = &object {
            self.object_pages.entry(name.clone()).or_default().insert(p);
        }
        self.add(
            Severity::Warning,
            FindingKind::PageLeak,
            object.as_deref(),
            Some(p),
            format!("allocated page of type {ty:#x} is not used by any object"),
        );
    }

    /// Header, free space, owner and offsets of every data page a table
    /// owns, or that hosts a usage-map row.
    fn check_data_pages(&mut self) {
        let mut pages: BTreeSet<u32> = self.hosts.keys().copied().collect();
        for (&p, rs) in &self.roles {
            if rs
                .iter()
                .any(|r| matches!(r.kind, RoleKind::Data | RoleKind::Lval(_)))
            {
                pages.insert(p);
            }
        }
        for p in pages {
            let Ok(page) = self.pc.get(p) else { continue };
            let Some(dp) = &page.data else { continue };
            let roles = self.roles.get(&p).cloned().unwrap_or_default();
            let owners: BTreeSet<u32> = roles
                .iter()
                .filter(|r| matches!(r.kind, RoleKind::Data | RoleKind::Lval(_)))
                .map(|r| r.table)
                .collect();
            let hosted = self.hosts.get(&p).cloned().unwrap_or_default();
            let object = owners.iter().chain(&hosted).find_map(|&t| self.name_of(t));
            let object = object.as_deref();
            if !dp.defects.is_empty() {
                let shown: Vec<_> = dp.defects.iter().take(3).cloned().collect();
                self.add(
                    Severity::Error,
                    FindingKind::RowOffsetInvalid,
                    object,
                    Some(p),
                    shown.join("; "),
                );
            }
            if page.bytes[1] != 0x01 {
                self.add(
                    Severity::Error,
                    FindingKind::DataPageHeader,
                    object,
                    Some(p),
                    format!("data page has {:#x} in byte 1", page.bytes[1]),
                );
            }
            if let Some(computed) = dp.computed_free {
                if usize::from(dp.free) != computed {
                    self.add(
                        Severity::Error,
                        FindingKind::DataPageFreeSpace,
                        object,
                        Some(p),
                        format!("stored free space {}, offsets imply {computed}", dp.free),
                    );
                }
            }
            // Data pages carry their table's tdef page; LVAL pages carry the
            // ASCII tag "LVAL" instead, whichever column they belong to.
            let expected: BTreeSet<u32> = roles
                .iter()
                .filter_map(|r| match r.kind {
                    RoleKind::Data => Some(r.table),
                    RoleKind::Lval(_) => Some(LVAL_TAG),
                    _ => None,
                })
                .collect();
            if !expected.is_empty() {
                if !expected.contains(&dp.owner) {
                    self.add(
                        Severity::Error,
                        FindingKind::DataPageOwner,
                        object,
                        Some(p),
                        format!(
                            "owner field {:#x} does not match the role of the page",
                            dp.owner
                        ),
                    );
                }
            } else if dp.owner != 0 && !hosted.contains(&dp.owner) && !(p == 1 && dp.owner == 1) {
                self.add(
                    Severity::Warning,
                    FindingKind::DataPageOwner,
                    object,
                    Some(p),
                    format!("map host page has owner field {}", dp.owner),
                );
            }
        }
    }

    fn walk_all_rows(&mut self) {
        for t in self.tables.clone().iter().skip(1) {
            let (_, live) = self.walk_rows(t, false);
            self.check_indexes(t, live);
        }
    }

    /// Walk the rows of the table with the strict slot model: stubs and
    /// their targets, then a strict decode of every live row. Gives the
    /// decoded rows when `collect` is set, and the number of live rows
    /// (`None` when the rows could not be walked).
    fn walk_rows(&mut self, t: &Rc<TableInfo>, collect: bool) -> (CatalogRows, Option<u64>) {
        let mut out = Vec::new();
        let (Some(def), Some(owned)) = (&t.def, &t.owned) else {
            self.add(
                Severity::Unchecked,
                FindingKind::TableRowsUnchecked,
                Some(&t.name),
                Some(t.page),
                "the table model or its owned map is unreadable, rows not checked",
            );
            return (out, None);
        };
        let mut stubs = Vec::new();
        let mut targets = BTreeSet::new();
        let mut live = 0u64;
        for &p in &owned.pages {
            let Ok(page) = self.pc.get(p) else { continue };
            let Some(dp) = &page.data else { continue };
            self.stats.data_pages += 1;
            for (i, slot) in dp.slots.iter().enumerate() {
                if !slot.ok {
                    continue;
                }
                let row = i as u16;
                let bytes = &page.bytes[slot.start..slot.end];
                match slot.flags {
                    0 => {
                        live += 1;
                        self.decode_row(t, def, (p, row), bytes, collect, &mut out);
                    }
                    FLAG_STUB => stubs.push((p, row, bytes.to_vec())),
                    FLAG_TARGET => {
                        targets.insert((p, row));
                    }
                    _ => {}
                }
            }
        }
        let mut hits: BTreeMap<(u32, u16), u32> = BTreeMap::new();
        for (p, row, bytes) in stubs {
            self.stats.stubs += 1;
            let Some(ptr) = bytes
                .get(..4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            else {
                self.add(
                    Severity::Error,
                    FindingKind::StubTargetInvalid,
                    Some(&t.name),
                    Some(p),
                    format!("stub row {row} is {} bytes, not a pointer", bytes.len()),
                );
                continue;
            };
            let target = (ptr >> 8, (ptr & 0xFF) as u16);
            let found = if owned.pages.contains(&target.0) {
                self.pc.row(ptr)
            } else {
                Err(format!("page {} is not a data page of the table", target.0))
            };
            match found {
                Ok(r) if r.slot.flags == FLAG_TARGET => {
                    *hits.entry(target).or_default() += 1;
                    live += 1;
                    let bytes = r.bytes().to_vec();
                    self.decode_row(t, def, target, &bytes, collect, &mut out);
                }
                Ok(r) => self.add(
                    Severity::Error,
                    FindingKind::StubTargetInvalid,
                    Some(&t.name),
                    Some(p),
                    format!(
                        "stub row {row} points at a row flagged {:#x}, not a moved row",
                        r.slot.flags
                    ),
                ),
                Err(e) => self.add(
                    Severity::Error,
                    FindingKind::StubTargetInvalid,
                    Some(&t.name),
                    Some(p),
                    format!("stub row {row}: {e}"),
                ),
            }
        }
        for &(p, row) in &targets {
            if !hits.contains_key(&(p, row)) {
                self.add(
                    Severity::Error,
                    FindingKind::TargetWithoutStub,
                    Some(&t.name),
                    Some(p),
                    format!("moved row {row} has no stub pointing at it"),
                );
            }
        }
        for (&(p, row), &n) in &hits {
            if n > 1 {
                self.add(
                    Severity::Error,
                    FindingKind::TargetMultipleStubs,
                    Some(&t.name),
                    Some(p),
                    format!("moved row {row} has {n} stubs"),
                );
            }
        }
        if let Some(raw) = &t.raw {
            if u64::from(raw.num_rows) != live {
                self.add(
                    Severity::Warning,
                    FindingKind::RowCountMismatch,
                    Some(&t.name),
                    None,
                    format!(
                        "table definition counts {} rows, found {live}",
                        raw.num_rows
                    ),
                );
            }
        }
        self.stats.live_rows += live;
        (out, Some(live))
    }

    fn decode_row(
        &mut self,
        t: &TableInfo,
        def: &TableDef,
        (page, row): (u32, u16),
        bytes: &[u8],
        collect: bool,
        out: &mut Vec<(u32, u16, Vec<Cell>)>,
    ) {
        match rows::decode(&mut self.pc, def, &t.lval_pages, bytes) {
            Ok(cells) if collect => out.push((page, row, cells)),
            Ok(_) => {}
            // A shared chain page reads fine today; it is data-loss exposure
            // (Access frees the page whole when it deletes the chain), so it
            // is a Warning: the gate refuses a new one and a save touching
            // the table, and lets a save elsewhere inherit it.
            Err(d) => self.add(
                if d.kind == FindingKind::LvalChainPageShared {
                    Severity::Warning
                } else {
                    Severity::Error
                },
                d.kind,
                Some(&t.name),
                Some(page),
                format!("row {row}: {}", d.detail),
            ),
        }
    }
}

/// Save gate: `Ok` only if `output` is save-eligible, has no `Error`, and
/// every `Warning` or `Unchecked` in it is inherited. A finding is inherited
/// when the same one (severity, kind, object, page, index, detail) is in
/// `source` and it passes one of three rules:
///
/// - It is about a real index (`index` is `Some(i)`), and the `Severity` is
///   not `Error`, and `index_scopes[(object, i)]` is in both reports with the
///   same root and the same pages, none of them in `touched`, and the same
///   digest, which is not `None`. A write to a data page leaves the finding
///   alone while the row pointers and the key columns of that index are
///   what they were; any other change refuses it.
/// - It belongs to an object but to no index, and none of the pages of that
///   object, in either report, is in `touched`.
/// - It belongs to no object, and it is a `Warning` of kind `PageLeak` that
///   names a page outside `touched`. The page is a leak, so no object or map
///   references it and a save that never writes it cannot change the finding;
///   any write to it, even a byte-identical one, refuses.
///
/// Any other finding without an object (a future kind, an `Error`, an
/// `Unchecked`, a leak with no page) never passes.
///
/// `rebuilt` holds the `(table, index)` of every index the save rebuilt. No
/// finding about one passes, inherited or not, and each needs an
/// `index_scopes` entry that is `checked`; otherwise the gate adds an
/// `IndexNotVerified` error naming it.
pub(crate) fn gate(
    output: &FsckReport,
    source: &FsckReport,
    touched: &BTreeSet<u32>,
    rebuilt: &BTreeSet<(String, u16)>,
) -> Result<(), Vec<Finding>> {
    let inherited: BTreeSet<&Finding> = source.findings.iter().collect();
    let object_touched = |object: &str| {
        [output, source].iter().any(|r| {
            r.object_pages
                .get(object)
                .is_some_and(|pages| !pages.is_disjoint(touched))
        })
    };
    let index_unchanged = |object: &str, i: u16| {
        let key = (object.to_string(), i);
        let (Some(out), Some(src)) = (output.index_scopes.get(&key), source.index_scopes.get(&key))
        else {
            return false;
        };
        out.root == src.root
            && out.pages == src.pages
            && out.pages.is_disjoint(touched)
            && out.digest == src.digest
            && src.digest.is_some()
    };
    let mut refused = Vec::new();
    if !output.save_eligible {
        refused.push(Finding {
            severity: Severity::Error,
            kind: FindingKind::NotSaveEligible,
            object: None,
            page: None,
            index: None,
            detail: "the output report is not save-eligible".into(),
        });
    }
    for f in &output.findings {
        let passes = inherited.contains(f)
            && match (f.object.as_deref(), f.index) {
                (Some(o), Some(i)) => {
                    f.severity != Severity::Error
                        && !rebuilt.contains(&(o.to_string(), i))
                        && index_unchanged(o, i)
                }
                (Some(o), None) => f.severity != Severity::Error && !object_touched(o),
                (None, _) => {
                    f.severity == Severity::Warning
                        && f.kind == FindingKind::PageLeak
                        && f.page.is_some_and(|p| !touched.contains(&p))
                }
            };
        if !passes {
            refused.push(f.clone());
        }
    }
    for k in rebuilt {
        let why = match output.index_scopes.get(k) {
            None => "the output has no scope for it",
            Some(scope) if !scope.checked => {
                "its tree was not fully verified against the rows (walk, chain, keys or count)"
            }
            Some(_) => continue,
        };
        refused.push(Finding {
            severity: Severity::Error,
            kind: FindingKind::IndexNotVerified,
            object: Some(k.0.clone()),
            page: None,
            index: Some(k.1),
            detail: format!("index {} was rebuilt but is not verified: {why}", k.1),
        });
    }
    if refused.is_empty() {
        Ok(())
    } else {
        Err(refused)
    }
}
