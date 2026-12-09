//! Write support (cargo feature `write`): the strict consistency checker
//! [`fsck`] and the save gate that decides from its reports whether an output
//! may be saved. See docs/write-plan.md and docs/write-plan-pc.md.

mod btree;
mod fsck;
mod keys;
mod lval;
mod pages;
mod rows;
mod tdef_raw;
mod umap;

pub use fsck::{fsck, Finding, FindingKind, FsckReport, FsckStats, Severity};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_index;
