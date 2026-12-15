use aes::cipher::{block_padding::NoPadding, BlockEncryptMut, KeyIvInit};
use aes::Aes128;

use crate::sign::{b64_encode, get_param, md5_bytes, sm3, unhex};

type Aes128CbcEnc = cbc::Encryptor<Aes128>;

const LICENSE_ID: &str = "1611921764";

fn pkcs7_pad(data: &[u8]) -> Vec<u8> {
    let n = 16 - (data.len() % 16);
    let mut out = Vec::with_capacity(data.len() + n);
    out.extend_from_slice(data);
    out.resize(data.len() + n, n as u8);
    out
}

fn push_uvarint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
            buf.push(b);
        } else {
            buf.push(b);
            break;
        }
    }
}

fn proto_varint(buf: &mut Vec<u8>, field: u32, val: u32) {
    push_uvarint(buf, (field as u64) << 3);
    push_uvarint(buf, val as u64);
}

fn proto_bytes(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
    push_uvarint(buf, ((field as u64) << 3) | 2);
    push_uvarint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

fn simon_keys() -> [u64; 72] {
    let raw = unhex("fc78e0a9657a0c748ce51559903ccf03510e51d3cff232d71343e88a321c5304");
    let mut keys = [0u64; 72];
    for i in 0..4 {
        keys[i] = u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
    }
    const SEQ: u64 = 0x3dc94c3a046d678b;
    for i in 4..72 {
        let x = keys[i - 1].rotate_right(3) ^ keys[i - 3];
        keys[i] = !keys[i - 4] ^ x ^ x.rotate_right(1) ^ ((SEQ >> ((i - 4) % 62)) & 1) ^ 3;
    }
    keys
}

/// 生成真实的 `X-Argus` 请求头（Simon-128/256 + AES-128-CBC 协议信封）。
pub fn playback_argus(
    encoded_query: &str,
    values: &[(String, String)],
    body: Option<&[u8]>,
    ts: u32,
    nonce: u32,
) -> Result<String, String> {
    let aid = {
        let a = get_param(values, "aid");
        if a.is_empty() {
            "1967"
        } else {
            a
        }
    };
    let mut p = Vec::with_capacity(256);
    proto_varint(&mut p, 1, 1077940818);
    proto_varint(&mut p, 2, 2);
    proto_varint(&mut p, 3, nonce);
    proto_bytes(&mut p, 4, aid.as_bytes());
    proto_bytes(&mut p, 5, get_param(values, "device_id").as_bytes());
    proto_bytes(&mut p, 6, LICENSE_ID.as_bytes());
    proto_bytes(&mut p, 7, get_param(values, "version_name").as_bytes());
    proto_bytes(&mut p, 8, b"v04.04.05-ov-android");
    proto_varint(&mut p, 9, 134744640);
    proto_bytes(&mut p, 10, &[0u8; 8]);
    proto_varint(&mut p, 11, 0);
    proto_varint(&mut p, 12, ts.wrapping_shl(1));

    let body_md5 = match body {
        Some(b) if !b.is_empty() => md5_bytes(b),
        _ => [0u8; 16],
    };
    let body_hash = sm3(&body_md5);
    let query_hash = if encoded_query.is_empty() {
        sm3(&[0u8; 16])
    } else {
        sm3(encoded_query.as_bytes())
    };
    proto_bytes(&mut p, 13, &body_hash[..6]);
    proto_bytes(&mut p, 14, &query_hash[..6]);

    let mut counters = Vec::with_capacity(32);
    proto_varint(&mut counters, 1, 1);
    proto_varint(&mut counters, 2, 1);
    proto_varint(&mut counters, 3, 1);
    proto_varint(&mut counters, 7, 0xc792eccc);
    proto_bytes(&mut p, 15, &counters);

    proto_bytes(&mut p, 16, get_param(values, "iid").as_bytes());
    proto_bytes(&mut p, 20, b"none");
    proto_varint(&mut p, 21, 738);

    let device_type = {
        let dt = get_param(values, "device_type");
        if dt.is_empty() {
            "PGT-AN10"
        } else {
            dt
        }
    };
    let mut device = Vec::with_capacity(32);
    proto_bytes(&mut device, 1, device_type.as_bytes());
    proto_varint(&mut device, 2, 8196);
    proto_varint(&mut device, 4, 0x80e0d800);
    proto_bytes(&mut p, 23, &device);
    proto_varint(&mut p, 25, 2);

    let mut plain = pkcs7_pad(&p);
    let keys = simon_keys();
    for at in (0..plain.len()).step_by(16) {
        let mut a = u64::from_le_bytes(plain[at..at + 8].try_into().unwrap());
        let mut b = u64::from_le_bytes(plain[at + 8..at + 16].try_into().unwrap());
        for &k in &keys {
            let na = b;
            let nb = a ^ (b.rotate_left(1) & b.rotate_left(8)) ^ b.rotate_left(2) ^ k;
            a = na;
            b = nb;
        }
        plain[at..at + 8].copy_from_slice(&a.to_le_bytes());
        plain[at + 8..at + 16].copy_from_slice(&b.to_le_bytes());
    }

    let mask = [0xf2u8, 0xf7, 0xfc, 0xff, 0xf2, 0xf7, 0xfc, 0xff];
    let tail = [0xeau8, 0xfb, 0x2c, 0xfe, 0x85, 0x68, 0x51, 0x91, 0x54];
    let mut frame = Vec::with_capacity(mask.len() + plain.len() + tail.len() + 2);
    frame.extend_from_slice(&mask);
    frame.extend_from_slice(&plain);
    frame.extend_from_slice(&tail);
    for i in mask.len()..frame.len() {
        frame[i] ^= mask[i % mask.len()];
    }
    frame.reverse();
    frame.extend_from_slice(&[0x61, 0x6f]);
    let mut padded = pkcs7_pad(&frame);
    let padded_len = padded.len();

    let aes_key = unhex("d31e3718288a1027baab59f146a09a9c");
    let aes_iv = unhex("ea180a0336ed352fcd24e4d50018ae54");
    let enc = Aes128CbcEnc::new_from_slices(&aes_key, &aes_iv)
        .map_err(|e| e.to_string())?
        .encrypt_padded_mut::<NoPadding>(&mut padded, padded_len)
        .map_err(|e| e.to_string())?;

    let mut out = Vec::with_capacity(2 + enc.len());
    out.push(0xf2);
    out.push(0x81);
    out.extend_from_slice(enc);
    Ok(b64_encode(&out))
}

/// 生成真实的 `X-Ladon` 请求头（Speck-128/256 34 轮变体）。
pub fn playback_ladon(ts: u32, aid: &str, nonce: u32) -> String {
    let seed = nonce.to_le_bytes();
    let mut inp = Vec::with_capacity(4 + aid.len());
    inp.extend_from_slice(&seed);
    inp.extend_from_slice(aid.as_bytes());
    let hex_key = hex::encode(md5_bytes(&inp)).into_bytes();

    let mut keys = [0u64; 34];
    let mut k = u64::from_le_bytes(hex_key[0..8].try_into().unwrap());
    let mut p0 = u64::from_le_bytes(hex_key[8..16].try_into().unwrap());
    let mut p1 = u64::from_le_bytes(hex_key[16..24].try_into().unwrap());
    let mut p2 = u64::from_le_bytes(hex_key[24..32].try_into().unwrap());
    for (i, slot) in keys.iter_mut().enumerate() {
        *slot = k;
        let x = p0.rotate_right(8).wrapping_add(k) ^ (i as u64);
        p0 = p1;
        p1 = p2;
        p2 = x;
        k = x ^ k.rotate_left(3);
    }

    let mut plain = pkcs7_pad(format!("{ts}-{LICENSE_ID}-{aid}").as_bytes());
    for at in (0..plain.len()).step_by(16) {
        let mut a = u64::from_le_bytes(plain[at..at + 8].try_into().unwrap());
        let mut b = u64::from_le_bytes(plain[at + 8..at + 16].try_into().unwrap());
        for &key in &keys {
            b = key ^ a.wrapping_add(b.rotate_right(8));
            a = b ^ a.rotate_left(3);
        }
        plain[at..at + 8].copy_from_slice(&a.to_le_bytes());
        plain[at + 8..at + 16].copy_from_slice(&b.to_le_bytes());
    }

    let mut out = Vec::with_capacity(4 + plain.len());
    out.extend_from_slice(&seed);
    out.extend_from_slice(&plain);
    b64_encode(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    #[test]
    fn test_playback_argus_format_and_determinism() {
        let vals = vec![
            ("aid".into(), "8662".into()),
            ("device_id".into(), "3814621419673578".into()),
            ("iid".into(), "3814621419677674".into()),
            ("version_name".into(), "7.3.9.32".into()),
        ];
        let a1 = playback_argus("aid=8662&device_id=3814621419673578", &vals, Some(b"{}"), 1700000000, 0x11223344)
            .expect("argus");
        let a2 = playback_argus("aid=8662&device_id=3814621419673578", &vals, Some(b"{}"), 1700000000, 0x11223344)
            .expect("argus");
        assert_eq!(a1, a2);
        let raw = STANDARD.decode(&a1).expect("base64");
        assert_eq!(&raw[..2], &[0xf2, 0x81]);
        assert!((raw.len() - 2).is_multiple_of(16));
        assert!(raw.len() > 34);
    }

    #[test]
    fn test_playback_ladon_format_and_determinism() {
        let nonce = 0x12345678u32;
        let l1 = playback_ladon(1700000000, "8662", nonce);
        let l2 = playback_ladon(1700000000, "8662", nonce);
        assert_eq!(l1, l2);
        let raw = STANDARD.decode(&l1).expect("base64");
        assert_eq!(&raw[..4], &nonce.to_le_bytes());
        assert!((raw.len() - 4).is_multiple_of(16));
        assert_eq!(raw.len(), 4 + 32);
    }
}
