//! Only the body of a Data, Totals or Extremes packet uses compression.
//! One logical block can span frames. Do not prefetch the next packet tag.
use super::{columns, protocol, reader, ClickHouseRows, Error, Limits, Reader};
use futures_util::{
    stream::{self, BoxStream},
    StreamExt,
};
use std::{
    io,
    pin::Pin,
    task::{ready, Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

const LZ4: u8 = 0x82;
const ZSTD: u8 = 0x90;
const STORED: u8 = 0x02;
const FRAME_LIMIT: usize = 16 * 1024 * 1024;
const HEADER: usize = 9;

pub(super) fn append(output: &mut Vec<u8>, algorithm: &str, body: &[u8]) -> Result<(), Error> {
    let (code, payload) = match algorithm {
        "lz4" => (LZ4, lz4_flex::block::compress(body)),
        "zstd" => (
            ZSTD,
            zstd::bulk::compress(body, 1)
                .map_err(|_| Error::refused("Could not compress ClickHouse request"))?,
        ),
        _ => return Err(Error::refused("Unsupported ClickHouse TCP compression")),
    };
    let mut frame = Vec::with_capacity(HEADER + payload.len());
    frame.push(code);
    frame.extend_from_slice(&((HEADER + payload.len()) as u32).to_le_bytes());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    let checksum = cityhash_rs::cityhash_102_128(&frame);
    output.extend_from_slice(&((checksum >> 64) as u64).to_le_bytes());
    output.extend_from_slice(&(checksum as u64).to_le_bytes());
    output.extend_from_slice(&frame);
    Ok(())
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid ClickHouse compressed block",
    )
}

async fn frame(input: &mut Reader<'_>, budget: u64) -> io::Result<Vec<u8>> {
    let high = input.read_u64_le().await?;
    let low = input.read_u64_le().await?;
    let checksum = (u128::from(high) << 64) | u128::from(low);
    let mut header = [0; HEADER];
    input.read_exact(&mut header).await?;
    let size = u32::from_le_bytes(header[1..5].try_into().unwrap()) as usize;
    let decoded = u32::from_le_bytes(header[5..].try_into().unwrap()) as usize;
    if !(HEADER + 1..=FRAME_LIMIT + 1024 * 1024).contains(&size)
        || !(1..=FRAME_LIMIT).contains(&decoded)
        || decoded as u64 > budget
        || (size - HEADER) as u64 > input.limit()
    {
        return Err(invalid());
    }
    let mut frame = vec![0; size];
    frame[..HEADER].copy_from_slice(&header);
    input.read_exact(&mut frame[HEADER..]).await?;
    if cityhash_rs::cityhash_102_128(&frame) != checksum {
        return Err(invalid());
    }
    let payload = &frame[HEADER..];
    let mut bytes = vec![0; decoded];
    let n = match header[0] {
        LZ4 => lz4_flex::block::decompress_into(payload, &mut bytes).map_err(|_| invalid())?,
        ZSTD => zstd::bulk::decompress_to_buffer(payload, &mut bytes).map_err(|_| invalid())?,
        STORED if payload.len() == decoded => {
            bytes.copy_from_slice(payload);
            decoded
        }
        _ => return Err(invalid()),
    };
    if n != decoded {
        return Err(invalid());
    }
    Ok(bytes)
}

struct Frames<'a> {
    frames: BoxStream<'a, io::Result<Vec<u8>>>,
    data: Vec<u8>,
    at: usize,
}
impl AsyncRead for Frames<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.at == self.data.len() {
            self.data = ready!(self.frames.poll_next_unpin(cx)).ok_or_else(invalid)??;
            self.at = 0;
        }
        let n = out.remaining().min(self.data.len() - self.at);
        out.put_slice(&self.data[self.at..self.at + n]);
        self.at += n;
        Poll::Ready(Ok(()))
    }
}

pub(super) async fn read(
    input: &mut Reader<'_>,
    rows: &mut ClickHouseRows,
    limits: Limits,
    remaining: &mut usize,
    zone: Option<klickhouse::Tz>,
) -> Result<(), Error> {
    let budget = input.limit();
    let left = {
        let frames = stream::try_unfold((&mut *input, budget), |(wire, budget)| async move {
            let data = frame(wire, budget).await?;
            let left = budget - data.len() as u64;
            Ok(Some((data, (wire, left))))
        })
        .boxed();
        let mut body = Frames {
            frames,
            data: vec![],
            at: 0,
        };
        let left = {
            let mut decoded = reader(&mut body, budget);
            columns::read(&mut decoded, rows, limits, remaining, zone).await?;
            decoded.limit()
        };
        if body.at != body.data.len() {
            return Err(protocol("Trailing bytes in ClickHouse compressed block"));
        }
        left
    };
    // Charge at least the larger of wire and decoded sizes for each block.
    input.set_limit(left.min(input.limit()));
    Ok(())
}
