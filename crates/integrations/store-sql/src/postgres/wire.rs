use crate::postgres::{DatabaseError, PgError};
use nanocode_durability_core::{SqlParam, SqlRow};
use std::ops::Range;

pub(super) const PROTOCOL_VERSION: i32 = 196_608;
pub(super) const SSL_REQUEST: i32 = 80_877_103;
const CANCEL_REQUEST: i32 = 80_877_102;
pub(super) const TEXT_OID: u32 = 25;
const INT8_OID: u32 = 20;
const BYTEA_OID: u32 = 17;
const BYTEA_ARRAY_OID: u32 = 1001;
const ARRAY_DIMENSIONS: i32 = 1;
const ARRAY_FIELDS: usize = 3;
const DIMENSION_FIELDS: usize = 2;
const ARRAY_LOWER_BOUND: i32 = 1;
const ARRAY_WITHOUT_NULLS: i32 = 0;
const MESSAGE_BYTES_MAX: usize = 0x3fff_ffff;
const LENGTH_BYTES: usize = 4;
pub(super) const HEADER_BYTES: usize = 1 + LENGTH_BYTES;
pub(super) const READ_BUFFER_BYTES: usize = 8192;
const STACK_PARAMS: usize = 16;
pub(super) const STACK_COLUMNS: usize = 16;
const TEXT_FORMAT: i16 = 0;
const BINARY_FORMAT: i16 = 1;
pub(super) const NULL_LENGTH: i32 = -1;

pub(super) mod tag {
    pub const AUTHENTICATION: u8 = b'R';
    pub const BACKEND_KEY: u8 = b'K';
    pub const BIND: u8 = b'B';
    pub const BIND_COMPLETE: u8 = b'2';
    pub const CLOSE_COMPLETE: u8 = b'3';
    pub const COMMAND_COMPLETE: u8 = b'C';
    pub const DATA_ROW: u8 = b'D';
    pub const DESCRIBE: u8 = b'D';
    pub const EMPTY_QUERY: u8 = b'I';
    pub const ERROR: u8 = b'E';
    pub const EXECUTE: u8 = b'E';
    pub const NO_DATA: u8 = b'n';
    pub const NOTICE: u8 = b'N';
    pub const NOTIFICATION: u8 = b'A';
    pub const PARAMETER_DESCRIPTION: u8 = b't';
    pub const PARAMETER_STATUS: u8 = b'S';
    pub const PARSE: u8 = b'P';
    pub const PARSE_COMPLETE: u8 = b'1';
    pub const PASSWORD: u8 = b'p';
    pub const PORTAL_SUSPENDED: u8 = b's';
    pub const QUERY: u8 = b'Q';
    pub const READY: u8 = b'Z';
    pub const ROW_DESCRIPTION: u8 = b'T';
    pub const SYNC: u8 = b'S';
    pub const TERMINATE: u8 = b'X';
}

fn frame(out: &mut Vec<u8>, tag: Option<u8>, body: impl FnOnce(&mut Vec<u8>)) {
    if let Some(tag) = tag {
        out.push(tag);
    }
    let at = out.len();
    out.extend_from_slice(&[0; LENGTH_BYTES]);
    body(out);
    let length =
        i32::try_from(out.len() - at).expect("a frontend message fits the protocol's length");
    out[at..at + LENGTH_BYTES].copy_from_slice(&length.to_be_bytes());
}

fn checked(text: &str) -> Result<&str, PgError> {
    if text.contains('\0') {
        return Err(PgError::Configuration(format!(
            "{text:?} holds a NUL byte, which the Postgres protocol cannot carry in a name or statement"
        )));
    }
    Ok(text)
}

fn cstr(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(text.as_bytes());
    out.push(0);
}

fn count(length: usize, what: &str) -> Result<i16, PgError> {
    i16::try_from(length).map_err(|_| {
        PgError::Configuration(format!(
            "{length} {what} exceed the Postgres protocol's {}",
            i16::MAX
        ))
    })
}

fn length(bytes: usize) -> Result<i32, PgError> {
    i32::try_from(bytes).map_err(|_| {
        PgError::Configuration(format!(
            "a {bytes}-byte value exceeds the Postgres protocol's length"
        ))
    })
}

pub(super) fn ssl_request(out: &mut Vec<u8>) {
    frame(out, None, |out| {
        out.extend_from_slice(&SSL_REQUEST.to_be_bytes())
    });
}

pub(super) fn cancel_request(out: &mut Vec<u8>, process_id: u32, secret: &[u8]) {
    frame(out, None, |out| {
        out.extend_from_slice(&CANCEL_REQUEST.to_be_bytes());
        out.extend_from_slice(&process_id.to_be_bytes());
        out.extend_from_slice(secret);
    });
}

pub(super) fn startup(out: &mut Vec<u8>, parameters: &[(&str, &str)]) -> Result<(), PgError> {
    for (name, value) in parameters {
        checked(name)?;
        checked(value)?;
    }
    frame(out, None, |out| {
        out.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        for (name, value) in parameters {
            cstr(out, name);
            cstr(out, value);
        }
        out.push(0);
    });
    Ok(())
}

pub(super) fn password(out: &mut Vec<u8>, password: &str) -> Result<(), PgError> {
    checked(password)?;
    frame(out, Some(tag::PASSWORD), |out| cstr(out, password));
    Ok(())
}

pub(super) fn sasl_initial(out: &mut Vec<u8>, mechanism: &str, data: &[u8]) -> Result<(), PgError> {
    let data_length = length(data.len())?;
    frame(out, Some(tag::PASSWORD), |out| {
        cstr(out, mechanism);
        out.extend_from_slice(&data_length.to_be_bytes());
        out.extend_from_slice(data);
    });
    Ok(())
}

pub(super) fn sasl_response(out: &mut Vec<u8>, data: &[u8]) {
    frame(out, Some(tag::PASSWORD), |out| out.extend_from_slice(data));
}

pub(super) fn query(out: &mut Vec<u8>, sql: &str) -> Result<(), PgError> {
    checked(sql)?;
    frame(out, Some(tag::QUERY), |out| cstr(out, sql));
    Ok(())
}

pub(super) fn parse(
    out: &mut Vec<u8>,
    name: &str,
    sql: &str,
    types: impl ExactSizeIterator<Item = u32>,
) -> Result<(), PgError> {
    checked(sql)?;
    let declared = count(types.len(), "parameters")?;
    frame(out, Some(tag::PARSE), |out| {
        cstr(out, name);
        cstr(out, sql);
        out.extend_from_slice(&declared.to_be_bytes());
        for oid in types {
            out.extend_from_slice(&oid.to_be_bytes());
        }
    });
    Ok(())
}

pub(super) const fn oid(param: &SqlParam<'_>) -> u32 {
    match param {
        SqlParam::Text(_) => TEXT_OID,
        SqlParam::Int(_) => INT8_OID,
        SqlParam::Bytes(_) => BYTEA_OID,
        SqlParam::BytesArray(_) => BYTEA_ARRAY_OID,
    }
}

const fn format(param: &SqlParam<'_>) -> i16 {
    match param {
        SqlParam::Text(_) => TEXT_FORMAT,
        SqlParam::Int(_) | SqlParam::Bytes(_) | SqlParam::BytesArray(_) => BINARY_FORMAT,
    }
}

fn encoded_length(param: &SqlParam<'_>) -> Result<i32, PgError> {
    match param {
        SqlParam::Text(text) => length(text.len()),
        SqlParam::Int(_) => length(size_of::<i64>()),
        SqlParam::Bytes(bytes) => length(bytes.len()),
        SqlParam::BytesArray(values) => {
            let fields = ARRAY_FIELDS + DIMENSION_FIELDS * usize::from(!values.is_empty());
            length(values.iter().fold(fields * LENGTH_BYTES, |total, value| {
                total.saturating_add(LENGTH_BYTES.saturating_add(value.len()))
            }))
        }
    }
}

fn encode(out: &mut Vec<u8>, param: &SqlParam<'_>) {
    match param {
        SqlParam::Text(text) => out.extend_from_slice(text.as_bytes()),
        SqlParam::Int(value) => out.extend_from_slice(&value.to_be_bytes()),
        SqlParam::Bytes(bytes) => out.extend_from_slice(bytes),
        SqlParam::BytesArray(values) => {
            let dimensions = if values.is_empty() {
                0
            } else {
                ARRAY_DIMENSIONS
            };
            out.extend_from_slice(&dimensions.to_be_bytes());
            out.extend_from_slice(&ARRAY_WITHOUT_NULLS.to_be_bytes());
            out.extend_from_slice(&BYTEA_OID.to_be_bytes());
            if !values.is_empty() {
                let elements = i32::try_from(values.len()).expect("checked by encoded_length");
                out.extend_from_slice(&elements.to_be_bytes());
                out.extend_from_slice(&ARRAY_LOWER_BOUND.to_be_bytes());
            }
            for value in *values {
                let bytes = i32::try_from(value.len()).expect("checked by encoded_length");
                out.extend_from_slice(&bytes.to_be_bytes());
                out.extend_from_slice(value);
            }
        }
    }
}

pub(super) fn bind_typed(
    out: &mut Vec<u8>,
    statement: &str,
    parameters: &[SqlParam<'_>],
) -> Result<(), PgError> {
    let declared = count(parameters.len(), "parameters")?;
    let mut inline = [0_i32; STACK_PARAMS];
    let mut overflow = Vec::new();
    let lengths: &[i32] = if parameters.len() <= STACK_PARAMS {
        for (slot, parameter) in inline.iter_mut().zip(parameters) {
            *slot = encoded_length(parameter)?;
        }
        &inline[..parameters.len()]
    } else {
        overflow.reserve_exact(parameters.len());
        for parameter in parameters {
            overflow.push(encoded_length(parameter)?);
        }
        &overflow
    };
    frame(out, Some(tag::BIND), |out| {
        cstr(out, "");
        cstr(out, statement);
        out.extend_from_slice(&declared.to_be_bytes());
        for parameter in parameters {
            out.extend_from_slice(&format(parameter).to_be_bytes());
        }
        out.extend_from_slice(&declared.to_be_bytes());
        for (parameter, &bytes) in parameters.iter().zip(lengths) {
            out.extend_from_slice(&bytes.to_be_bytes());
            encode(out, parameter);
        }
        out.extend_from_slice(&1_i16.to_be_bytes());
        out.extend_from_slice(&BINARY_FORMAT.to_be_bytes());
    });
    Ok(())
}

pub(super) fn bind(out: &mut Vec<u8>, statement: &str, parameters: &[&str]) -> Result<(), PgError> {
    let declared = count(parameters.len(), "parameters")?;
    for parameter in parameters {
        length(parameter.len())?;
    }
    frame(out, Some(tag::BIND), |out| {
        cstr(out, "");
        cstr(out, statement);
        out.extend_from_slice(&1_i16.to_be_bytes());
        out.extend_from_slice(&TEXT_FORMAT.to_be_bytes());
        out.extend_from_slice(&declared.to_be_bytes());
        for parameter in parameters {
            let bytes = i32::try_from(parameter.len()).expect("checked above");
            out.extend_from_slice(&bytes.to_be_bytes());
            out.extend_from_slice(parameter.as_bytes());
        }
        out.extend_from_slice(&1_i16.to_be_bytes());
        out.extend_from_slice(&TEXT_FORMAT.to_be_bytes());
    });
    Ok(())
}

pub(super) fn describe_portal(out: &mut Vec<u8>) {
    frame(out, Some(tag::DESCRIBE), |out| {
        out.push(b'P');
        cstr(out, "");
    });
}

pub(super) fn execute(out: &mut Vec<u8>) {
    execute_limit(out, 0);
}

pub(super) fn execute_limit(out: &mut Vec<u8>, max_rows: i32) {
    frame(out, Some(tag::EXECUTE), |out| {
        cstr(out, "");
        out.extend_from_slice(&max_rows.to_be_bytes());
    });
}

pub(super) fn sync(out: &mut Vec<u8>) {
    frame(out, Some(tag::SYNC), |_| {});
}

pub(super) fn terminate(out: &mut Vec<u8>) {
    frame(out, Some(tag::TERMINATE), |_| {});
}

pub(super) struct Inbox {
    bytes: Vec<u8>,
    start: usize,
    end: usize,
}

impl Inbox {
    pub(super) fn new() -> Self {
        Self {
            bytes: vec![0; READ_BUFFER_BYTES],
            start: 0,
            end: 0,
        }
    }

    /// The tag and body length of the message whose header the inbox holds.
    fn header(&self) -> Result<Option<(u8, usize)>, PgError> {
        let available = &self.bytes[self.start..self.end];
        let Some(header) = available.get(..HEADER_BYTES) else {
            return Ok(None);
        };
        let tag = header[0];
        let declared = i32::from_be_bytes(header[1..].try_into().expect("four length bytes"));
        let body = usize::try_from(declared)
            .ok()
            .and_then(|declared| declared.checked_sub(LENGTH_BYTES))
            .filter(|&body| body <= MESSAGE_BYTES_MAX)
            .ok_or_else(|| {
                PgError::Protocol(format!(
                    "message {:?} declares length {declared}",
                    tag as char
                ))
            })?;
        Ok(Some((tag, body)))
    }

    pub(super) fn next(&mut self) -> Result<Option<(u8, Range<usize>)>, PgError> {
        let Some((tag, body)) = self.header()? else {
            return Ok(None);
        };
        if self.end - self.start < HEADER_BYTES + body {
            return Ok(None);
        }
        let begin = self.start + HEADER_BYTES;
        self.start = begin + body;
        Ok(Some((tag, begin..begin + body)))
    }

    pub(super) fn body(&self, range: Range<usize>) -> Body<'_> {
        Body(&self.bytes[range])
    }

    pub(super) fn room(&mut self) -> &mut [u8] {
        if self.start > 0 {
            self.bytes.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        if self.end == self.bytes.len() {
            let message = self
                .bytes
                .get(1..HEADER_BYTES)
                .map(|length| i32::from_be_bytes(length.try_into().expect("four length bytes")))
                .and_then(|declared| usize::try_from(declared).ok())
                .map_or(0, |declared| declared + 1);
            self.bytes
                .resize(message.max(self.end + READ_BUFFER_BYTES), 0);
        }
        &mut self.bytes[self.end..]
    }

    /// The body length of a data row too large for the base read buffer whose header is next and
    /// whose body the inbox does not hold whole: a call reads it column by column into its own
    /// allocations instead of growing the inbox to hold it.
    pub(super) fn large_row(&self) -> Result<Option<usize>, PgError> {
        if crate::postgres::sim::rows_buffered() {
            return Ok(None);
        }
        Ok(self.header()?.and_then(|(tag, body)| {
            (tag == tag::DATA_ROW
                && HEADER_BYTES + body > READ_BUFFER_BYTES
                && self.end - self.start < HEADER_BYTES + body)
                .then_some(body)
        }))
    }

    pub(super) const fn available(&self) -> usize {
        self.end - self.start
    }

    /// The next bytes the inbox holds, consumed.
    pub(super) fn split(&mut self, bytes: usize) -> &[u8] {
        assert!(
            bytes <= self.available(),
            "an inbox splits only the bytes it holds"
        );
        let start = self.start;
        self.start += bytes;
        &self.bytes[start..self.start]
    }

    pub(super) const fn filled(&mut self, read: usize) {
        self.end += read;
    }

    pub(super) fn shrink_if_idle(&mut self) {
        if self.start == self.end && self.bytes.capacity() > READ_BUFFER_BYTES {
            self.bytes = vec![0; READ_BUFFER_BYTES];
            self.start = 0;
            self.end = 0;
        }
    }
}

pub(super) struct Body<'a>(&'a [u8]);

impl<'a> Body<'a> {
    fn take(&mut self, bytes: usize) -> Result<&'a [u8], PgError> {
        if self.0.len() < bytes {
            return Err(PgError::Protocol(format!(
                "a message ended {} bytes short",
                bytes - self.0.len()
            )));
        }
        let (taken, rest) = self.0.split_at(bytes);
        self.0 = rest;
        Ok(taken)
    }

    pub(super) fn byte(&mut self) -> Result<u8, PgError> {
        Ok(self.take(1)?[0])
    }

    pub(super) fn i16(&mut self) -> Result<i16, PgError> {
        Ok(i16::from_be_bytes(
            self.take(2)?.try_into().expect("two bytes"),
        ))
    }

    pub(super) fn i32(&mut self) -> Result<i32, PgError> {
        Ok(i32::from_be_bytes(
            self.take(LENGTH_BYTES)?.try_into().expect("four bytes"),
        ))
    }

    pub(super) fn cstr(&mut self) -> Result<&'a str, PgError> {
        let end = self
            .0
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| PgError::Protocol("a string without its NUL end".to_owned()))?;
        let text = self.take(end)?;
        self.take(1)?;
        std::str::from_utf8(text)
            .map_err(|_| PgError::Protocol("a string that is not UTF-8".to_owned()))
    }

    pub(super) const fn rest(&self) -> &'a [u8] {
        self.0
    }

    pub(super) fn row_description(mut self) -> Result<Vec<String>, PgError> {
        let count = usize::try_from(self.i16()?).map_err(|_| {
            PgError::Protocol("a row description with a negative column count".to_owned())
        })?;
        let mut names = Vec::with_capacity(count);
        for _ in 0..count {
            let name = self.cstr()?.to_owned();
            let _ = self.take(18)?;
            names.push(name);
        }
        Ok(names)
    }

    pub(super) fn row(mut self) -> Result<SqlRow, PgError> {
        let columns = usize::try_from(self.i16()?)
            .map_err(|_| PgError::Protocol("a data row with a negative column count".to_owned()))?;
        let mut row = Vec::with_capacity(columns);
        for _ in 0..columns {
            let declared = self.i32()?;
            if declared == NULL_LENGTH {
                row.push(None);
                continue;
            }
            let bytes = usize::try_from(declared)
                .map_err(|_| PgError::Protocol(format!("a column of length {declared}")))?;
            let value = std::str::from_utf8(self.take(bytes)?)
                .map_err(|_| PgError::Protocol("a text column that is not UTF-8".to_owned()))?;
            row.push(Some(value.to_owned()));
        }
        Ok(row)
    }

    pub(super) fn visit_columns<R>(
        mut self,
        visit: impl FnOnce(&[Option<&'a [u8]>]) -> R,
    ) -> Result<R, PgError> {
        let columns = usize::try_from(self.i16()?)
            .map_err(|_| PgError::Protocol("a data row with a negative column count".to_owned()))?;
        if columns <= STACK_COLUMNS {
            let mut inline: [Option<&'a [u8]>; STACK_COLUMNS] = [None; STACK_COLUMNS];
            for slot in inline.iter_mut().take(columns) {
                let declared = self.i32()?;
                if declared == NULL_LENGTH {
                    continue;
                }
                let bytes = usize::try_from(declared)
                    .map_err(|_| PgError::Protocol(format!("a column of length {declared}")))?;
                *slot = Some(self.take(bytes)?);
            }
            return Ok(visit(&inline[..columns]));
        }
        let mut row = Vec::with_capacity(columns);
        for _ in 0..columns {
            let declared = self.i32()?;
            if declared == NULL_LENGTH {
                row.push(None);
                continue;
            }
            let bytes = usize::try_from(declared)
                .map_err(|_| PgError::Protocol(format!("a column of length {declared}")))?;
            row.push(Some(self.take(bytes)?));
        }
        Ok(visit(&row))
    }

    pub(super) fn error(mut self) -> Result<DatabaseError, PgError> {
        let mut error = DatabaseError::default();
        loop {
            let field = self.byte()?;
            if field == 0 {
                return Ok(error);
            }
            let value = self.cstr()?;
            match field {
                b'V' => value.clone_into(&mut error.severity),
                b'S' if error.severity.is_empty() => value.clone_into(&mut error.severity),
                b'C' => value.clone_into(&mut error.code),
                b'M' => value.clone_into(&mut error.message),
                b'D' => error.detail = Some(value.to_owned()),
                b'H' => error.hint = Some(value.to_owned()),
                _ => {}
            }
        }
    }
}
