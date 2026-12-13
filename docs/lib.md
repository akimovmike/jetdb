A pure Rust library for reading Microsoft Access database files (.mdb / .accdb).
No ODBC drivers or C libraries required — read Access databases directly on macOS, Linux,
or any platform Rust supports. Covers Access 97 (Jet3) through Access 2019 (ACE17).

# Quick Start

```toml
[dependencies]
jetdb = "0.4"
```

```rust,no_run
use jetdb::{PageReader, read_catalog};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let catalog = read_catalog(&mut reader)?;
    for entry in &catalog {
        println!("{}", entry.name);
    }
    Ok(())
}
```

# Data Flow

The jetdb API mirrors the page-based internal structure of Access databases.
To read data, call functions in the following order:

```text
PageReader::open → read_catalog → read_table_def → read_table_rows → Value
```

1. [`PageReader::open`] opens the database file. It automatically detects the engine version from the file header and prepares RC4 decryption if needed. For password-protected .accdb files, use [`PageReader::open_with_password`] instead.
2. [`read_catalog`] reads the system catalog (MSysObjects) and returns a list of database objects as a vector of [`CatalogEntry`].
3. [`read_table_def`] parses the table definition page (TDEF) and returns a [`TableDef`] containing column and index information.
4. [`read_table_rows`] scans the data pages and returns each row's values as [`Value`] enums.

# Reading Table Data

This is the most common use case. Here is a complete example from opening a file to retrieving row data:

```rust,no_run
use jetdb::{PageReader, read_catalog, read_table_def, read_table_rows, Value};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;

    // Find a table in the catalog
    let catalog = read_catalog(&mut reader)?;
    let entry = catalog.iter()
        .find(|e| e.name == "Customers")
        .expect("table not found");

    // Read the table definition
    let table_def = read_table_def(&mut reader, &entry.name, entry.table_page)?;

    // Print column names
    for col in &table_def.columns {
        print!("{}\t", col.name);
    }
    println!();

    // Read row data
    let result = read_table_rows(&mut reader, &table_def)?;
    for row in &result.rows {
        for value in row {
            match value {
                Value::Text(s) => print!("{s}\t"),
                Value::Long(n) => print!("{n}\t"),
                Value::Double(f) => print!("{f}\t"),
                Value::Null => print!("(null)\t"),
                other => print!("{other:?}\t"),
            }
        }
        println!();
    }

    Ok(())
}
```

The `skipped_rows` field of [`ReadResult`] indicates how many rows were skipped due to read errors.
Call `warn_skipped(table)` to emit a `log::warn!` message when any rows were skipped. Internal metadata readers (catalog, queries, relationships, properties, VBA) call this automatically.

# The Value Type

The [`Value`] enum maps to Access data types:

| Value Variant | Access Type | Notes |
|--------------|-------------|-------|
| `Null` | (NULL for any type) | |
| `Bool(bool)` | Yes/No | |
| `Byte(u8)` | Byte | |
| `Int(i16)` | Integer | |
| `Long(i32)` | Long Integer | |
| `BigInt(i64)` | Large Number | ACE16+ |
| `Float(f32)` | Single | |
| `Double(f64)` | Double | |
| `Text(String)` | Text / Memo | Memo for long text |
| `Binary(Vec<u8>)` | Binary / OLE Object | |
| `Money(String)` | Currency | Fixed-point string (4 decimal places) |
| `Numeric(String)` | Decimal | Variable-scale string |
| `Timestamp(f64)` | Date/Time | Days since 1899-12-30 |
| `Guid(String)` | Replication ID | `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` format |
| `DateTimeExtended(String)` | Date/Time Extended | `YYYY-MM-DD hh:mm:ss.fffffff` string |

`Money`, `Numeric` and `DateTimeExtended` are returned as strings to preserve precision.
`Timestamp` is the raw OLE Date value (a floating-point day count from 1899-12-30).
`DateTimeExtended` is `YYYY-MM-DD hh:mm:ss.fffffff`, with the fraction of a second in units of 100 nanoseconds; it is `YYYY-MM-DD hh:mm:ss` when the fraction is zero, and `YYYY-MM-DD` when the time is zero as well.

# Other Features

## Listing Table Names

Use [`table_names`] when you only need the names of user-created tables.
System tables and hidden tables are automatically excluded.

```rust,no_run
use jetdb::{PageReader, table_names};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let names = table_names(&mut reader)?;
    for name in &names {
        println!("{name}");
    }
    Ok(())
}
```

## Schema Information

[`TableDef`] contains column definitions ([`ColumnDef`]) and index definitions ([`IndexDef`]).

```rust,no_run
use jetdb::{PageReader, read_catalog, read_table_def};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let catalog = read_catalog(&mut reader)?;
    let entry = catalog.iter().find(|e| e.name == "Customers").unwrap();
    let table_def = read_table_def(&mut reader, &entry.name, entry.table_page)?;

    for col in &table_def.columns {
        println!("{}: {:?}", col.name, col.col_type);
    }
    for idx in &table_def.indexes {
        println!("INDEX {}: {:?}", idx.name, idx.columns);
    }
    Ok(())
}
```

## Saved Query SQL Recovery

Use [`read_queries`] to read saved query definitions and [`query_to_sql`] to reconstruct the SQL.

```rust,no_run
use jetdb::{PageReader, read_queries, query_to_sql};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let queries = read_queries(&mut reader)?;
    for qdef in &queries {
        println!("-- {} ({:?})", qdef.name, qdef.query_type);
        println!("{}", query_to_sql(qdef));
    }
    Ok(())
}
```

## Relationships

Use [`read_relationships`] to retrieve foreign key definitions between tables.

```rust,no_run
use jetdb::{PageReader, read_relationships};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let rels = read_relationships(&mut reader)?;
    for rel in &rels {
        println!("{}: {} -> {}", rel.name, rel.from_table, rel.to_table);
    }
    Ok(())
}
```

## Rows One at a Time

[`TableRows`] reads the rows of a table one at a time, so only the row being used is in memory; [`read_table_rows`] reads them all with it. The [`PageReader`] is passed to each call, so between rows the same reader can read other things, such as the values of a complex column. [`TableRows::with_columns`] reads only the columns asked for, without reading the long values of the others. [`TableRows::position`] gives where to continue, [`TableRows::starting_at`] starts again there, and [`read_row_at`] reads the row at one position.

```rust,no_run
use jetdb::{
    calculated_column_types_in, find_table, read_catalog, read_table_def, PageReader, TableRows,
};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let catalog = read_catalog(&mut reader)?;
    let entry = find_table(&catalog, "Orders")?;
    let table = read_table_def(&mut reader, &entry.name, entry.table_page)?;
    let calculated = calculated_column_types_in(&catalog, &table);
    let mut rows = TableRows::new(&table, &calculated);
    while let Some(row) = rows.next_row(&mut reader)? {
        println!("{:?}", row.values);
    }
    rows.warn_skipped(&table.name);
    Ok(())
}
```

## Complex Columns

A complex column (multiple values, attachments, or the version history of an append-only Long Text column, in Access 2007 and later) holds a number in each row, which [`read_table_rows`] returns as `Value::Long`. [`read_complex_column`] reads, of such a column, only where the values of each number are, and [`ComplexColumn::values`] reads the values of one number, so the values of the rows not asked for are never read. Attachments come with the content of each file, decompressed.

```rust,no_run
use jetdb::{
    calculated_column_types_in, find_table, read_catalog, read_complex_column, read_table_def,
    ComplexValues, PageReader, TableRows, Value,
};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.accdb")?;
    let catalog = read_catalog(&mut reader)?;
    let entry = find_table(&catalog, "Products")?;
    let table = read_table_def(&mut reader, &entry.name, entry.table_page)?;
    let i = table.columns.iter().position(|c| c.name == "Tags").expect("column not found");
    let Some(tags) = read_complex_column(&mut reader, &catalog, &table, &table.columns[i])? else {
        return Ok(());
    };
    let calculated = calculated_column_types_in(&catalog, &table);
    let mut rows = TableRows::new(&table, &calculated);
    while let Some(row) = rows.next_row(&mut reader)? {
        if let Value::Long(n) = row.values[i] {
            if let ComplexValues::MultiValue(values) = tags.values(&mut reader, n)? {
                println!("{values:?}");
            }
        }
    }
    Ok(())
}
```

## CSV

[`write_csv`] writes a table as CSV, as `jetdb export` writes it, one row at a time. [`CsvOptions`] holds the options of `jetdb export`. An attachment field gives the file names, or, with a function given for `attachments`, what that function returns for each file it is given.

```rust,no_run
use jetdb::{find_table, read_catalog, read_table_def, write_csv, CsvOptions, PageReader};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let catalog = read_catalog(&mut reader)?;
    let entry = find_table(&catalog, "Orders")?;
    let table = read_table_def(&mut reader, &entry.name, entry.table_page)?;
    let mut options = CsvOptions::default();
    options.delimiter = '\t';
    let mut out = std::io::stdout().lock();
    write_csv(&mut reader, &catalog, &table, &options, &mut out, None)?;
    Ok(())
}
```

## VBA Source Code

Use [`read_vba_project`] to extract VBA module source code.
For databases without VBA, an empty [`VbaProject`] is returned.

```rust,no_run
use jetdb::{PageReader, read_vba_project};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let project = read_vba_project(&mut reader)?;
    for module in &project.modules {
        println!("--- {} ({:?}) ---", module.name, module.module_type);
        println!("{}", module.source);
    }
    Ok(())
}
```

## Forms and Reports

Use [`list_forms`] to list the forms and reports, and [`read_form_properties_of_type`] to read the design of one: the properties of the form or report itself, and those of each section and control.
A property is named by [`BlobProperty::display_name`], which gives `0xXXXX` for a property whose name is not known, and its value ([`BlobValue`]) prints as text.

```rust,no_run
use jetdb::{PageReader, control_type_label, list_forms, read_form_properties_of_type};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.accdb")?;
    for entry in list_forms(&mut reader)? {
        let form = read_form_properties_of_type(&mut reader, &entry.name, entry.object_type)?;
        println!("{:?} {}", form.object_type, form.form_name);
        for p in &form.properties {
            println!("  {} = {}", p.display_name(), p.value);
        }
        for control in &form.controls {
            println!("  {} ({})", control.name, control_type_label(control.type_code));
        }
    }
    Ok(())
}
```

[`read_form_type_info`] reads the names and types of the controls from the TypeInfo stream, and [`read_form_stream`] the raw bytes of a stream ([`StreamKind`]).

## Macros

Macros of three kinds are read as [`MacroDef`]: named macros with [`list_macros`] and [`read_macro`], the macros embedded in the events of a form or report with [`read_embedded_macros`], and the data macros of a table with [`read_data_macros`].
A [`MacroDef`] holds the statements of the macro ([`MacroStatement`]), the XML it was read from, and the macro grid of a named or embedded macro.

```rust,no_run
use jetdb::{MacroStatement, PageReader, list_macros, read_macro};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.accdb")?;
    for entry in list_macros(&mut reader)? {
        let def = read_macro(&mut reader, &entry.name)?;
        println!("{}", entry.name);
        for statement in &def.statements {
            if let MacroStatement::Action { name, .. } = statement {
                println!("  {name}");
            }
        }
    }
    Ok(())
}
```

[`data_macros_to_text`] and [`embedded_macro_to_text`] give the text `Application.SaveAsText` writes for data macros and an embedded macro.

## Object Properties

Use [`read_object_properties`] to read the properties of an object, such as the description or the format of a table and its columns. They come in groups ([`PropertyMap`]): one for the object itself, one for each column, and groups of additional properties ([`PropMapType::Additional`]).

```rust,no_run
use jetdb::{PageReader, read_object_properties};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let props = read_object_properties(&mut reader, "Customers")?;
    for map in &props.maps {
        println!("{:?} {}", map.map_type, map.name);
        for p in &map.properties {
            println!("  {} = {:?}", p.name, p.value);
        }
    }
    Ok(())
}
```

## DDL Generation

The [`ddl`] module generates DDL for SQLite, PostgreSQL, MySQL, or Access SQL from table definitions.

```rust,no_run
use jetdb::{PageReader, read_catalog, read_table_def, read_relationships};
use jetdb::ddl::{generate_ddl, Sqlite};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open("database.mdb")?;
    let catalog = read_catalog(&mut reader)?;

    let mut tables = Vec::new();
    for entry in &catalog {
        if entry.object_type == jetdb::ObjectType::Table
            && !entry.name.starts_with("MSys")
        {
            tables.push(read_table_def(&mut reader, &entry.name, entry.table_page)?);
        }
    }
    let rels = read_relationships(&mut reader)?;
    let sql = generate_ddl(&Sqlite, &tables, &rels, true, true);
    println!("{sql}");
    Ok(())
}
```

Available dialects: [`ddl::Sqlite`], [`ddl::Postgres`], [`ddl::Mysql`], [`ddl::Access`].

## Writing Rows (feature `write`)

With the `write` feature (`jetdb = { version = "...", features = ["write"] }`), `jetdb::write::WriteSession` edits a copy of a Jet4, ACE12 or ACE14 database in memory and saves it to a new file. The input file is never modified. `save` and `save_to` run the strict checker `jetdb::write::fsck` on the bytes they are about to write, and refuse with `WriteError::Refused` when the edit left a problem the input did not have.

- `insert`, `delete` and updates of key columns: tables whose every index is keyed by Byte, Integer, Long, Currency, Single, Double, Date/Time, Yes/No, GUID or Text columns, that are in no enforced relationship and have no foreign-key index. A Text key column must use the sort order General (the default of Access 2010 and later) or General - Legacy; other sort orders and Memo, Decimal and Binary keys are still refused. The indexes are rebuilt on save. System tables (the SYSTEM flag, or a name starting with `MSys`) refuse all three; an update of their non-key columns is allowed.
- jetdb builds Text keys as Access does, and two values with the same key are duplicates: most letters compare without case, and trailing spaces are ignored. A value whose key jetdb cannot yet build exactly as Access does is refused with `WriteError::Unsupported` naming the index and the column: a character not checked against Access (for example the repeat marks `々` and `ー`), a General - Legacy value where a letter such as `ß`, `Æ` or `Œ` is followed later by an accented letter or a punctuation mark such as a hyphen or an apostrophe (`Straße-Nord`, `Straße é`; `Straße` alone is accepted), a General value with more than 63 CJK ideographs before a hyphen or an apostrophe, and a General - Legacy value whose key is longer than 510 bytes; so is every key edit of a table that already holds such a value. General keys longer than 510 bytes are cut as Access cuts them.
- `update` of columns that are in no index: any table. A row that grows past its place moves; its `RowId` stays the same, so the index entries still find it.
- Long AutoNumber: leave the column out of an insert and the next number (the counter + 1) is assigned. GUID and defaulted AutoNumbers, and an explicit value for an AutoNumber column, are refused. A Random AutoNumber cannot be told apart in the file; an insert is refused when the column holds a value above the counter.
- `WriteError::KeyViolation` (nothing is staged): a duplicate key in a unique index or a primary key, or a NULL in a primary-key or required-index column. As in Access, keys with a NULL column may repeat in a unique index.
- `rows` lists the live rows with their `RowId`, edits made so far included. `parse_value` reads a value from the text `jetdb export` prints, and `value_text` gives that text.
- Refused with `WriteError::Unsupported`, before anything changes: linked tables, data macros, validation rules, tables with an index keyed by another type or sort order, an enforced relationship or a foreign-key index, the AutoNumbers above, calculated, complex, append-only, replication and hyperlink columns, a required or defaulted column left out of an insert, and values that do not fit their column. A failed call leaves the session as it was.
- A table on which the input already has a checker finding that is not about one index (a row count that does not match its rows, a page it owns that nothing uses) is refused for every operation. An edit can also be refused at save time, with `WriteError::Refused`, when it rewrites a usage-map page shared with another table that has such a finding; `save_to(&mut std::io::sink())` runs every check without writing. `open` refuses encrypted and Jet3 (Access 97) files.

```rust,no_run
# #[cfg(all(feature = "write", any(unix, windows)))]
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use jetdb::write::WriteSession;
use jetdb::Value;

let mut session = WriteSession::open("input.accdb")?;
session.insert("Notes", &[("n", Value::Long(5)), ("s", Value::Text("hi".into()))])?;
let ids: Vec<_> = session
    .rows("Customers")?
    .into_iter()
    .filter(|(_, values)| values[0] == Value::Long(7))
    .map(|(id, _)| id)
    .collect();
session.update("Customers", &ids, &[("note", Value::Text("called".into()))])?;
session.save("output.accdb", false)?;
# Ok(())
# }
# #[cfg(not(all(feature = "write", any(unix, windows))))]
# fn main() {}
```

Old long values (Memo, OLE) a row no longer uses stay in the file until Access compacts it.

### Creating Tables and Indexes

`WriteSession::create_table` and `WriteSession::create_index` add a table, or an index to an existing table, in the shape Access writes for DAO `CREATE TABLE` and `CREATE INDEX`: the definition, the index pages, the catalog row and its access entries. Like every edit they change the copy in memory; `save` checks and writes it.

```rust,no_run
# #[cfg(all(feature = "write", any(unix, windows)))]
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use jetdb::write::{ColumnSpec, IndexSpec, NewType, Order, TableSpec, WriteSession};

let col = |name: &str, ty| ColumnSpec { name: name.into(), ty };
let index = |name: &str, cols: &[(&str, Order)], primary: bool| IndexSpec {
    name: name.into(),
    cols: cols.iter().map(|(c, o)| (c.to_string(), *o)).collect(),
    primary,
    unique: false,
    ignore_nulls: false,
    required: false,
};

let mut session = WriteSession::open("input.accdb")?;
session.create_table(&TableSpec {
    name: "Orders".into(),
    columns: vec![
        col("id", NewType::AutoLong),
        col("customer", NewType::Text(50)),
        col("placed", NewType::DateTime),
    ],
    indexes: vec![index("pk_id", &[("id", Order::Asc)], true)],
    created: 46369.5, // an Access date (days since 1899-12-30): the library reads no clock
})?;
// An index on a table that is already there (a duplicate in a unique index is a `KeyViolation`).
session.create_index("Orders", &index("ix_placed", &[("placed", Order::Desc)], false))?;
session.insert("Orders", &[("customer", jetdb::Value::Text("Ada".into()))])?;
session.save("output.accdb", false)?;
# Ok(())
# }
# #[cfg(not(all(feature = "write", any(unix, windows))))]
# fn main() {}
```

- A table has 1 to 255 columns of the types of `NewType` (Yes/No, Byte, Integer, Long, Long AutoNumber, Single, Double, Currency, Date/Time, GUID, Text of 1 to 255 characters, Memo, OLE) and at most 32 indexes. An index has 1 to 10 columns, each ascending or descending, and the flags `primary`, `unique`, `ignore_nulls` and `required` in the combinations Access writes. Memo and OLE columns cannot be indexed.
- `created` is the creation time as an Access date, supplied by the caller. The table gets it as both its creation and its update time; `create_index` leaves the update time alone.
- Refused with `WriteError::Unsupported`, before anything changes: a Japanese (1041) or any other non-1033 catalog sort order, a database whose `MSysObjects` or `MSysACEs` carries findings from the input, a database that does not follow the rules the new rows are derived from, a file of a version, sort order and size that the VM checks did not cover, names Access does not accept (a column or index name must be 1 to 64 printable ASCII characters without ``. ! ` [ ] \`` and without a space at either end; a table name may not start with `MSys`, `USys` or `~`), a name already used by a table or query, a definition that does not fit one 4096-byte page, Decimal, Binary, fixed-length Text, Hyperlink, complex and calculated columns, and a table or index tree that would span page 512. Dropping and altering tables and indexes are not supported.
- A new table carries no column properties. Without an `AllowZeroLength` property, `insert` refuses `""` in its Text columns, as on any table made by DAO `CREATE TABLE`. `insert` also refuses a table whose columns are all Yes/No.

## Password-Protected Databases

Use [`PageReader::open_with_password`] to open password-protected .accdb files, encrypted with Agile Encryption, RC4 CryptoAPI, or Standard or NonStandard AES.

```rust,no_run
use jetdb::{PageReader, table_names};

fn main() -> Result<(), jetdb::FileError> {
    let mut reader = PageReader::open_with_password("protected.accdb", Some("secret"))?;
    let names = table_names(&mut reader)?;
    for name in &names {
        println!("{name}");
    }
    Ok(())
}
```

For non-encrypted files, `open_with_password` works the same as `open` (the password is ignored).

## Opening from Memory (WebAssembly)

[`PageReader::open_reader`] opens a database from an in-memory source such as a `std::io::Cursor<Vec<u8>>` instead of a file path. This is how the library is used on WebAssembly, including the browser target `wasm32-unknown-unknown`, which has no filesystem. Password-protected files use [`PageReader::open_reader_with_password`].

```rust,no_run
use std::io::Cursor;
use jetdb::{PageReader, table_names};

fn list_tables(bytes: Vec<u8>) -> Result<Vec<String>, jetdb::FileError> {
    let mut reader = PageReader::open_reader(Cursor::new(bytes))?;
    table_names(&mut reader)
}
```

The source must satisfy [`file::DataSource`] (`Read + Seek + Send + Sync + UnwindSafe + RefUnwindSafe`), so a reader holding an `Rc` or a `RefCell` is not accepted.

# Error Handling

Functions that can fail return `Result<T,` [`FileError`]`>`.
[`FileError`] is an enum with variants for I/O errors, format errors, and missing objects,
and can be propagated with the `?` operator.

The other functions return other types:

- Functions that work on values already read return the result itself, such as [`query_to_sql`], [`ddl::generate_ddl`], [`data_macros_to_text`], [`control_type_label`] and [`timestamp::format_timestamp`]. [`embedded_macro_to_text`] returns an `Option`, `None` for a macro that is not embedded, has no grid, or has no event name.
- Functions that look up a number return an `Option`, `None` for a number jetdb does not know, such as [`control_type_name`] and [`macro_action()`].
- [`calculated_column_types`] and [`calculated_column_types_in`] return a map without an error: the map is empty when the properties of the table cannot be read.
- [`encoding::decode_text`], [`encoding::decode_utf16le`] and [`JetVersion::from_byte`] return `Result<T,` [`FormatError`]`>`, which `?` converts into [`FileError`].

# Supported Versions

| Engine | Access Version | File Format |
|--------|---------------|-------------|
| Jet3 | Access 97 | .mdb |
| Jet4 | Access 2000/2003 | .mdb |
| ACE12 | Access 2007 | .accdb |
| ACE14 | Access 2010 | .accdb |
| ACE15 | Access 2013 | .accdb |
| ACE16 | Access 2016 | .accdb |
| ACE17 | Access 2019 | .accdb |

ACE15 is the name of the version byte 0x04, after Access 2013. Access 2013 writes the format of Access 2010 (ACE14), and no file with the byte 0x04 is known; jetdb reads such a file as ACE15.

A Jet3 (Access 97) file stores text in the code page of the database, such as 1252 for Western European languages or 932 for Japanese. jetdb reads it in the code page in the header of the file ([`PageReader::text_encoding`]), and as Latin-1 when it does not know the code page.

# Limitations

- Read-only without the `write` feature; with it, inserts, deletes and key updates on tables whose indexes are all keyed by numeric, date, Yes/No, GUID or Text columns (General and General - Legacy sort orders), updates of columns in no index, and creating tables and indexes (see [Writing Rows](#writing-rows-feature-write))
- No index-based lookups (full table scan only)
- Password-protected .accdb files require [`PageReader::open_with_password`] (Agile Encryption, RC4 CryptoAPI, Standard/NonStandard AES)
