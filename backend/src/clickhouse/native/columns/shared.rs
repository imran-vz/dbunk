//! Each Dynamic/JSON overflow value is a length-delimited binary type followed
//! by one RowBinary value. Unlike the enclosing block, collections interleave
//! their elements and a NULL has no underlying value bytes.
mod types;

use super::{
    append, charge, leaf, object, protocol, text, var, BoxFuture, Error, Layout, Reader, Style,
    Type,
};
use klickhouse::Tz;
use std::mem::size_of;
use tokio::io::AsyncReadExt;

const UNSUPPORTED: &str = "Unsupported ClickHouse shared value. Try output_format_native_write_json_as_string = 1 for JSON, cast Dynamic to String, or use HTTP";

struct Decoder<'a> {
    remaining: &'a mut usize,
    zone: Option<Tz>,
    nodes: usize,
}

impl Decoder<'_> {
    fn guard(&mut self, depth: usize) -> Result<(), Error> {
        if depth > 32 || self.nodes == 0 {
            return Err(protocol("Excessive ClickHouse shared value complexity"));
        }
        self.nodes -= 1;
        Ok(())
    }

    async fn document(
        &mut self,
        input: &mut Reader<'_>,
        fields: &[(String, Layout)],
        out: &mut String,
        depth: usize,
    ) -> Result<(), Error> {
        let n = var(input).await?;
        if n > 4096 || n > input.limit() || n < fields.len() as u64 {
            return Err(protocol("Invalid ClickHouse shared JSON path count"));
        }
        charge(self.remaining, n as usize * size_of::<object::Entry>())?;
        let mut entries = Vec::with_capacity(n as usize);
        let mut typed = 0;
        let dynamic = Layout::Dynamic;
        for _ in 0..n {
            let name = text(input).await?;
            let key = object::path(&name, self.remaining)?;
            let ty = match fields.binary_search_by(|(path, _)| path.cmp(&name)) {
                Ok(index) => {
                    typed += 1;
                    &fields[index].1
                }
                Err(_) => &dynamic,
            };
            let mut value = String::new();
            self.render(input, ty, &mut value, Style::Document, depth + 1)
                .await?;
            entries.push((key, value));
        }
        if typed != fields.len() {
            return Err(protocol("Incomplete ClickHouse shared JSON fields"));
        }
        out.push_str(&object::render(&mut entries, self.remaining)?);
        Ok(())
    }

    fn render<'a>(
        &'a mut self,
        input: &'a mut Reader<'_>,
        ty: &'a Layout,
        out: &'a mut String,
        style: Style,
        depth: usize,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.guard(depth)?;
            match ty {
                Layout::Object { fields, .. } => self.document(input, fields, out, depth).await?,
                Layout::Array(inner) | Layout::Map(inner, _) => {
                    let n = var(input).await?;
                    if n > input.limit() || n > self.nodes as u64 {
                        return Err(protocol("Invalid ClickHouse shared collection size"));
                    }
                    let map = matches!(ty, Layout::Map(..));
                    charge(self.remaining, 2 + n as usize * if map { 2 } else { 1 })?;
                    out.push(if map { '{' } else { '[' });
                    for i in 0..n {
                        if i > 0 {
                            out.push(',');
                        }
                        let value = if let Layout::Map(_, value) = ty {
                            let key = leaf(input, inner, true).await?;
                            append(out, &Some(key), true, self.remaining)?;
                            out.push(':');
                            value
                        } else {
                            inner
                        };
                        self.render(input, value, out, style.nested(), depth + 1)
                            .await?;
                    }
                    out.push(if map { '}' } else { ']' });
                }
                Layout::Tuple(fields) => {
                    let (open, close) = if fields.first().is_some_and(|(name, _)| name.is_some()) {
                        ('{', '}')
                    } else if style == Style::Document {
                        ('[', ']')
                    } else {
                        ('(', ')')
                    };
                    charge(self.remaining, 2 + fields.len() * 2)?;
                    out.push(open);
                    for (i, (name, value)) in fields.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        if name.is_some() {
                            append(out, name, true, self.remaining)?;
                            out.push(':');
                        }
                        self.render(input, value, out, style.nested(), depth + 1)
                            .await?;
                    }
                    out.push(close);
                }
                Layout::Nullable(item) => match input.read_u8().await? {
                    0 => self.render(input, item, out, style, depth + 1).await?,
                    1 => append(out, &None, false, self.remaining)?,
                    _ => return Err(protocol("Invalid ClickHouse shared NULL marker")),
                },
                Layout::Variant(types, _) => match input.read_u8().await? {
                    u8::MAX => append(out, &None, false, self.remaining)?,
                    tag => {
                        let item = types
                            .get(usize::from(tag))
                            .ok_or_else(|| protocol("Invalid ClickHouse shared Variant index"))?;
                        self.render(input, item, out, style, depth + 1).await?;
                    }
                },
                Layout::Dynamic => {
                    // Inline Dynamic writes a type per element. Its special
                    // Nothing type alone represents NULL with no payload.
                    let item = self.layout(input, depth + 1).await?;
                    if matches!(item, Layout::Nothing) {
                        append(out, &None, false, self.remaining)?;
                    } else {
                        self.render(input, &item, out, style, depth + 1).await?;
                    }
                }
                _ => {
                    let raw = leaf(input, ty, true).await?;
                    append(
                        out,
                        &Some(raw),
                        style != Style::Cell && ty.quoted(),
                        self.remaining,
                    )?;
                }
            }
            Ok(())
        })
    }
}

pub(super) async fn value(
    input: &mut Reader<'_>,
    remaining: &mut usize,
    style: Style,
    zone: Option<Tz>,
) -> Result<String, Error> {
    let size = var(input).await?;
    if size < 2 || size > input.limit() {
        return Err(protocol("Invalid ClickHouse shared value length"));
    }
    let rest = input.limit() - size;
    input.set_limit(size);
    let mut decoder = Decoder {
        remaining,
        zone,
        nodes: 1_000_000,
    };
    let ty = decoder.layout(input, 0).await?;
    if matches!(
        ty,
        Layout::Nullable(_) | Layout::Nothing | Layout::Dynamic | Layout::Variant(..)
    ) {
        return Err(protocol("Invalid ClickHouse shared alternative"));
    }
    let mut out = String::new();
    decoder.render(input, &ty, &mut out, style, 0).await?;
    if input.limit() != 0 {
        return Err(protocol(
            "Invalid trailing bytes in ClickHouse shared value",
        ));
    }
    input.set_limit(rest);
    Ok(out)
}
