//! FastCGI record framing and name-value pair encoding.
//!
//! Implements the subset of the FastCGI protocol (version 1) needed by the responder role:
//! record headers, BEGIN/END request bodies, management values, and name-value pairs.

use std::io;

use bytes::{BufMut, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) const VERSION_1: u8 = 1;
pub(crate) const HEADER_LEN: usize = 8;
pub(crate) const MAX_CONTENT_LEN: usize = u16::MAX as usize;

// Record types.
pub(crate) const BEGIN_REQUEST: u8 = 1;
pub(crate) const ABORT_REQUEST: u8 = 2;
pub(crate) const END_REQUEST: u8 = 3;
pub(crate) const PARAMS: u8 = 4;
pub(crate) const STDIN: u8 = 5;
pub(crate) const STDOUT: u8 = 6;
pub(crate) const GET_VALUES: u8 = 9;
pub(crate) const GET_VALUES_RESULT: u8 = 10;
pub(crate) const UNKNOWN_TYPE: u8 = 11;

// Roles.
pub(crate) const ROLE_RESPONDER: u16 = 1;

// BEGIN_REQUEST flags.
pub(crate) const KEEP_CONN: u8 = 1;

// Protocol statuses.
pub(crate) const REQUEST_COMPLETE: u8 = 0;
pub(crate) const CANT_MPX_CONN: u8 = 1;
pub(crate) const UNKNOWN_ROLE: u8 = 3;

/// A single FastCGI record.
#[derive(Debug)]
pub(crate) struct Record {
    pub(crate) kind: u8,
    pub(crate) request_id: u16,
    pub(crate) content: Bytes,
}

/// Read one record, including its padding, from an async stream.
pub(crate) async fn read_record<R>(io: &mut R) -> io::Result<Record>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; HEADER_LEN];
    io.read_exact(&mut header).await?;

    if header[0] != VERSION_1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported FastCGI protocol version: {}", header[0]),
        ));
    }

    let kind = header[1];
    let request_id = u16::from_be_bytes([header[2], header[3]]);
    let content_len = u16::from_be_bytes([header[4], header[5]]) as usize;
    let padding_len = header[6] as usize;

    let mut buf = vec![0u8; content_len + padding_len];
    io.read_exact(&mut buf).await?;

    Ok(Record {
        kind,
        request_id,
        content: Bytes::copy_from_slice(&buf[..content_len]),
    })
}

/// Write a record, splitting content larger than 65535 bytes into multiple records.
///
/// An empty `content` writes a single zero-length record, which is used as a stream terminator.
pub(crate) async fn write_record<W>(
    io: &mut W,
    kind: u8,
    request_id: u16,
    content: &[u8],
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    if content.is_empty() {
        return write_record_chunk(io, kind, request_id, &[]).await;
    }

    for chunk in content.chunks(MAX_CONTENT_LEN) {
        write_record_chunk(io, kind, request_id, chunk).await?;
    }

    Ok(())
}

async fn write_record_chunk<W>(
    io: &mut W,
    kind: u8,
    request_id: u16,
    content: &[u8],
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    // Padding aligns each record to an 8-byte boundary.
    let padding_len = (HEADER_LEN - content.len() % HEADER_LEN) % HEADER_LEN;

    let mut buf = BytesMut::with_capacity(HEADER_LEN + content.len() + padding_len);
    buf.put_u8(VERSION_1);
    buf.put_u8(kind);
    buf.put_u16(request_id);
    buf.put_u16(content.len() as u16);
    buf.put_u8(padding_len as u8);
    buf.put_u8(0); // reserved
    buf.put_slice(content);
    buf.put_bytes(0, padding_len);

    io.write_all(&buf).await
}

/// Decode the role and flags from a BEGIN_REQUEST body.
pub(crate) fn decode_begin_request(content: &[u8]) -> io::Result<(u16, u8)> {
    if content.len() < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short FastCGI BEGIN_REQUEST record",
        ));
    }

    Ok((u16::from_be_bytes([content[0], content[1]]), content[2]))
}

/// Encode an END_REQUEST body.
pub(crate) fn encode_end_request(app_status: u32, protocol_status: u8) -> [u8; 8] {
    let mut body = [0u8; 8];
    body[..4].copy_from_slice(&app_status.to_be_bytes());
    body[4] = protocol_status;
    body
}

/// Decode a sequence of FastCGI name-value pairs.
pub(crate) fn decode_params(data: &[u8]) -> io::Result<Vec<(Bytes, Bytes)>> {
    let mut pairs = Vec::new();
    let mut pos = 0;

    while pos < data.len() {
        let (name_len, read) = decode_len(&data[pos..])?;
        pos += read;

        let (value_len, read) = decode_len(&data[pos..])?;
        pos += read;

        let end = pos
            .checked_add(name_len)
            .and_then(|end| end.checked_add(value_len))
            .ok_or_else(invalid_params)?;
        if end > data.len() {
            return Err(invalid_params());
        }

        let name = Bytes::copy_from_slice(&data[pos..pos + name_len]);
        let value = Bytes::copy_from_slice(&data[pos + name_len..end]);
        pairs.push((name, value));
        pos = end;
    }

    Ok(pairs)
}

/// Append one name-value pair in FastCGI's compact length encoding.
pub(crate) fn encode_pair(name: &[u8], value: &[u8], out: &mut BytesMut) {
    encode_len(name.len(), out);
    encode_len(value.len(), out);
    out.put_slice(name);
    out.put_slice(value);
}

fn decode_len(data: &[u8]) -> io::Result<(usize, usize)> {
    let first = *data.first().ok_or_else(invalid_params)?;

    if first & 0x80 == 0 {
        Ok((first as usize, 1))
    } else {
        let bytes = data.get(..4).ok_or_else(invalid_params)?;
        let len = u32::from_be_bytes([bytes[0] & 0x7f, bytes[1], bytes[2], bytes[3]]) as usize;
        Ok((len, 4))
    }
}

fn encode_len(len: usize, out: &mut BytesMut) {
    if len < 128 {
        out.put_u8(len as u8);
    } else {
        out.put_u32(len as u32 | 0x8000_0000);
    }
}

fn invalid_params() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "malformed FastCGI name-value pair",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_value_roundtrip() {
        let mut buf = BytesMut::new();
        encode_pair(b"FCGI_MAX_CONNS", b"1", &mut buf);
        encode_pair(
            b"LONG_NAME_THAT_NEEDS_FOUR_BYTE_LENGTH",
            &[b'x'; 1000],
            &mut buf,
        );

        let pairs = decode_params(&buf).unwrap();
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].0, b"FCGI_MAX_CONNS".as_slice());
        assert_eq!(pairs[0].1, b"1".as_slice());
        assert_eq!(
            pairs[1].0,
            b"LONG_NAME_THAT_NEEDS_FOUR_BYTE_LENGTH".as_slice()
        );
        assert_eq!(pairs[1].1.len(), 1000);
    }

    #[test]
    fn begin_request_and_end_request() {
        let mut body = [0u8; 8];
        body[..2].copy_from_slice(&ROLE_RESPONDER.to_be_bytes());
        body[2] = KEEP_CONN;

        assert_eq!(
            decode_begin_request(&body).unwrap(),
            (ROLE_RESPONDER, KEEP_CONN)
        );
        assert!(decode_begin_request(&body[..7]).is_err());

        let end = encode_end_request(0, REQUEST_COMPLETE);
        assert_eq!(&end[..4], &0u32.to_be_bytes());
        assert_eq!(end[4], REQUEST_COMPLETE);
    }
}
