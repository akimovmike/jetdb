//! Write support (cargo feature `write`): the strict consistency checker
//! [`fsck`] and the save gate that decides from its reports whether an output
//! may be saved. See docs/write-plan.md and docs/write-plan-pc.md.

mod btree;
mod caps;
mod collate;
mod ddl;
mod edit;
mod encode;
mod fsck;
mod ibuild;
mod keys;
mod lval;
mod pages;
mod rows;
mod session;
mod tdef_new;
mod tdef_raw;
mod text;
mod umap;

pub use edit::RowId;
pub use fsck::{fsck, Finding, FindingKind, FsckReport, FsckStats, IndexScope, Severity};
pub use session::WriteSession;
pub use tdef_new::{ColumnSpec, IndexSpec, NewType, Order, TableSpec};
pub use text::{parse_value, value_text};

use std::fmt;
use std::path::PathBuf;

use crate::file::FileError;

/// Why a write or a save did not happen.
#[derive(Debug)]
#[non_exhaustive]
pub enum WriteError {
    File(FileError),
    Io(std::io::Error),
    /// The database or the operation is outside what writing supports.
    Unsupported(String),
    /// The source file changed while it was read.
    SourceChanged,
    /// A lock file of Access sits next to the database.
    Locked(PathBuf),
    /// The destination is the source file.
    DestIsSource,
    /// The destination exists and `overwrite` is off.
    DestExists,
    /// The output failed the save gate.
    Refused(Vec<Finding>),
    /// The change would give a unique or primary-key index a key twice, or
    /// put NULL in a primary-key or Required-index column. Nothing was
    /// staged.
    KeyViolation(String),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Unsupported(what) => write!(f, "not supported for writing: {what}"),
            Self::SourceChanged => write!(f, "the source file changed while it was read"),
            Self::Locked(path) => write!(
                f,
                "{} exists, so Access may have the database open; if it is a stale lock \
                 left by a crash, delete it",
                path.display()
            ),
            Self::DestIsSource => write!(f, "the destination is the source file"),
            Self::DestExists => write!(f, "the destination exists and overwrite is off"),
            Self::KeyViolation(what) => write!(f, "key violation: {what}"),
            Self::Refused(findings) => {
                write!(
                    f,
                    "the output failed the save gate: {} finding(s)",
                    findings.len()
                )
            }
        }
    }
}

impl std::error::Error for WriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(e) => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<FileError> for WriteError {
    fn from(e: FileError) -> Self {
        Self::File(e)
    }
}

impl From<std::io::Error> for WriteError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_ddl;
#[cfg(test)]
mod tests_gate;
#[cfg(test)]
mod tests_index;
