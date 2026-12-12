//! Use only the grid's column metadata. The file provides every row, in order,
//! including duplicates. No connection is opened and no statement is executed.
use super::*;
use crate::backend::dataset::{insert::InsertPlan, Dataset, Output};

pub struct ScriptTarget<'a> {
    pub engine: &'a str,
    pub namespace: &'a str,
    pub table: &'a str,
}

pub fn file_insert_script(
    source: &Path,
    tab: bool,
    grid: &Dataset,
    target: ScriptTarget<'_>,
    destination: &Path,
    cancel: &Cancellation,
) -> Result<u64, String> {
    const WRITE: &str = "Could not write the complete script. Check permissions and free space";
    check(cancel)?;
    let destination = selected_path(destination)?;
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err("Choose a new file for the script".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(WRITE.into()),
    }
    let options = CsvOptions {
        delimiter: if tab { "\t" } else { "," }.into(),
        ..Default::default()
    };
    let file = Source::open(source)?;
    let mut input = file.input(&options, cancel)?;
    let columns = input.header()?;
    if columns != grid.columns {
        return Err("The file header must match the grid's column names and order".into());
    }
    let layout = Dataset {
        columns,
        types: grid.types.clone(),
        ..Default::default()
    };
    let plan = InsertPlan::for_file(&layout, target.engine, target.namespace, target.table)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".dbunk-script-")
        .tempfile_in(destination.parent().ok_or(WRITE)?)
        .map_err(|_| WRITE)?;
    let mut writer = BufWriter::with_capacity(CHUNK, &mut temporary);
    let mut bytes = 0u64;
    let mut count = 0;
    let mut statement = Output::default();
    while let Some(record) = input.record()? {
        count += 1;
        if count as u64 > MAX_ROWS {
            return Err("Choose a file with at most 50 million data rows".into());
        }
        let row = record
            .into_iter()
            .map(|cell| (!cell.is_null(&options)).then_some(cell.value))
            .collect::<Vec<_>>();
        statement.0.clear();
        plan.row(&mut statement, count, &row)?;
        bytes += statement.0.len() as u64;
        if bytes > MAX_FILE {
            return Err("The script exceeds 8 GiB. Split the source file".into());
        }
        writer.write_all(&statement.0).map_err(|_| WRITE)?;
    }
    if count == 0 {
        return Err("The file contains no data rows".into());
    }
    writer.flush().map_err(|_| WRITE)?;
    drop(writer);
    temporary.as_file().sync_all().map_err(|_| WRITE)?;
    file.verify()?;
    publish_temporary(temporary, &destination, cancel).map_err(|e| e.to_string())?;
    Ok(count as u64)
}
