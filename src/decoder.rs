use alloy_primitives::{Address, B256, keccak256};
use thiserror::Error;

const L2_BATCH: u8 = 3;
const L2_SIGNED_TX: u8 = 4;
const MAX_NESTING: usize = 8;
const MAX_BATCH_TRANSACTIONS: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedTx {
    pub tx_type: u8,
    pub hash: B256,
    pub to: Option<Address>,
    pub nonce: u64,
    pub gas_limit: u64,
    pub value: alloy_primitives::U256,
    pub data: Vec<u8>,
    pub raw: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("empty transaction")]
    EmptyTransaction,
    #[error("unsupported transaction type {0}")]
    UnsupportedTransactionType(u8),
    #[error("malformed RLP: {0}")]
    MalformedRlp(&'static str),
    #[error("malformed transaction fields")]
    MalformedTransaction,
    #[error("malformed Nitro batch")]
    MalformedBatch,
    #[error("nested Nitro batch exceeds safety limit")]
    ExcessiveNesting,
}

#[derive(Clone, Copy, Debug)]
struct Item {
    payload_start: usize,
    payload_end: usize,
}

pub fn decode_l2_message(payload: &[u8]) -> Result<Vec<DecodedTx>, DecodeError> {
    let mut out = Vec::new();
    decode_l2_inner(payload, 0, &mut out)?;
    Ok(out)
}

fn decode_l2_inner(
    payload: &[u8],
    depth: usize,
    out: &mut Vec<DecodedTx>,
) -> Result<(), DecodeError> {
    if depth > MAX_NESTING {
        return Err(DecodeError::ExcessiveNesting);
    }
    let Some((&kind, body)) = payload.split_first() else {
        return Ok(());
    };
    match kind {
        L2_SIGNED_TX => {
            if out.len() >= MAX_BATCH_TRANSACTIONS {
                return Err(DecodeError::MalformedBatch);
            }
            out.push(decode_transaction(body)?);
        }
        L2_BATCH => {
            let mut offset = 0;
            while offset < body.len() {
                if body.len() - offset < 8 {
                    return Err(DecodeError::MalformedBatch);
                }
                let length = usize::try_from(u64::from_be_bytes(
                    body[offset..offset + 8]
                        .try_into()
                        .map_err(|_| DecodeError::MalformedBatch)?,
                ))
                .map_err(|_| DecodeError::MalformedBatch)?;
                offset += 8;
                if length == 0 || length > body.len() - offset {
                    return Err(DecodeError::MalformedBatch);
                }
                decode_l2_inner(&body[offset..offset + length], depth + 1, out)?;
                offset += length;
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn decode_transaction(raw: &[u8]) -> Result<DecodedTx, DecodeError> {
    let Some(&head) = raw.first() else {
        return Err(DecodeError::EmptyTransaction);
    };
    let (tx_type, body) = if head < 0x80 {
        (head, &raw[1..])
    } else {
        (0, raw)
    };
    let layout = match tx_type {
        0 => (0, 2, 3, 4, 5),
        1 => (1, 3, 4, 5, 6),
        2..=4 => (1, 4, 5, 6, 7),
        other => return Err(DecodeError::UnsupportedTransactionType(other)),
    };
    let fields = scan_list(body)?;
    let max_index = layout.4;
    if fields.len() <= max_index || fields.len() < max_index + 4 {
        return Err(DecodeError::MalformedTransaction);
    }

    let to_bytes = payload(body, fields[layout.2]);
    let to = match to_bytes.len() {
        0 => None,
        20 => Some(Address::from_slice(to_bytes)),
        _ => return Err(DecodeError::MalformedTransaction),
    };
    let nonce = uint_u64(payload(body, fields[layout.0]))?;
    let gas_limit = uint_u64(payload(body, fields[layout.1]))?;
    let value_bytes = payload(body, fields[layout.3]);
    if value_bytes.len() > 32 {
        return Err(DecodeError::MalformedTransaction);
    }
    let value = alloy_primitives::U256::from_be_slice(value_bytes);

    Ok(DecodedTx {
        tx_type,
        hash: keccak256(raw),
        to,
        nonce,
        gas_limit,
        value,
        data: payload(body, fields[layout.4]).to_vec(),
        raw: raw.to_vec(),
    })
}

fn payload(buf: &[u8], item: Item) -> &[u8] {
    &buf[item.payload_start..item.payload_end]
}

fn uint_u64(bytes: &[u8]) -> Result<u64, DecodeError> {
    if bytes.len() > 8 {
        return Err(DecodeError::MalformedTransaction);
    }
    let mut out = [0_u8; 8];
    out[8 - bytes.len()..].copy_from_slice(bytes);
    Ok(u64::from_be_bytes(out))
}

fn scan_list(buf: &[u8]) -> Result<Vec<Item>, DecodeError> {
    let (&head, _) = buf
        .split_first()
        .ok_or(DecodeError::MalformedRlp("empty list"))?;
    if head < 0xc0 {
        return Err(DecodeError::MalformedRlp("root is not a list"));
    }
    let (mut cursor, end) = if head < 0xf8 {
        (1, 1 + usize::from(head - 0xc0))
    } else {
        let n = usize::from(head - 0xf7);
        if n == 0 || n > 8 || buf.len() < 1 + n {
            return Err(DecodeError::MalformedRlp("bad list length"));
        }
        let length = read_len(&buf[1..1 + n])?;
        (1 + n, 1 + n + length)
    };
    if end > buf.len() {
        return Err(DecodeError::MalformedRlp("truncated list"));
    }

    let mut items = Vec::with_capacity(16);
    while cursor < end {
        let item = scan_item(buf, cursor, end)?;
        cursor = item.payload_end;
        items.push(item);
    }
    if cursor != end {
        return Err(DecodeError::MalformedRlp("list length mismatch"));
    }
    Ok(items)
}

fn scan_item(buf: &[u8], start: usize, list_end: usize) -> Result<Item, DecodeError> {
    let head = *buf
        .get(start)
        .ok_or(DecodeError::MalformedRlp("missing item"))?;
    let (payload_start, payload_end) = match head {
        0x00..=0x7f => (start, start + 1),
        0x80..=0xb7 => {
            let payload_start = start + 1;
            (payload_start, payload_start + usize::from(head - 0x80))
        }
        0xb8..=0xbf => {
            let n = usize::from(head - 0xb7);
            let len_start = start + 1;
            let payload_start = len_start + n;
            if payload_start > list_end {
                return Err(DecodeError::MalformedRlp("truncated string length"));
            }
            (
                payload_start,
                payload_start + read_len(&buf[len_start..payload_start])?,
            )
        }
        0xc0..=0xf7 => {
            let payload_start = start + 1;
            (payload_start, payload_start + usize::from(head - 0xc0))
        }
        0xf8..=0xff => {
            let n = usize::from(head - 0xf7);
            let len_start = start + 1;
            let payload_start = len_start + n;
            if payload_start > list_end {
                return Err(DecodeError::MalformedRlp("truncated nested length"));
            }
            (
                payload_start,
                payload_start + read_len(&buf[len_start..payload_start])?,
            )
        }
    };
    if payload_end > list_end {
        return Err(DecodeError::MalformedRlp("item exceeds list"));
    }
    Ok(Item {
        payload_start,
        payload_end,
    })
}

fn read_len(bytes: &[u8]) -> Result<usize, DecodeError> {
    if bytes.is_empty() || bytes.len() > 8 || bytes[0] == 0 {
        return Err(DecodeError::MalformedRlp("non-canonical length"));
    }
    let mut out = [0_u8; 8];
    out[8 - bytes.len()..].copy_from_slice(bytes);
    usize::try_from(u64::from_be_bytes(out))
        .map_err(|_| DecodeError::MalformedRlp("length overflow"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rlp_bytes(bytes: &[u8]) -> Vec<u8> {
        if bytes.len() == 1 && bytes[0] < 0x80 {
            return bytes.to_vec();
        }
        let mut out = vec![0x80 + bytes.len() as u8];
        out.extend_from_slice(bytes);
        out
    }

    fn rlp_list(items: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = items.iter().flatten().copied().collect();
        let mut out = vec![0xc0 + body.len() as u8];
        out.extend(body);
        out
    }

    #[test]
    fn decodes_type_two_fields() {
        let to = [0x11; 20];
        let input = [0xaa, 0xbb, 0xcc, 0xdd, 1];
        let fields = vec![
            rlp_bytes(&[1]),
            rlp_bytes(&[7]),
            rlp_bytes(&[]),
            rlp_bytes(&[10]),
            rlp_bytes(&[0x52, 0x08]),
            rlp_bytes(&to),
            rlp_bytes(&[5]),
            rlp_bytes(&input),
            vec![0xc0],
            rlp_bytes(&[]),
            rlp_bytes(&[1]),
            rlp_bytes(&[1]),
        ];
        let mut raw = vec![2];
        raw.extend(rlp_list(&fields));
        let tx = decode_transaction(&raw).unwrap();
        assert_eq!(tx.to, Some(Address::from_slice(&to)));
        assert_eq!(tx.nonce, 7);
        assert_eq!(tx.gas_limit, 0x5208);
        assert_eq!(tx.data, input);
    }

    #[test]
    fn flattens_nitro_batch() {
        let tx = rlp_list(&[
            rlp_bytes(&[]),
            rlp_bytes(&[]),
            rlp_bytes(&[1]),
            rlp_bytes(&[0x11; 20]),
            rlp_bytes(&[]),
            rlp_bytes(&[]),
            rlp_bytes(&[27]),
            rlp_bytes(&[1]),
            rlp_bytes(&[1]),
        ]);
        let mut nested = vec![4];
        nested.extend(tx);
        let mut batch = vec![3];
        batch.extend_from_slice(&(nested.len() as u64).to_be_bytes());
        batch.extend(nested);
        assert_eq!(decode_l2_message(&batch).unwrap().len(), 1);
    }

    #[test]
    fn rejects_truncated_batch() {
        assert!(matches!(
            decode_l2_message(&[3, 0, 0]),
            Err(DecodeError::MalformedBatch)
        ));
    }
}
