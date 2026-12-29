//! Zero-copy FIX 4.4 parser and fixed-buffer ExecutionReport encoder.

/// ASCII SOH delimiter (`0x01`) used in FIX protocol messages.
pub const SOH: u8 = 0x01;

/// Price scale factor: 1 tick = 0.0001 currency units (fixed-point).
pub const PRICE_SCALE: i64 = 10_000;

/// Order side (FIX tag 54).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Buy (`54=1`).
    Buy,
    /// Sell (`54=2`).
    Sell,
}

impl Side {
    /// Returns the FIX tag 54 wire byte.
    #[inline]
    pub const fn as_fix_byte(self) -> u8 {
        match self {
            Side::Buy => b'1',
            Side::Sell => b'2',
        }
    }
}

/// FIX message type (tag 35).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgType {
    /// NewOrderSingle (`35=D`).
    NewOrderSingle,
    /// OrderCancelRequest (`35=F`).
    OrderCancelRequest,
    /// ExecutionReport (`35=8`).
    ExecutionReport,
}

/// Zero-copy parsed FIX 4.4 message borrowing slices directly from the wire buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixMessage<'a> {
    /// Message type (`35`).
    pub msg_type: MsgType,
    /// Client order ID (`11`).
    pub cl_ord_id: &'a [u8],
    /// Original client order ID for cancels (`41`).
    pub orig_cl_ord_id: Option<&'a [u8]>,
    /// Instrument symbol (`55`).
    pub symbol: &'a [u8],
    /// Order side (`54`).
    pub side: Side,
    /// Order quantity (`38`).
    pub qty: u64,
    /// Limit price in fixed-point ticks (`price * 10_000`, tag `44`).
    pub price_ticks: i64,
}

/// FIX 4.4 parsing errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixError {
    /// Message is too short or missing mandatory framing.
    MalformedFrame,
    /// `8=FIX.4.4` header is missing or invalid.
    InvalidBeginString,
    /// `9=BodyLength` does not match actual body byte length.
    BodyLengthMismatch,
    /// `10=CheckSum` does not match modulo-256 sum of preceding bytes.
    ChecksumMismatch,
    /// Unsupported or missing `35=MsgType`.
    UnsupportedMsgType,
    /// Mandatory field (`11`, `55`, `54`, `38`, `44`) missing or invalid.
    MissingOrInvalidField,
    /// Output buffer is too small for encoding.
    BufferTooSmall,
}

/// Computes the FIX modulo-256 checksum over a byte slice.
#[inline]
pub fn compute_checksum(bytes: &[u8]) -> u8 {
    let mut sum: u32 = 0;
    for &b in bytes {
        sum = sum.wrapping_add(b as u32);
    }
    (sum & 0xFF) as u8
}

/// Parses an unsigned integer from ASCII digits without allocation.
#[inline]
fn parse_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(acc)
}

/// Parses a decimal price into fixed-point ticks (`PRICE_SCALE = 10_000`).
#[inline]
pub fn parse_price_ticks(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let mut int_part: i64 = 0;
    let mut frac_part: i64 = 0;
    let mut frac_digits: u32 = 0;
    let mut seen_dot = false;

    for &b in bytes {
        if b == b'.' {
            if seen_dot {
                return None;
            }
            seen_dot = true;
            continue;
        }
        if !b.is_ascii_digit() {
            return None;
        }
        let d = (b - b'0') as i64;
        if !seen_dot {
            int_part = int_part.checked_mul(10)?.checked_add(d)?;
        } else if frac_digits < 4 {
            frac_part = frac_part * 10 + d;
            frac_digits += 1;
        }
    }
    while frac_digits < 4 {
        frac_part *= 10;
        frac_digits += 1;
    }
    int_part.checked_mul(PRICE_SCALE)?.checked_add(frac_part)
}

/// Zero-copy parses a complete FIX 4.4 frame, validating header, body length, and checksum.
pub fn parse_fix_message(raw: &[u8]) -> Result<FixMessage<'_>, FixError> {
    const HEADER: &[u8] = b"8=FIX.4.4\x019=";
    if raw.len() < HEADER.len() + 8 || !raw.starts_with(HEADER) {
        return Err(FixError::InvalidBeginString);
    }

    // Locate SOH after tag 9=BodyLength
    let body_len_start = HEADER.len();
    let mut body_len_end = body_len_start;
    while body_len_end < raw.len() && raw[body_len_end] != SOH {
        body_len_end += 1;
    }
    if body_len_end >= raw.len() {
        return Err(FixError::MalformedFrame);
    }
    let declared_body_len =
        parse_u64(&raw[body_len_start..body_len_end]).ok_or(FixError::MalformedFrame)? as usize;

    let body_start = body_len_end + 1;
    let checksum_tag_start = body_start
        .checked_add(declared_body_len)
        .ok_or(FixError::BodyLengthMismatch)?;

    // Checksum field is exactly "10=XYZ\x01" (7 bytes)
    if checksum_tag_start + 7 != raw.len()
        || &raw[checksum_tag_start..checksum_tag_start + 3] != b"10="
        || raw[raw.len() - 1] != SOH
    {
        return Err(FixError::BodyLengthMismatch);
    }

    let declared_cs = parse_u64(&raw[checksum_tag_start + 3..checksum_tag_start + 6])
        .ok_or(FixError::ChecksumMismatch)?;
    let actual_cs = compute_checksum(&raw[..checksum_tag_start]) as u64;
    if declared_cs != actual_cs {
        return Err(FixError::ChecksumMismatch);
    }

    let body = &raw[body_start..checksum_tag_start];
    let mut msg_type: Option<MsgType> = None;
    let mut cl_ord_id: Option<&[u8]> = None;
    let mut orig_cl_ord_id: Option<&[u8]> = None;
    let mut symbol: Option<&[u8]> = None;
    let mut side: Option<Side> = None;
    let mut qty: Option<u64> = None;
    let mut price_ticks: Option<i64> = None;

    let mut pos = 0;
    while pos < body.len() {
        let eq = body[pos..]
            .iter()
            .position(|&b| b == b'=')
            .ok_or(FixError::MalformedFrame)?
            + pos;
        let soh = body[eq + 1..]
            .iter()
            .position(|&b| b == SOH)
            .ok_or(FixError::MalformedFrame)?
            + eq
            + 1;
        let tag = parse_u64(&body[pos..eq]).ok_or(FixError::MalformedFrame)?;
        let val = &body[eq + 1..soh];

        match tag {
            35 => {
                msg_type = match val {
                    b"D" => Some(MsgType::NewOrderSingle),
                    b"F" => Some(MsgType::OrderCancelRequest),
                    b"8" => Some(MsgType::ExecutionReport),
                    _ => return Err(FixError::UnsupportedMsgType),
                };
            }
            11 => cl_ord_id = Some(val),
            41 => orig_cl_ord_id = Some(val),
            55 => symbol = Some(val),
            54 => {
                side = match val {
                    b"1" => Some(Side::Buy),
                    b"2" => Some(Side::Sell),
                    _ => return Err(FixError::MissingOrInvalidField),
                };
            }
            38 => qty = Some(parse_u64(val).ok_or(FixError::MissingOrInvalidField)?),
            44 => {
                price_ticks = Some(parse_price_ticks(val).ok_or(FixError::MissingOrInvalidField)?)
            }
            _ => {}
        }
        pos = soh + 1;
    }

    let msg_type = msg_type.ok_or(FixError::UnsupportedMsgType)?;
    let cl_ord_id = cl_ord_id.ok_or(FixError::MissingOrInvalidField)?;
    let symbol = symbol.ok_or(FixError::MissingOrInvalidField)?;
    let side = side.ok_or(FixError::MissingOrInvalidField)?;

    let (qty, price_ticks) = match msg_type {
        MsgType::NewOrderSingle => (
            qty.ok_or(FixError::MissingOrInvalidField)?,
            price_ticks.ok_or(FixError::MissingOrInvalidField)?,
        ),
        MsgType::OrderCancelRequest => (qty.unwrap_or(0), price_ticks.unwrap_or(0)),
        MsgType::ExecutionReport => (qty.unwrap_or(0), price_ticks.unwrap_or(0)),
    };

    Ok(FixMessage {
        msg_type,
        cl_ord_id,
        orig_cl_ord_id,
        symbol,
        side,
        qty,
        price_ticks,
    })
}

/// Writes an unsigned integer in ASCII into `out` at `idx`.
#[inline]
fn write_u64(out: &mut [u8], idx: &mut usize, mut val: u64) -> Result<(), FixError> {
    let mut tmp = [0u8; 20];
    let mut n = 0;
    if val == 0 {
        tmp[0] = b'0';
        n = 1;
    } else {
        while val > 0 {
            tmp[n] = b'0' + (val % 10) as u8;
            val /= 10;
            n += 1;
        }
    }
    if *idx + n > out.len() {
        return Err(FixError::BufferTooSmall);
    }
    for i in 0..n {
        out[*idx + i] = tmp[n - 1 - i];
    }
    *idx += n;
    Ok(())
}

#[inline]
fn write_bytes(out: &mut [u8], idx: &mut usize, data: &[u8]) -> Result<(), FixError> {
    if *idx + data.len() > out.len() {
        return Err(FixError::BufferTooSmall);
    }
    out[*idx..*idx + data.len()].copy_from_slice(data);
    *idx += data.len();
    Ok(())
}

#[inline]
fn write_price_ticks(out: &mut [u8], idx: &mut usize, ticks: i64) -> Result<(), FixError> {
    let abs_ticks = ticks.unsigned_abs();
    let int_part = abs_ticks / (PRICE_SCALE as u64);
    let frac_part = abs_ticks % (PRICE_SCALE as u64);
    if ticks < 0 {
        write_bytes(out, idx, b"-")?;
    }
    write_u64(out, idx, int_part)?;
    write_bytes(out, idx, b".")?;
    if *idx + 4 > out.len() {
        return Err(FixError::BufferTooSmall);
    }
    out[*idx] = b'0' + ((frac_part / 1000) % 10) as u8;
    out[*idx + 1] = b'0' + ((frac_part / 100) % 10) as u8;
    out[*idx + 2] = b'0' + ((frac_part / 10) % 10) as u8;
    out[*idx + 3] = b'0' + (frac_part % 10) as u8;
    *idx += 4;
    Ok(())
}

/// Zero-allocation encoder for FIX 4.4 `NewOrderSingle (35=D)` (useful for tests & benchmarks).
pub fn encode_new_order_single(
    out: &mut [u8],
    cl_ord_id: &[u8],
    symbol: &[u8],
    side: Side,
    qty: u64,
    price_ticks: i64,
) -> Result<usize, FixError> {
    let mut body = [0u8; 256];
    let mut b_idx = 0;
    write_bytes(&mut body, &mut b_idx, b"35=D\x0111=")?;
    write_bytes(&mut body, &mut b_idx, cl_ord_id)?;
    write_bytes(&mut body, &mut b_idx, b"\x0155=")?;
    write_bytes(&mut body, &mut b_idx, symbol)?;
    write_bytes(&mut body, &mut b_idx, b"\x0154=")?;
    write_bytes(&mut body, &mut b_idx, &[side.as_fix_byte()])?;
    write_bytes(&mut body, &mut b_idx, b"\x0138=")?;
    write_u64(&mut body, &mut b_idx, qty)?;
    write_bytes(&mut body, &mut b_idx, b"\x0144=")?;
    write_price_ticks(&mut body, &mut b_idx, price_ticks)?;
    write_bytes(&mut body, &mut b_idx, b"\x01")?;

    finalize_fix_frame(out, &body[..b_idx])
}

/// Zero-allocation encoder for FIX 4.4 `OrderCancelRequest (35=F)`.
pub fn encode_cancel_request(
    out: &mut [u8],
    cl_ord_id: &[u8],
    orig_cl_ord_id: &[u8],
    symbol: &[u8],
    side: Side,
) -> Result<usize, FixError> {
    let mut body = [0u8; 256];
    let mut b_idx = 0;
    write_bytes(&mut body, &mut b_idx, b"35=F\x0111=")?;
    write_bytes(&mut body, &mut b_idx, cl_ord_id)?;
    write_bytes(&mut body, &mut b_idx, b"\x0141=")?;
    write_bytes(&mut body, &mut b_idx, orig_cl_ord_id)?;
    write_bytes(&mut body, &mut b_idx, b"\x0155=")?;
    write_bytes(&mut body, &mut b_idx, symbol)?;
    write_bytes(&mut body, &mut b_idx, b"\x0154=")?;
    write_bytes(&mut body, &mut b_idx, &[side.as_fix_byte()])?;
    write_bytes(&mut body, &mut b_idx, b"\x01")?;

    finalize_fix_frame(out, &body[..b_idx])
}

/// Zero-allocation encoder for FIX 4.4 `ExecutionReport (35=8)`.
#[allow(clippy::too_many_arguments)]
pub fn encode_execution_report(
    out: &mut [u8],
    order_id: u64,
    cl_ord_id: &[u8],
    symbol: &[u8],
    side: Side,
    qty: u64,
    price_ticks: i64,
    accepted: bool,
    reject_code: Option<u64>,
) -> Result<usize, FixError> {
    let mut body = [0u8; 256];
    let mut b_idx = 0;
    let status_byte = if accepted { b'0' } else { b'8' };

    write_bytes(&mut body, &mut b_idx, b"35=8\x0137=")?;
    write_u64(&mut body, &mut b_idx, order_id)?;
    write_bytes(&mut body, &mut b_idx, b"\x0111=")?;
    write_bytes(&mut body, &mut b_idx, cl_ord_id)?;
    write_bytes(&mut body, &mut b_idx, b"\x01150=")?;
    write_bytes(&mut body, &mut b_idx, &[status_byte])?;
    write_bytes(&mut body, &mut b_idx, b"\x0139=")?;
    write_bytes(&mut body, &mut b_idx, &[status_byte])?;
    write_bytes(&mut body, &mut b_idx, b"\x0155=")?;
    write_bytes(&mut body, &mut b_idx, symbol)?;
    write_bytes(&mut body, &mut b_idx, b"\x0154=")?;
    write_bytes(&mut body, &mut b_idx, &[side.as_fix_byte()])?;
    write_bytes(&mut body, &mut b_idx, b"\x0138=")?;
    write_u64(&mut body, &mut b_idx, qty)?;
    write_bytes(&mut body, &mut b_idx, b"\x0144=")?;
    write_price_ticks(&mut body, &mut b_idx, price_ticks)?;
    if let Some(code) = reject_code {
        write_bytes(&mut body, &mut b_idx, b"\x01103=")?;
        write_u64(&mut body, &mut b_idx, code)?;
    }
    write_bytes(&mut body, &mut b_idx, b"\x01")?;

    finalize_fix_frame(out, &body[..b_idx])
}

#[inline]
fn finalize_fix_frame(out: &mut [u8], body: &[u8]) -> Result<usize, FixError> {
    let mut idx = 0;
    write_bytes(out, &mut idx, b"8=FIX.4.4\x019=")?;
    write_u64(out, &mut idx, body.len() as u64)?;
    write_bytes(out, &mut idx, b"\x01")?;
    write_bytes(out, &mut idx, body)?;

    let cs = compute_checksum(&out[..idx]);
    if idx + 7 > out.len() {
        return Err(FixError::BufferTooSmall);
    }
    out[idx] = b'1';
    out[idx + 1] = b'0';
    out[idx + 2] = b'=';
    out[idx + 3] = b'0' + (cs / 100);
    out[idx + 4] = b'0' + ((cs / 10) % 10);
    out[idx + 5] = b'0' + (cs % 10);
    out[idx + 6] = SOH;
    idx += 7;
    Ok(idx)
}
