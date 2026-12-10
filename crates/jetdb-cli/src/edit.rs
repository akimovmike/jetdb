use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, CommandFactory, Subcommand};
use jetdb::format::ObjectType;
use jetdb::write::{parse_value, value_text, RowId, WriteError, WriteSession};
use jetdb::{ColumnDef, Value};

use crate::CliError;

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

#[derive(Args)]
pub struct EditArgs {
    /// Database file path (.mdb / .accdb); never modified
    pub file: PathBuf,

    /// Write the edited database to this new file (required unless --dry-run)
    #[arg(short = 'o', long = "output", value_name = "OUT")]
    pub output: Option<PathBuf>,

    /// Replace OUT when it exists (never the input file itself)
    #[arg(long = "force")]
    pub force: bool,

    /// Text that means NULL, in --set and --where (default: "")
    #[arg(long = "null", value_name = "STR", default_value = "")]
    pub null_string: String,

    #[command(subcommand)]
    pub command: EditCommands,
}

#[derive(Subcommand)]
pub enum EditCommands {
    /// Add one row
    Insert(InsertArgs),
    /// Set columns of the rows that match every --where
    Update(UpdateArgs),
    /// Delete the rows that match every --where
    Delete(DeleteArgs),
}

#[derive(Args)]
pub struct InsertArgs {
    /// Table name (exact, case-sensitive)
    #[arg(short = 't', long = "table")]
    pub table: String,

    /// COL=VAL to store, split at the first `=`; repeat for more columns
    #[arg(long = "set", value_name = "COL=VAL", value_parser = parse_pair, num_args = 1..)]
    pub set: Vec<(String, String)>,

    /// Run the operation and the save checks, write nothing
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

#[derive(Args)]
pub struct UpdateArgs {
    /// Table name (exact, case-sensitive)
    #[arg(short = 't', long = "table")]
    pub table: String,

    /// COL=VAL a row must have, as `jetdb export` prints it; several are ANDed
    #[arg(long = "where", value_name = "COL=VAL", value_parser = parse_pair, num_args = 1..)]
    pub where_: Vec<(String, String)>,

    /// COL=VAL to store, split at the first `=`; repeat for more columns
    #[arg(long = "set", value_name = "COL=VAL", value_parser = parse_pair, num_args = 1..)]
    pub set: Vec<(String, String)>,

    /// How many rows must match
    #[arg(long = "expect", value_name = "N", default_value_t = 1,
          value_parser = clap::value_parser!(u64).range(1..))]
    pub expect: u64,

    /// Run the operation and the save checks, write nothing
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

#[derive(Args)]
pub struct DeleteArgs {
    /// Table name (exact, case-sensitive)
    #[arg(short = 't', long = "table")]
    pub table: String,

    /// COL=VAL a row must have, as `jetdb export` prints it; several are ANDed
    #[arg(long = "where", value_name = "COL=VAL", value_parser = parse_pair, num_args = 1..)]
    pub where_: Vec<(String, String)>,

    /// How many rows must match
    #[arg(long = "expect", value_name = "N", default_value_t = 1,
          value_parser = clap::value_parser!(u64).range(1..))]
    pub expect: u64,

    /// Run the operation and the save checks, write nothing
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

/// Split `COL=VAL` at the first `=`.
fn parse_pair(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(col, val)| (col.to_string(), val.to_string()))
        .ok_or_else(|| format!("expected COL=VAL, got '{s}'"))
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn cmd_edit(args: EditArgs, password: Option<&str>) -> ExitCode {
    let dry_run = match &args.command {
        EditCommands::Insert(a) => a.dry_run,
        EditCommands::Update(a) => a.dry_run,
        EditCommands::Delete(a) => a.dry_run,
    };
    if args.output.is_none() && !dry_run {
        crate::Cli::command()
            .error(
                clap::error::ErrorKind::MissingRequiredArgument,
                "the following required argument was not provided: --output <OUT> \
                 (unless --dry-run)",
            )
            .exit();
    }
    // The session opens only unencrypted files, so a password has no use here.
    let _ = password;
    crate::exit_code(run_edit(&args, dry_run))
}

/// What a finished operation reports.
struct Done {
    verb: &'static str,
    would: &'static str,
    rows: usize,
}

fn run_edit(args: &EditArgs, dry_run: bool) -> Result<(), CliError> {
    let mut session = WriteSession::open(&args.file)?;
    let null = args.null_string.as_str();
    let done = match &args.command {
        EditCommands::Insert(a) => {
            check_table(&mut session, &a.table)?;
            let set = resolve_set(&mut session, &a.table, &a.set, null)?;
            let values: Vec<(&str, Value)> =
                set.iter().map(|(n, v)| (n.as_str(), v.clone())).collect();
            session.insert(&a.table, &values)?;
            Done {
                verb: "inserted",
                would: "would insert",
                rows: 1,
            }
        }
        EditCommands::Update(a) => {
            check_table(&mut session, &a.table)?;
            let set = resolve_set(&mut session, &a.table, &a.set, null)?;
            let ids = matching_rows(&mut session, &a.table, &a.where_, a.expect, null)?;
            let values: Vec<(&str, Value)> =
                set.iter().map(|(n, v)| (n.as_str(), v.clone())).collect();
            let rows = session.update(&a.table, &ids, &values)?;
            Done {
                verb: "updated",
                would: "would update",
                rows,
            }
        }
        EditCommands::Delete(a) => {
            check_table(&mut session, &a.table)?;
            let ids = matching_rows(&mut session, &a.table, &a.where_, a.expect, null)?;
            let rows = session.delete(&a.table, &ids)?;
            Done {
                verb: "deleted",
                would: "would delete",
                rows,
            }
        }
    };
    let noun = if done.rows == 1 { "row" } else { "rows" };
    if dry_run {
        // The same serialize + fsck + gate a save runs, into nowhere.
        session.save_to(&mut io::sink())?;
        println!("{} {} {noun}", done.would, done.rows);
        return Ok(());
    }
    let out = args.output.as_deref().expect("checked by cmd_edit");
    save(&mut session, out, args.force)?;
    println!(
        "{} {} {noun} \u{2192} {}",
        done.verb,
        done.rows,
        out.display()
    );
    Ok(())
}

/// Publish the output, naming the destination in the refusals about it.
fn save(session: &mut WriteSession, out: &Path, force: bool) -> Result<(), CliError> {
    session.save(out, force).map_err(|e| match e {
        WriteError::DestExists => CliError::Message(format!(
            "{} exists; use --force to replace it",
            out.display()
        )),
        WriteError::DestIsSource => CliError::Message(format!(
            "{} is the input file; the input is never overwritten",
            out.display()
        )),
        e => e.into(),
    })
}

/// Refuse a table that is unknown, a system table or a hidden one. The
/// library does not refuse the last two (it edits MSysAccessStorage for
/// itself), so the command line does.
fn check_table(session: &mut WriteSession, table: &str) -> Result<(), CliError> {
    // From the session's snapshot, not by reopening the file: the file may
    // have changed since the session read it.
    let catalog = session.catalog()?;
    let entry = catalog
        .iter()
        .find(|e| e.object_type == ObjectType::Table && e.name == table)
        .ok_or_else(|| format!("unknown table '{table}'"))?;
    let named_system = ["MSys", "USys"].iter().any(|p| table.starts_with(p));
    if entry.is_system_or_hidden() || named_system {
        return Err(format!("'{table}' is a system or hidden table; editing it is refused").into());
    }
    Ok(())
}

fn find_column<'a>(
    columns: &'a [ColumnDef],
    table: &str,
    name: &str,
) -> Result<&'a ColumnDef, CliError> {
    columns
        .iter()
        .find(|c| c.name == name)
        .ok_or_else(|| format!("unknown column '{name}' in table '{table}'").into())
}

/// The values of `--set`, by column, in the order given. Refuses no `--set`,
/// an unknown column and a column given twice.
fn resolve_set(
    session: &mut WriteSession,
    table: &str,
    set: &[(String, String)],
    null: &str,
) -> Result<Vec<(String, Value)>, CliError> {
    if set.is_empty() {
        return Err("at least one --set COL=VAL is required".to_string().into());
    }
    let def = session.table_def(table)?;
    let mut out: Vec<(String, Value)> = Vec::with_capacity(set.len());
    for (name, text) in set {
        let col = find_column(&def.columns, table, name)?;
        if out.iter().any(|(n, _)| n == name) {
            return Err(format!("column '{name}' is given twice in --set").into());
        }
        let value = if text == null {
            Value::Null
        } else {
            parse_value(col, text)?
        };
        out.push((name.clone(), value));
    }
    Ok(out)
}

/// Whether every test holds: `(column index, wanted text)`, where `None` wants
/// NULL. The stored value's text is compared exactly; a zero-length string is
/// text, not NULL.
fn row_matches(values: &[Value], tests: &[(usize, Option<&str>)]) -> bool {
    tests
        .iter()
        .all(|(i, want)| value_text(&values[*i]).as_deref() == *want)
}

/// The ids of the rows that match every `--where`, once their number is the
/// expected one. A value equal to the null token matches NULL and nothing
/// else; any other matches the text `jetdb export` prints, exactly.
fn matching_rows(
    session: &mut WriteSession,
    table: &str,
    where_: &[(String, String)],
    expect: u64,
    null: &str,
) -> Result<Vec<RowId>, CliError> {
    if where_.is_empty() {
        return Err("at least one --where COL=VAL is required"
            .to_string()
            .into());
    }
    let def = session.table_def(table)?;
    let mut tests: Vec<(usize, Option<&str>)> = Vec::with_capacity(where_.len());
    for (name, text) in where_ {
        find_column(&def.columns, table, name)?;
        let index = def
            .columns
            .iter()
            .position(|c| c.name == *name)
            .unwrap_or(0);
        tests.push((index, (text != null).then_some(text.as_str())));
    }
    let ids: Vec<RowId> = session
        .rows(table)?
        .into_iter()
        .filter(|(_, values)| row_matches(values, &tests))
        .map(|(id, _)| id)
        .collect();
    if ids.len() as u64 != expect {
        return Err(format!(
            "{} rows match, expected {expect}; nothing written",
            ids.len()
        )
        .into());
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_matches_null_is_not_a_zero_length_string() {
        let row = [Value::Text(String::new()), Value::Null, Value::Long(7)];
        // NULL wanted: only the NULL cell.
        assert!(!row_matches(&row, &[(0, None)]));
        assert!(row_matches(&row, &[(1, None)]));
        // "" wanted: only the zero-length string.
        assert!(row_matches(&row, &[(0, Some(""))]));
        assert!(!row_matches(&row, &[(1, Some(""))]));
        // Exact, and all tests must hold.
        assert!(row_matches(&row, &[(2, Some("7")), (1, None)]));
        assert!(!row_matches(&row, &[(2, Some("07"))]));
        assert!(!row_matches(&row, &[(2, Some("7")), (0, None)]));
    }

    #[test]
    fn check_table_reads_the_session_snapshot() {
        let src =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../jetdb/tests/write-fixtures/p2-jet4.mdb");
        if !src.exists() {
            return;
        }
        let path =
            std::env::temp_dir().join(format!("jetdb-check-table-{}.mdb", std::process::id()));
        std::fs::copy(&src, &path).unwrap();
        let mut session = WriteSession::open(&path).unwrap();
        // The file changes under the session: the policy must not follow it.
        std::fs::write(&path, b"not a database").unwrap();
        let ok = check_table(&mut session, "p2_empty");
        let system = check_table(&mut session, "MSysObjects");
        std::fs::remove_file(&path).unwrap();
        assert!(ok.is_ok(), "the snapshot still has p2_empty");
        assert!(system.is_err());
    }

    #[test]
    fn parse_pair_splits_at_the_first_equals() {
        assert_eq!(parse_pair("a=b=c"), Ok(("a".into(), "b=c".into())));
        assert_eq!(parse_pair("a="), Ok(("a".into(), String::new())));
        assert!(parse_pair("a").is_err());
    }
}
