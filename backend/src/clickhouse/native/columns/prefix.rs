//! NativeWriter emits every nested state prefix before the first value of
//! the column. Dynamic types and JSON paths can change between data blocks
//! even when the declared result schema is unchanged.
use super::super::layout::field;
use super::{bytes, charge, protocol, text, var, BoxFuture, Encoding, Error, Layout, Reader};
use klickhouse::Tz;
use std::collections::HashSet;
use std::mem::size_of;
use tokio::io::AsyncReadExt;

const SHARED: &str = "SharedVariant";
const MAX_PATHS: usize = 4096;
const MAX_TYPES: usize = 254; // leaves room for SharedVariant and NULL
const JSON_ERROR: &str = "Unsupported native ClickHouse JSON layout. Try output_format_native_write_json_as_string = 1 or HTTP";

async fn count(input: &mut Reader<'_>, v1: bool, limit: usize) -> Result<usize, Error> {
    let max = if v1 { var(input).await? } else { u64::MAX };
    let count = var(input).await?;
    if count > max || count > limit as u64 {
        return Err(protocol("Too many ClickHouse dynamic fields or types"));
    }
    Ok(count as usize)
}

async fn encoding(input: &mut Reader<'_>) -> Result<Encoding, Error> {
    match input.read_u64_le().await? {
        0 => Ok(Encoding::Basic),
        1 => Ok(Encoding::Compact),
        _ => Err(protocol("Unsupported ClickHouse Variant encoding")),
    }
}

// A short wire name (e.g. Geometry) may expand into a large tree. Charge
// this as we parse each dynamic type, before retaining the whole collection.
fn nested_cost(ty: &Layout) -> usize {
    let child = |item: &Layout| size_of::<Layout>() + nested_cost(item);
    match ty {
        Layout::Array(item) | Layout::Nullable(item) | Layout::LowCardinality(item) => child(item),
        Layout::Map(key, value) => child(key) + child(value),
        Layout::Tuple(fields) => fields
            .iter()
            .map(|(_, item)| size_of::<Option<String>>() + child(item))
            .sum(),
        Layout::Variant(items, _) => items.iter().map(child).sum(),
        Layout::Json(args) => args.len() * size_of::<String>(),
        Layout::Scalar(super::Type::Enum8(items)) => items.len() * size_of::<(String, i8)>(),
        Layout::Scalar(super::Type::Enum16(items)) => items.len() * size_of::<(String, i16)>(),
        _ => 0,
    }
}

async fn dynamic(
    input: &mut Reader<'_>,
    remaining: &mut usize,
    zone: Option<Tz>,
) -> Result<Layout, Error> {
    let version = input.read_u64_le().await?;
    if !matches!(version, 1..=3) {
        return Err(protocol("Unsupported ClickHouse Dynamic layout"));
    }
    let n = count(input, version == 1, MAX_TYPES).await?;
    charge(remaining, (n + 1) * size_of::<(String, Layout)>())?;
    let mut names = Vec::with_capacity(n + 1);
    let mut seen = HashSet::new();
    for _ in 0..n {
        let name = text(input).await?;
        charge(remaining, name.len())?;
        if name == SHARED || !seen.insert(name.clone()) {
            return Err(protocol("Duplicate or reserved ClickHouse Dynamic type"));
        }
        names.push(name);
    }
    let mode = if version == 3 {
        // FLATTENED carries its own type order and no Variant prefix.
        Encoding::Flattened
    } else {
        // The implicit SharedVariant participates in the discriminator sort,
        // including when no row in this block actually uses it.
        names.push(SHARED.into());
        names.sort_unstable();
        encoding(input).await?
    };
    let types = names
        .into_iter()
        .map(|name| {
            if name == SHARED {
                return Ok(Layout::Shared);
            }
            let ty = Layout::parse(&name, zone)?;
            charge(remaining, nested_cost(&ty))?;
            if matches!(
                ty,
                Layout::Nullable(_) | Layout::Nothing | Layout::Dynamic | Layout::Variant(..)
            ) {
                return Err(protocol("Invalid ClickHouse Dynamic alternative"));
            }
            Ok(ty)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Layout::Variant(types, mode))
}

async fn json(
    input: &mut Reader<'_>,
    args: &[String],
    remaining: &mut usize,
    zone: Option<Tz>,
) -> Result<Layout, Error> {
    let version = input.read_u64_le().await?;
    match version {
        1 => return Ok(Layout::JsonText),
        0 | 2 | 3 => {}
        _ => return Err(protocol(JSON_ERROR)),
    }
    let n = count(input, version == 0, MAX_PATHS).await?;
    charge(remaining, (n + args.len()) * size_of::<(String, Layout)>())?;
    let mut fields = Vec::with_capacity(n + args.len());
    for arg in args {
        if arg.starts_with("SKIP ")
            || arg.starts_with("max_dynamic_types=")
            || arg.starts_with("max_dynamic_paths=")
        {
            continue;
        }
        let (path, ty) = field(arg.strip_prefix("SHARED ").unwrap_or(arg))?;
        let ty = Layout::parse(ty, zone)?;
        charge(remaining, nested_cost(&ty))?;
        fields.push((path.ok_or_else(|| protocol(JSON_ERROR))?, ty));
    }
    // Typed fields have a fixed order. Dynamic paths follow in wire order.
    fields.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let typed = fields.len();
    for _ in 0..n {
        let path = text(input).await?;
        charge(remaining, path.len())?;
        fields.push((path, Layout::Dynamic));
    }
    let mut seen = HashSet::new();
    if fields
        .iter()
        .any(|(path, _)| !seen.insert(path) || path.split('.').count() > 32)
    {
        return Err(protocol(JSON_ERROR));
    }
    Ok(Layout::Object {
        fields,
        typed,
        shared: version != 3,
    })
}

pub(super) fn read<'a>(
    input: &'a mut Reader<'_>,
    ty: &'a mut Layout,
    remaining: &'a mut usize,
    zone: Option<Tz>,
    depth: usize,
) -> BoxFuture<'a, Result<(), Error>> {
    Box::pin(async move {
        // Server-supplied Dynamic types may themselves contain Dynamic. The
        // per-type parser limit alone cannot bound that recursion.
        if depth > 32 {
            return Err(protocol("Excessive ClickHouse type nesting"));
        }
        match ty {
            Layout::Json(args) => *ty = json(input, args, remaining, zone).await?,
            Layout::Dynamic => *ty = dynamic(input, remaining, zone).await?,
            Layout::Variant(_, mode) => *mode = encoding(input).await?,
            _ => {}
        }
        match ty {
            Layout::LowCardinality(_) => {
                if input.read_u64_le().await? != 1 {
                    return Err(protocol("Unsupported ClickHouse dictionary version"));
                }
            }
            Layout::Array(child) | Layout::Nullable(child) => {
                read(input, child, remaining, zone, depth + 1).await?
            }
            Layout::Map(key, value) => {
                read(input, key, remaining, zone, depth + 1).await?;
                read(input, value, remaining, zone, depth + 1).await?;
            }
            Layout::Object { fields, .. } => {
                for (_, item) in fields {
                    read(input, item, remaining, zone, depth + 1).await?;
                }
            }
            Layout::Tuple(fields) => {
                for (_, item) in fields {
                    read(input, item, remaining, zone, depth + 1).await?;
                }
            }
            Layout::Variant(types, _) => {
                for item in types {
                    read(input, item, remaining, zone, depth + 1).await?;
                }
            }
            _ => {}
        }
        Ok(())
    })
}

pub(super) async fn tags(
    input: &mut Reader<'_>,
    mode: &Encoding,
    types: usize,
    count: usize,
) -> Result<Vec<u8>, Error> {
    match mode {
        Encoding::Basic => bytes(input, count as u64).await,
        Encoding::Flattened => {
            // Up to 254 alternatives plus the final NULL index fit in UInt8.
            let mut tags = bytes(input, count as u64).await?;
            for tag in &mut tags {
                if usize::from(*tag) > types {
                    return Err(protocol("Invalid flattened Dynamic index"));
                }
                if usize::from(*tag) == types {
                    *tag = u8::MAX;
                }
            }
            Ok(tags)
        }
        Encoding::Compact => {
            // NativeWriter serializes one complete column in a single call.
            // Other granule boundaries would interleave typed streams.
            if var(input).await? != count as u64 {
                return Err(protocol("Invalid ClickHouse Variant granule length"));
            }
            match input.read_u8().await? {
                0 => bytes(input, count as u64).await,
                1 => Ok(vec![input.read_u8().await?; count]),
                _ => Err(protocol("Invalid ClickHouse Variant granule")),
            }
        }
    }
}
