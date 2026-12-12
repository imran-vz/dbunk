//! Offline operations on complete query results and exported files. This module has no
//! connection handle and never executes the generated statements.
mod compare;
mod files;
pub(in crate::backend) use files::Baseline;
pub(super) use files::{review_rows, structured_file, visit_import};
mod insert;

pub use compare::{compare, Comparison};
pub use files::{
    compare_files, compare_tables, file_insert_script, select_rows, FileComparison, ScriptTarget,
    TableSubset,
};
pub use insert::insert_script;

use std::collections::HashSet;
use std::io::{self, Write};

const MAX_INPUT: usize = 32 * 1024 * 1024;
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
const TOO_LARGE: &str = "The complete output exceeds 8 MiB. Select a smaller result";

/// Pass original retained cells, never grid previews. Empty `types` means
/// untyped text. Otherwise supply one database type name per column.
/// Set `truncated` for any omitted rows, shortened cells or incomplete result.
#[derive(Clone, Default)]
pub struct Dataset {
    pub columns: Vec<String>,
    pub types: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: bool,
}

impl Dataset {
    fn validate(&self) -> Result<(), String> {
        if self.truncated {
            return Err("Select a complete result with no omitted rows or shortened cells".into());
        }
        let width = self.columns.len();
        if !(1..=4096).contains(&width)
            || self.rows.len() > 10_000
            || width * self.rows.len() > 1_000_000
        {
            return Err(
                "Select 1 to 4096 columns and at most 10,000 rows and 1,000,000 cells".into(),
            );
        }
        if !self.types.is_empty() && self.types.len() != width {
            return Err("The result has incomplete column type information".into());
        }
        let mut names = HashSet::new();
        if self.columns.iter().any(|name| {
            name.len() > 1024
                || name.trim().is_empty()
                || name.contains('\0')
                || !names.insert(name)
        }) {
            return Err("Use unique, nonempty column names up to 1024 bytes".into());
        }
        if self.types.iter().any(|name| name.len() > 1024) {
            return Err("A source column type exceeds 1024 bytes".into());
        }
        if self.rows.iter().any(|row| row.len() != width) {
            return Err("The number of cells must match the number of columns in every row".into());
        }
        self.columns
            .iter()
            .chain(&self.types)
            .chain(self.rows.iter().flatten().flatten())
            .try_fold(MAX_INPUT, |remaining, value| {
                remaining.checked_sub(value.len())
            })
            .ok_or("The source result exceeds 32 MiB")?;
        Ok(())
    }
}

/// Bound the actual encoded form, including repeated INSERT headers and JSON
/// escapes. An error drops the whole buffer, never returning a partial script.
#[derive(Default)]
struct Output(Vec<u8>);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_OUTPUT - self.0.len() {
            return Err(io::Error::other(TOO_LARGE));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Output {
    fn finish(self) -> Result<String, String> {
        String::from_utf8(self.0).map_err(|_| "Could not encode the complete result".into())
    }
}

#[cfg(test)]
mod tests;
