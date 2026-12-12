//! Assemble sparse native JSON rows without parsing scalar values through
//! f64. A path can be absent in most rows, so hold only populated entries.
use super::{append, charge, column, protocol, shared, text, Cells, Error, Layout, Reader};
use std::{mem::size_of, sync::Arc};
use tokio::io::AsyncReadExt;

type Path = Arc<[String]>;
pub(super) type Entry = (Path, String);

pub(super) fn path(name: &str, remaining: &mut usize) -> Result<Path, Error> {
    let parts = name.split('.').count();
    if parts > 32 {
        return Err(protocol("Excessive ClickHouse JSON path depth"));
    }
    charge(
        remaining,
        parts * size_of::<String>() + name.len() * 6 + parts * 2,
    )?;
    name.split('.')
        .map(|part| {
            serde_json::to_string(part).map_err(|_| protocol("Invalid ClickHouse JSON key"))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Into::into)
}

pub(super) fn render(entries: &mut [Entry], remaining: &mut usize) -> Result<String, Error> {
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    charge(remaining, 2)?;
    let mut out = String::from("{");
    let mut last: &[String] = &[];
    for (key, value) in entries.iter() {
        let common = last
            .iter()
            .zip(key.iter())
            .take_while(|(a, b)| a == b)
            .count();
        if !last.is_empty() {
            if common == last.len() || common == key.len() {
                return Err(protocol(
                    "Conflicting ClickHouse JSON paths. Use the server's string encoding or HTTP",
                ));
            }
            charge(remaining, 1)?;
            for _ in common + 1..last.len() {
                out.push('}');
            }
            out.push(',');
        }
        for (i, part) in key.iter().enumerate().skip(common) {
            charge(remaining, part.len() + 1)?;
            out.push_str(part);
            out.push(':');
            if i + 1 < key.len() {
                charge(remaining, 2)?;
                out.push('{');
            }
        }
        charge(remaining, value.len())?;
        out.push_str(value);
        last = key;
    }
    for _ in 1..last.len() {
        out.push('}');
    }
    out.push('}');
    // Reject non-JSON values such as non-finite floats, never output a
    // plausible but different value. RawValue leaves wide integers intact.
    serde_json::from_str::<&serde_json::value::RawValue>(&out).map_err(|_| {
        protocol("Unsupported ClickHouse JSON value. Use the server's string encoding or HTTP")
    })?;
    Ok(out)
}

async fn overflow(
    input: &mut Reader<'_>,
    rows: &mut [Vec<Entry>],
    remaining: &mut usize,
    zone: Option<klickhouse::Tz>,
) -> Result<(), Error> {
    // The shared stream is Array(Tuple(path String, value String)). All
    // offsets precede all paths, followed by type-prefixed binary values.
    charge(remaining, rows.len() * size_of::<usize>())?;
    let mut offsets = Vec::with_capacity(rows.len());
    let mut total = 0;
    for _ in 0..rows.len() {
        let end = input.read_u64_le().await?;
        if end < total || end > 1_000_000 {
            return Err(protocol("Invalid ClickHouse JSON shared offsets"));
        }
        offsets.push((end - total) as usize);
        total = end;
    }
    charge(
        remaining,
        (total as usize) * (size_of::<Path>() + size_of::<Entry>()),
    )?;
    let mut paths = Vec::with_capacity(total as usize);
    for _ in 0..total {
        paths.push(path(&text(input).await?, remaining)?);
    }
    let mut paths = paths.into_iter();
    for (row, len) in rows.iter_mut().zip(offsets) {
        for key in paths.by_ref().take(len) {
            row.push((
                key,
                shared::value(input, remaining, super::Style::Document, zone).await?,
            ));
        }
    }
    Ok(())
}

pub(super) async fn decode(
    input: &mut Reader<'_>,
    fields: &[(String, Layout)],
    typed: usize,
    shared: bool,
    count: usize,
    remaining: &mut usize,
    zone: Option<klickhouse::Tz>,
) -> Result<Cells, Error> {
    charge(remaining, count * size_of::<Vec<Entry>>())?;
    let mut rows = vec![Vec::new(); count];
    for (index, (name, ty)) in fields.iter().enumerate() {
        let key = path(name, remaining)?;
        let items = column(input, ty, count, remaining, super::Style::Document, zone).await?;
        for (row, cell) in rows.iter_mut().zip(items) {
            // A NULL discriminator means that dynamic path is absent.
            // A declared Nullable path still has a value in every row.
            let value = match cell {
                None if index >= typed => continue,
                Some(value) if !ty.quoted() => value,
                value => {
                    let mut quoted = String::new();
                    append(&mut quoted, &value, true, remaining)?;
                    quoted
                }
            };
            charge(remaining, size_of::<Entry>())?;
            row.push((key.clone(), value));
        }
    }
    if shared {
        overflow(input, &mut rows, remaining, zone).await?;
    }
    let mut values = Vec::with_capacity(count);
    for mut row in rows {
        values.push(Some(render(&mut row, remaining)?));
    }
    Ok(values)
}
