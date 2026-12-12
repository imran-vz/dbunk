//! Stream dbunk XML and flat JSON objects without guessing types or flattening
//! nested values. The first record always supplies column names.
mod columnar;
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use quick_xml::events::Event;
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::io::{BufRead, BufReader};

pub(super) type Row = Vec<Option<String>>;
const LIMIT: usize = 16 * 1024 * 1024;
const RECORD: &str = "A file record exceeds the transfer size limit";
const XML: &str = "Expected a UTF-8 dbunk XML table with columns and rows";
const JSON: &str = "Expected JSON objects with unique names and scalar values";
type Stream<'a> = Box<dyn Read + 'a>;
pub(super) trait Rows {
    fn next(&mut self) -> Result<Option<Row>, String>;
}

pub(super) fn open<'a>(
    ext: &str,
    file: &File,
    stream: Stream<'a>,
    gzip: bool,
) -> Result<Box<dyn Rows + 'a>, String> {
    if ext == "parquet" {
        if gzip {
            return Err("Unwrap outer gzip compression before opening Parquet".into());
        }
        return Ok(Box::new(columnar::open(file)?));
    }
    let stream = BufReader::with_capacity(CHUNK, stream.take(MAX_FILE + 1));
    if ext == "xml" {
        let reader = quick_xml::Reader::from_reader(stream.take(0));
        Ok(Box::new(Xml {
            reader,
            buf: Vec::new(),
            header: true,
            done: false,
        }))
    } else {
        Ok(Box::new(Objects {
            array: ext == "json",
            stream,
            names: vec![],
            pending: None,
            buf: Vec::new(),
        }))
    }
}

type Buffered<'a> = BufReader<io::Take<Stream<'a>>>;
struct Xml<'a> {
    reader: quick_xml::Reader<io::Take<Buffered<'a>>>,
    buf: Vec<u8>,
    header: bool,
    done: bool,
}
impl Xml<'_> {
    fn event(&mut self, whitespace: bool) -> Result<Event<'static>, String> {
        loop {
            self.buf.clear();
            self.reader.get_mut().set_limit((LIMIT * 6 + 1) as u64);
            let event = self
                .reader
                .read_event_into(&mut self.buf)
                .map_err(|_| XML)?;
            if self.reader.get_mut().limit() == 0 {
                return Err(RECORD.into());
            }
            if self.reader.buffer_position() as u64 > MAX_FILE {
                return Err(LARGE.into());
            }
            if whitespace
                && matches!(&event,Event::Text(t) if t.iter().all(u8::is_ascii_whitespace))
            {
                continue;
            }
            return Ok(event.into_owned());
        }
    }
    fn value(&mut self, encoded: bool) -> Result<String, String> {
        let text = match self.event(false)? {
            Event::Text(t) => {
                let value = quick_xml::escape::unescape(std::str::from_utf8(&t).map_err(|_| XML)?)
                    .map_err(|_| XML)?
                    .into_owned();
                if !matches!(self.event(false)?, Event::End(_)) {
                    return Err(XML.into());
                }
                value
            }
            Event::End(_) => String::new(),
            _ => return Err(XML.into()),
        };
        if encoded {
            String::from_utf8(STANDARD.decode(text).map_err(|_| XML)?).map_err(|_| XML.into())
        } else {
            Ok(text)
        }
    }
}
impl Rows for Xml<'_> {
    fn next(&mut self) -> Result<Option<Row>, String> {
        if self.done {
            return Ok(None);
        }
        if self.header {
            let mut root = self.event(true)?;
            if let Event::Decl(decl) = root {
                if decl.version().map_err(|_| XML)?.as_ref() != b"1.0"
                    || decl
                        .encoding()
                        .transpose()
                        .map_err(|_| XML)?
                        .is_some_and(|encoding| !encoding.eq_ignore_ascii_case(b"utf-8"))
                {
                    return Err(XML.into());
                }
                root = self.event(true)?;
            }
            if !matches!(root,Event::Start(t) if &*t==b"table") {
                return Err(XML.into());
            }
        }
        let group = if self.header { "columns" } else { "row" };
        match self.event(true)? {
            Event::Start(t) if &*t == group.as_bytes() => (),
            Event::End(t) if !self.header && &*t == b"table" => {
                if !matches!(self.event(true)?, Event::Eof) {
                    return Err(XML.into());
                }
                self.done = true;
                return Ok(None);
            }
            _ => return Err(XML.into()),
        }
        let (name, binary) = if self.header {
            ("column", "column64")
        } else {
            ("cell", "cell64")
        };
        let mut row = Vec::new();
        let mut bytes = 0;
        loop {
            let cell = match self.event(true)? {
                Event::End(t) if &*t == group.as_bytes() => break,
                Event::Empty(t) if !self.header && &*t == b"null" => None,
                Event::Empty(t) if &*t == name.as_bytes() => Some(String::new()),
                Event::Start(t) if &*t == name.as_bytes() || &*t == binary.as_bytes() => {
                    Some(self.value(&*t == binary.as_bytes())?)
                }
                _ => return Err(XML.into()),
            };
            bytes += cell.as_ref().map_or(0, String::len);
            if row.len() >= 4096 || bytes > LIMIT {
                return Err(RECORD.into());
            }
            row.push(cell);
        }
        self.header = false;
        Ok(Some(row))
    }
}

struct Objects<'a> {
    array: bool,
    stream: Buffered<'a>,
    names: Vec<String>,
    pending: Option<Row>,
    buf: Vec<u8>,
}
struct Object(Vec<(String, Option<String>)>);
impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = Object;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(JSON)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Object, A::Error> {
                let mut fields = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, &'de RawValue>()? {
                    if fields.len() >= 4096 {
                        return Err(de::Error::custom(RECORD));
                    }
                    let value = match value.get() {
                        "null" => None,
                        v if v.starts_with('"') => {
                            Some(serde_json::from_str(v).map_err(de::Error::custom)?)
                        }
                        v if v.starts_with(['{', '[']) => return Err(de::Error::custom(JSON)),
                        v => Some(v.to_owned()),
                    };
                    fields.push((key, value));
                }
                Ok(Object(fields))
            }
        }
        d.deserialize_map(Fields)
    }
}
impl Objects<'_> {
    fn non_space(&mut self) -> Result<Option<u8>, String> {
        loop {
            let Some(&byte) = self.stream.fill_buf().map_err(|_| JSON)?.first() else {
                return if self.stream.get_ref().limit() == 0 {
                    Err(LARGE.into())
                } else {
                    Ok(None)
                };
            };
            if !matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                return Ok(Some(byte));
            }
            self.stream.consume(1);
        }
    }

    // Let serde find each object boundary, including braces in quoted strings.
    // A fresh bounded reader prevents one record from consuming the whole file.
    fn array_object(&mut self) -> Result<Option<Object>, String> {
        let first = self.names.is_empty();
        match (first, self.non_space()?) {
            (true, Some(b'[')) | (false, Some(b',')) => self.stream.consume(1),
            (false, Some(b']')) => {
                self.stream.consume(1);
                if self.non_space()?.is_some() {
                    return Err(JSON.into());
                }
                return Ok(None);
            }
            _ => return Err(JSON.into()),
        }
        if self.non_space()? != Some(b'{') {
            return Err(JSON.into());
        }
        let mut input = (&mut self.stream).take((LIMIT * 6 + 1) as u64);
        let raw =
            Box::<RawValue>::deserialize(&mut serde_json::Deserializer::from_reader(&mut input))
                .map_err(|_| JSON)?;
        if input.limit() == 0 {
            return Err(RECORD.into());
        }
        serde_json::from_str(raw.get())
            .map(Some)
            .map_err(|_| JSON.into())
    }
}
impl Rows for Objects<'_> {
    fn next(&mut self) -> Result<Option<Row>, String> {
        if let Some(row) = self.pending.take() {
            return Ok(Some(row));
        }
        let Object(fields) = if self.array {
            let Some(object) = self.array_object()? else {
                return Ok(None);
            };
            object
        } else {
            self.buf.clear();
            let bytes = (&mut self.stream)
                .take((LIMIT * 6 + 1) as u64)
                .read_until(b'\n', &mut self.buf)
                .map_err(|_| JSON)?;
            if self.stream.get_ref().limit() == 0 {
                return Err(LARGE.into());
            }
            if bytes == 0 {
                return Ok(None);
            }
            if bytes > LIMIT * 6 {
                return Err(RECORD.into());
            }
            serde_json::from_slice(&self.buf).map_err(|_| JSON)?
        };
        if self.names.is_empty() {
            let (names, values) = fields.into_iter().unzip();
            self.names = names;
            self.pending = Some(values);
            return Ok(Some(self.names.iter().cloned().map(Some).collect()));
        }
        if fields.len() != self.names.len() {
            return Err(JSON.into());
        }
        let mut by_name: std::collections::HashMap<_, _> = fields.into_iter().collect();
        self.names
            .iter()
            .map(|name| by_name.remove(name).ok_or_else(|| JSON.to_owned()))
            .collect::<Result<_, _>>()
            .map(Some)
    }
}
