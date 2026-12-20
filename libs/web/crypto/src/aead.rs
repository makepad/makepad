//! AEADs beside AES-GCM: ChaCha20-Poly1305 (RFC 8439) and AES-OCB (RFC 7253).
use crate::aes::Aes;
use crate::{ct_eq, Result, OP};
use makepad_os_net::aead_ext::ChaCha20Poly1305;

pub(crate) fn chacha(key: &[u8], iv: &[u8], aad: &[u8], data: &[u8], seal: bool) -> Result<Vec<u8>> {
    let key: &[u8; 32] = key.try_into().map_err(|_| OP)?;
    let iv: &[u8; 12] = iv.try_into().map_err(|_| OP)?;
    if seal {
        Ok(ChaCha20Poly1305::seal(key, iv, aad, data))
    } else {
        ChaCha20Poly1305::open(key, iv, aad, data).ok_or(OP)
    }
}

fn double(v: u128) -> u128 {
    (v << 1) ^ (0x87 * (v >> 127))
}

pub(crate) fn ocb(aes: &Aes, iv: &[u8], aad: &[u8], tag_bits: u8, data: &[u8], seal: bool) -> Result<Vec<u8>> {
    if iv.is_empty() || iv.len() > 15 || !matches!(tag_bits, 64 | 96 | 128) {
        return Err(OP);
    }
    let tag_len = usize::from(tag_bits / 8);
    let encipher = |v: u128| u128::from_be_bytes(aes.encrypt_block(&v.to_be_bytes()));
    let decipher = |v: u128| u128::from_be_bytes(aes.decrypt_block(&v.to_be_bytes()));
    let l_star = encipher(0);
    let l_dollar = double(l_star);
    let mut l = vec![double(l_dollar)];
    for i in 1..64 {
        l.push(double(l[i - 1]));
    }
    // A short final block, padded with a single one bit.
    let padded = |part: &[u8]| {
        let mut block = [0; 16];
        block[..part.len()].copy_from_slice(part);
        block[part.len()] = 0x80;
        u128::from_be_bytes(block)
    };
    let mut hash = 0;
    let mut offset = 0;
    let (blocks, rest) = aad.as_chunks::<16>();
    for (i, block) in blocks.iter().enumerate() {
        offset ^= l[(i + 1).trailing_zeros() as usize];
        hash ^= encipher(u128::from_be_bytes(*block) ^ offset);
    }
    if !rest.is_empty() {
        hash ^= encipher(padded(rest) ^ offset ^ l_star);
    }

    let mut nonce = [0; 16];
    nonce[16 - iv.len()..].copy_from_slice(iv);
    nonce[15 - iv.len()] |= 1;
    nonce[0] |= (tag_bits % 128) << 1;
    let nonce = u128::from_be_bytes(nonce);
    let bottom = (nonce & 63) as u32;
    let top = encipher(nonce & !63);
    let stretch = (top >> 64) as u64 ^ (top >> 56) as u64;
    offset = if bottom == 0 { top } else { (top << bottom) | u128::from(stretch >> (64 - bottom)) };

    let (input, tag) = if seal {
        (data, &data[..0])
    } else {
        data.split_at_checked(data.len().checked_sub(tag_len).ok_or(OP)?).ok_or(OP)?
    };
    let mut out = Vec::with_capacity(input.len() + tag_len);
    let mut checksum = 0;
    let (blocks, rest) = input.as_chunks::<16>();
    for (i, block) in blocks.iter().enumerate() {
        offset ^= l[(i + 1).trailing_zeros() as usize];
        let block = u128::from_be_bytes(*block);
        let result = if seal { encipher(block ^ offset) ^ offset } else { decipher(block ^ offset) ^ offset };
        checksum ^= if seal { block } else { result };
        out.extend_from_slice(&result.to_be_bytes());
    }
    if !rest.is_empty() {
        offset ^= l_star;
        let pad = encipher(offset).to_be_bytes();
        let start = out.len();
        out.extend(rest.iter().zip(pad).map(|(a, b)| a ^ b));
        checksum ^= padded(if seal { rest } else { &out[start..] });
    }
    let expected = (encipher(checksum ^ offset ^ l_dollar) ^ hash).to_be_bytes();
    if seal {
        out.extend_from_slice(&expected[..tag_len]);
    } else if !ct_eq(tag, &expected[..tag_len]) {
        return Err(OP);
    }
    Ok(out)
}
