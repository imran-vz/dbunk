//! ClickHouse DataTypesBinaryEncoding. The byte stream supplies only an
//! allowlisted physical layout. Never pass a Custom type name to a parser.
use super::super::Encoding;
use super::{
    charge, protocol, text, var, BoxFuture, Decoder, Error, Layout, Reader, Type, UNSUPPORTED,
};
use std::collections::HashSet;
use std::mem::size_of;
use tokio::io::AsyncReadExt;

async fn scale(input: &mut Reader<'_>) -> Result<usize, Error> {
    let n = input.read_u8().await?;
    if n > 9 {
        return Err(protocol("Invalid ClickHouse temporal precision"));
    }
    Ok(usize::from(n))
}

async fn max_types(input: &mut Reader<'_>) -> Result<(), Error> {
    if input.read_u8().await? == u8::MAX {
        return Err(protocol("Invalid ClickHouse Dynamic type limit"));
    }
    Ok(())
}

async fn decimal(input: &mut Reader<'_>, code: u8) -> Result<Layout, Error> {
    let precision = input.read_u8().await?;
    let scale = input.read_u8().await?;
    if scale > precision {
        return Err(protocol(UNSUPPORTED));
    }
    let scale = usize::from(scale);
    Ok(Layout::Scalar(match (code, precision) {
        (0x19, 1..=9) => Type::Decimal32(scale),
        (0x1a, 10..=18) => Type::Decimal64(scale),
        (0x1b, 19..=38) => Type::Decimal128(scale),
        (0x1c, 39..=76) => Type::Decimal256(scale),
        (0x3a, 77..=153) => return Ok(Layout::Decimal512(scale)),
        _ => return Err(protocol(UNSUPPORTED)),
    }))
}

impl Decoder<'_> {
    async fn name(&mut self, input: &mut Reader<'_>) -> Result<String, Error> {
        let name = text(input).await?;
        charge(self.remaining, name.len() + size_of::<String>())?;
        Ok(name)
    }

    async fn enumeration(&mut self, input: &mut Reader<'_>, small: bool) -> Result<Layout, Error> {
        let n = self.width(input, if small { 256 } else { 4096 }).await?;
        if n == 0 {
            return Err(protocol(UNSUPPORTED));
        }
        let mut labels = HashSet::new();
        let mut codes = HashSet::new();
        let mut items = Vec::with_capacity(n);
        for _ in 0..n {
            let label = self.name(input).await?;
            let value = if small {
                i16::from(input.read_i8().await?)
            } else {
                input.read_i16_le().await?
            };
            if !codes.insert(value) || !labels.insert(label.clone()) {
                return Err(protocol("Duplicate ClickHouse enum member"));
            }
            items.push((label, value));
        }
        Ok(Layout::Scalar(if small {
            Type::Enum8(items.into_iter().map(|(s, n)| (s, n as i8)).collect())
        } else {
            Type::Enum16(items)
        }))
    }

    async fn width(&mut self, input: &mut Reader<'_>, max: usize) -> Result<usize, Error> {
        let n = var(input).await?;
        if n > max as u64 || n > input.limit() {
            return Err(protocol("Invalid ClickHouse shared type width"));
        }
        charge(self.remaining, n as usize * size_of::<Layout>())?;
        Ok(n as usize)
    }

    async fn tuple(
        &mut self,
        input: &mut Reader<'_>,
        code: u8,
        depth: usize,
    ) -> Result<Layout, Error> {
        let n = self.width(input, 1024).await?;
        if n == 0 {
            return Err(protocol(UNSUPPORTED));
        }
        let mut fields = Vec::with_capacity(n);
        let mut names = HashSet::new();
        for _ in 0..n {
            let name = if code == 0x1f {
                None
            } else {
                let name = self.name(input).await?;
                if !names.insert(name.clone()) {
                    return Err(protocol("Duplicate ClickHouse tuple field"));
                }
                Some(name)
            };
            fields.push((name, self.layout(input, depth + 1).await?));
        }
        let tuple = Layout::Tuple(fields);
        if code == 0x2f {
            Ok(Layout::Array(Box::new(tuple)))
        } else {
            Ok(tuple)
        }
    }

    async fn json(&mut self, input: &mut Reader<'_>, depth: usize) -> Result<Layout, Error> {
        let version = input.read_u8().await?;
        if version > 1 {
            return Err(protocol(UNSUPPORTED));
        }
        let _max_paths = var(input).await?;
        max_types(input).await?;
        let typed = self.width(input, 1024).await?;
        let mut fields = Vec::with_capacity(typed);
        for _ in 0..typed {
            let path = self.name(input).await?;
            if version == 1 && input.read_u8().await? > 1 {
                return Err(protocol("Unknown ClickHouse JSON path flags"));
            }
            fields.push((path, self.layout(input, depth + 1).await?));
        }
        fields.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if fields.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(protocol("Duplicate ClickHouse JSON path"));
        }
        // SKIP paths and regular expressions describe the schema. They do
        // not add value streams. Never compile or evaluate expressions.
        for _ in 0..2 {
            let count = self.width(input, 1024).await?;
            for _ in 0..count {
                self.name(input).await?;
            }
        }
        Ok(Layout::Object {
            fields,
            typed,
            shared: false,
        })
    }

    pub(super) fn layout<'a>(
        &'a mut self,
        input: &'a mut Reader<'_>,
        depth: usize,
    ) -> BoxFuture<'a, Result<Layout, Error>> {
        Box::pin(async move {
            self.guard(depth)?;
            let code = input.read_u8().await?;
            let scalar = match code {
                0x00 => return Ok(Layout::Nothing),
                0x01 => Type::UInt8,
                0x02 => Type::UInt16,
                0x03 => Type::UInt32,
                0x04 => Type::UInt64,
                0x05 => Type::UInt128,
                0x06 => Type::UInt256,
                0x07 => Type::Int8,
                0x08 => Type::Int16,
                0x09 => Type::Int32,
                0x0a => Type::Int64,
                0x0b => Type::Int128,
                0x0c => Type::Int256,
                0x0d => Type::Float32,
                0x0e => Type::Float64,
                0x0f => Type::Date,
                0x10 => return Ok(Layout::Date32),
                0x11..=0x14 => {
                    let precision = if code >= 0x13 {
                        Some(scale(input).await?)
                    } else {
                        None
                    };
                    let zone = if matches!(code, 0x12 | 0x14) {
                        self.name(input)
                            .await?
                            .parse()
                            .map_err(|_| protocol("Invalid ClickHouse timezone"))?
                    } else {
                        self.zone
                            .ok_or_else(|| protocol("Unknown ClickHouse session timezone"))?
                    };
                    match precision {
                        Some(scale) => Type::DateTime64(scale, zone),
                        None => Type::DateTime(zone),
                    }
                }
                0x15 => Type::String,
                0x16 => {
                    let width = var(input).await?;
                    if !(1..=16 * 1024 * 1024).contains(&width) {
                        return Err(protocol(UNSUPPORTED));
                    }
                    Type::FixedString(width as usize)
                }
                0x17 | 0x18 => return self.enumeration(input, code == 0x17).await,
                0x19..=0x1c | 0x3a => return decimal(input, code).await,
                0x1d => Type::Uuid,
                0x1e | 0x23 | 0x26 => {
                    charge(self.remaining, size_of::<Layout>())?;
                    let item = self.layout(input, depth + 1).await?;
                    return Ok(match code {
                        0x1e => Layout::Array(Box::new(item)),
                        0x23 => Layout::Nullable(Box::new(item)),
                        _ => item, // LowCardinality serializes the actual value in RowBinary.
                    });
                }
                0x1f | 0x20 | 0x2f => return self.tuple(input, code, depth).await,
                0x27 => {
                    charge(self.remaining, 2 * size_of::<Layout>())?;
                    let key = self.layout(input, depth + 1).await?;
                    let value = self.layout(input, depth + 1).await?;
                    return Ok(Layout::Map(Box::new(key), Box::new(value)));
                }
                0x28 => Type::Ipv4,
                0x29 => Type::Ipv6,
                0x2a => {
                    let n = self.width(input, 255).await?;
                    if n == 0 {
                        return Err(protocol(UNSUPPORTED));
                    }
                    let mut types = Vec::with_capacity(n);
                    for _ in 0..n {
                        let ty = self.layout(input, depth + 1).await?;
                        if matches!(
                            ty,
                            Layout::Nullable(_) | Layout::Nothing | Layout::Variant(..)
                        ) {
                            return Err(protocol("Invalid ClickHouse shared Variant alternative"));
                        }
                        types.push(ty);
                    }
                    return Ok(Layout::Variant(types, Encoding::Basic));
                }
                0x2b => {
                    max_types(input).await?;
                    return Ok(Layout::Dynamic);
                }
                0x2d => return Ok(Layout::Bool),
                // SimpleAggregateFunction stores its ordinary result type.
                // Parameterized functions use a separate binary Field grammar.
                0x2e => {
                    let name = self.name(input).await?;
                    if name.is_empty() || var(input).await? != 0 || var(input).await? != 1 {
                        return Err(protocol(UNSUPPORTED));
                    }
                    return self.layout(input, depth + 1).await;
                }
                0x30 => return self.json(input, depth).await,
                0x31 => Type::BFloat16,
                0x32 => return Ok(Layout::Time(None)),
                0x34 => return Ok(Layout::Time(Some(scale(input).await?))),
                0x38 => return Ok(Layout::UInt512),
                0x39 => return Ok(Layout::Int512),
                _ => return Err(protocol(UNSUPPORTED)),
            };
            Ok(Layout::Scalar(scalar))
        })
    }
}
