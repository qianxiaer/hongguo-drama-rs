use std::collections::HashMap;
use std::fs;
use std::path::Path;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;

fn av_base64_decode(s: &str) -> Vec<u8> {
    let mut table = [255u8; 256];
    let chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for (i, &ch) in chars.iter().enumerate() {
        table[ch as usize] = i as u8;
    }
    let bytes = s.as_bytes();
    let mut dst = Vec::new();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let mut vals = Vec::with_capacity(4);
        let mut ok = true;
        for j in 0..4 {
            let v = table[bytes[i + j] as usize];
            if v != 255 {
                vals.push(v);
            } else {
                ok = false;
                break;
            }
        }
        if !ok {
            let mut v: u32 = 0;
            for x in &vals {
                v = (v << 6) | (*x as u32);
            }
            if vals.len() == 3 {
                dst.push(((v >> 10) & 0xff) as u8);
                dst.push(((v >> 2) & 0xff) as u8);
            } else if vals.len() == 2 {
                dst.push(((v >> 4) & 0xff) as u8);
            }
            break;
        }
        let v = ((vals[0] as u32) << 18)
            | ((vals[1] as u32) << 12)
            | ((vals[2] as u32) << 6)
            | (vals[3] as u32);
        dst.push(((v >> 16) & 0xff) as u8);
        dst.push(((v >> 8) & 0xff) as u8);
        dst.push((v & 0xff) as u8);
        i += 4;
    }
    dst
}

/// 将 spade_a 或已派生的 32 位 hex 还原为 16 字节 AES 密钥。
pub fn derive_key(spade_a: &str) -> Option<[u8; 16]> {
    let trimmed = spade_a.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let decoded = hex::decode(trimmed).ok()?;
        return decoded.try_into().ok();
    }
    let mut normalized = trimmed.replace('-', "+").replace('_', "/");
    while normalized.len() % 4 != 0 {
        normalized.push('=');
    }
    let buf = av_base64_decode(&normalized);
    let len = buf.len();
    if len < 3 {
        return None;
    }
    let key0 = (buf[0] ^ buf[1] ^ buf[2]) as isize;
    let w22 = ((len as isize) - key0 + 47).min(len as isize - 1);
    if w22 < 33 {
        return None;
    }
    let w22_u = w22 as usize;
    let mut x21 = buf[1..1 + w22_u].to_vec();
    let mut w11: u8 = 0x55;
    let mut w12: u8 = 0xf6;
    let w10: u8 = 0xeb;
    for (i, byte) in x21.iter_mut().enumerate() {
        let w13 = *byte;
        let pc = i.count_ones() as u8;
        let w14 = if (i & 1) == 0 { w12 } else { w11 };
        if (i & 1) == 1 {
            w11 = w13;
        } else {
            w12 = w13;
        }
        let w13_xor = w14 ^ w13;
        let w14_sub = w10.wrapping_sub(pc);
        *byte = w14_sub.wrapping_add(w13_xor);
    }

    let hex_str = std::str::from_utf8(x21.get(1..33)?).ok()?;
    if !hex_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let decoded = hex::decode(hex_str).ok()?;
    decoded.try_into().ok()
}

pub fn decrypt_sample(key: &[u8; 16], nonce: &[u8; 8], cipher: &[u8]) -> Vec<u8> {
    if cipher.is_empty() {
        return Vec::new();
    }
    let aes = Aes128::new(key.into());
    let mut plain = vec![0u8; cipher.len()];
    let nblocks = (cipher.len() + 15) / 16;
    for k in 0..nblocks {
        let mut block = [0u8; 16];
        block[..8].copy_from_slice(nonce);
        block[8..16].copy_from_slice(&(k as u64).to_be_bytes());
        let ga = aes::cipher::generic_array::GenericArray::from_mut_slice(&mut block);
        aes.encrypt_block(ga);
        let start = k * 16;
        let end = (start + 16).min(cipher.len());
        for i in start..end {
            plain[i] = cipher[i] ^ block[i - start];
        }
    }
    plain
}

#[derive(Clone, Debug)]
struct Mp4Box {
    typ: [u8; 4],
    off: usize,
    size: usize,
    hdr: usize,
    children: Option<Vec<Mp4Box>>,
}

fn read_u32_be(data: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(data[off..off + 4].try_into().unwrap())
}

fn read_u64_be(data: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(data[off..off + 8].try_into().unwrap())
}

fn parse_boxes(data: &[u8], start: usize, end: usize) -> Vec<Mp4Box> {
    let mut boxes = Vec::new();
    let mut off = start;
    while off + 8 <= end {
        let mut size = read_u32_be(data, off) as usize;
        let typ: [u8; 4] = data[off + 4..off + 8].try_into().unwrap();
        let mut hdr = 8usize;
        if size == 1 {
            if off + 16 > end {
                break;
            }
            size = read_u64_be(data, off + 8) as usize;
            hdr = 16;
        } else if size == 0 {
            size = end - off;
        }
        if size < hdr || off + size > end {
            break;
        }
        let is_container = matches!(
            &typ,
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"dinf" | b"udta" | b"meta"
        );
        let children = if is_container {
            Some(parse_boxes(data, off + hdr, off + size))
        } else {
            None
        };
        boxes.push(Mp4Box { typ, off, size, hdr, children });
        off += size;
    }
    boxes
}

fn prune_box(b: &Mp4Box) -> Mp4Box {
    let mut cloned = b.clone();
    if let Some(children) = &b.children {
        let kept: Vec<Mp4Box> = children
            .iter()
            .filter(|c| !matches!(&c.typ, b"senc" | b"saio" | b"saiz" | b"sgpd" | b"sbgp"))
            .map(prune_box)
            .collect();
        cloned.children = Some(kept);
    }
    cloned
}

fn walk_children<'a>(b: &'a Mp4Box, out: &mut Vec<&'a Mp4Box>) {
    if let Some(children) = &b.children {
        for c in children {
            out.push(c);
            walk_children(c, out);
        }
    }
}

fn serialize_box(b: &Mp4Box, data: &[u8], patches: &HashMap<usize, Vec<u8>>) -> Vec<u8> {
    if let Some(children) = &b.children {
        let mut body = Vec::new();
        for c in children {
            body.extend_from_slice(&serialize_box(c, data, patches));
        }
        let mut out = Vec::with_capacity(b.hdr + body.len());
        out.extend_from_slice(&data[b.off..b.off + b.hdr]);
        if b.hdr == 8 {
            out[0..4].copy_from_slice(&((8 + body.len()) as u32).to_be_bytes());
        } else {
            out[0..4].copy_from_slice(&1u32.to_be_bytes());
            out[8..16].copy_from_slice(&((16 + body.len()) as u64).to_be_bytes());
        }
        out.extend_from_slice(&body);
        out
    } else if let Some(p) = patches.get(&b.off) {
        p.clone()
    } else {
        data[b.off..b.off + b.size].to_vec()
    }
}

fn rebuild_moov(data: &mut [u8], moov_off: usize, moov_size: usize, top: &[Mp4Box]) -> anyhow::Result<Vec<u8>> {
    let moov_box = top.iter().find(|b| &b.typ == b"moov").ok_or_else(|| anyhow::anyhow!("no moov box"))?;
    let tree = prune_box(moov_box);
    let mut nodes = Vec::new();
    walk_children(&tree, &mut nodes);

    let mut patches: HashMap<usize, Vec<u8>> = HashMap::new();
    for b in &nodes {
        if &b.typ == b"stsd" {
            let content = b.off + 8;
            let count = read_u32_be(data, content + 4) as usize;
            let mut p = content + 8;
            let mut entries: Vec<Vec<u8>> = Vec::with_capacity(count);
            for _ in 0..count {
                let esize = read_u32_be(data, p) as usize;
                let etyp = &data[p + 4..p + 8];
                if etyp == b"encv" || etyp == b"enca" {
                    let hdr_size = if etyp == b"encv" { 78usize } else { 28usize };
                    let children = parse_boxes(data, p + 8 + hdr_size, p + esize);
                    let new_type: [u8; 4] = if etyp == b"encv" {
                        let sinf = children.iter().find(|c| &c.typ == b"sinf");
                        let frma_type = sinf.and_then(|s| {
                            parse_boxes(data, s.off + s.hdr, s.off + s.size)
                                .into_iter()
                                .find(|c| &c.typ == b"frma" && c.size == c.hdr + 4)
                                .map(|f| -> [u8; 4] { data[f.off + f.hdr..f.off + f.hdr + 4].try_into().unwrap() })
                        });
                        let has_avc = children.iter().any(|c| &c.typ == b"avcC");
                        let has_hevc = children.iter().any(|c| &c.typ == b"hvcC");
                        let resolved = frma_type.or_else(|| {
                            if has_avc && !has_hevc {
                                Some(*b"avc1")
                            } else if has_hevc && !has_avc {
                                Some(*b"hvc1")
                            } else {
                                None
                            }
                        });
                        resolved.ok_or_else(|| anyhow::anyhow!("无法确定加密视频的原始编码（codec）"))?
                    } else {
                        *b"mp4a"
                    };

                    let mut entry = Vec::with_capacity(esize);
                    entry.extend_from_slice(&0u32.to_be_bytes());
                    entry.extend_from_slice(&new_type);
                    entry.extend_from_slice(&data[p + 8..p + 8 + hdr_size]);
                    for child in children.into_iter().filter(|c| &c.typ != b"sinf") {
                        entry.extend_from_slice(&data[child.off..child.off + child.size]);
                    }
                    let elen = entry.len() as u32;
                    entry[0..4].copy_from_slice(&elen.to_be_bytes());
                    entries.push(entry);
                } else {
                    entries.push(data[p..p + esize].to_vec());
                }
                p += esize;
            }
            let mut full_stsd = Vec::new();
            full_stsd.extend_from_slice(&data[b.off..content + 8]);
            full_stsd[12..16].copy_from_slice(&(entries.len() as u32).to_be_bytes());
            for e in entries {
                full_stsd.extend_from_slice(&e);
            }
            let slen = full_stsd.len() as u32;
            full_stsd[0..4].copy_from_slice(&slen.to_be_bytes());
            patches.insert(b.off, full_stsd);
        }
    }

    let first = serialize_box(&tree, data, &patches);
    let delta = (moov_size as isize) - (first.len() as isize);

    for b in &nodes {
        if &b.typ == b"stco" {
            let nc = read_u32_be(data, b.off + 12) as usize;
            for i in 0..nc {
                let pos = b.off + 16 + i * 4;
                let v = read_u32_be(data, pos) as isize;
                if v >= (moov_off + moov_size) as isize {
                    let updated = (v - delta) as u32;
                    data[pos..pos + 4].copy_from_slice(&updated.to_be_bytes());
                }
            }
        }
    }

    Ok(serialize_box(&tree, data, &patches))
}

fn collect_stbls<'a>(boxes: &'a [Mp4Box], out: &mut Vec<&'a Mp4Box>) {
    for b in boxes {
        if let Some(children) = &b.children {
            collect_stbls(children, out);
        }
        if &b.typ == b"stbl" {
            out.push(b);
        }
    }
}

pub fn decrypt_mp4_buffer(mut data: Vec<u8>, key: &[u8; 16]) -> anyhow::Result<Vec<u8>> {
    let total = data.len();
    let top = parse_boxes(&data, 0, total);
    let moov = top.iter().find(|b| &b.typ == b"moov").ok_or_else(|| anyhow::anyhow!("no moov box found in MP4"))?.clone();

    let mut stbls = Vec::new();
    collect_stbls(&top, &mut stbls);

    struct TrackDec {
        sizes: Vec<usize>,
        offs: Vec<usize>,
        ivs: Vec<[u8; 8]>,
    }
    let mut tracks = Vec::new();

    for stbl in stbls {
        let children = stbl.children.as_deref().unwrap_or(&[]);
        let Some(stsz) = children.iter().find(|b| &b.typ == b"stsz") else { continue };
        let Some(stco) = children.iter().find(|b| &b.typ == b"stco") else { continue };
        let Some(stsc) = children.iter().find(|b| &b.typ == b"stsc") else { continue };
        let senc = children.iter().find(|b| &b.typ == b"senc");

        let ss = read_u32_be(&data, stsz.off + 12) as usize;
        let n = read_u32_be(&data, stsz.off + 16) as usize;
        let sizes: Vec<usize> = if ss == 0 {
            (0..n).map(|i| read_u32_be(&data, stsz.off + 20 + i * 4) as usize).collect()
        } else {
            vec![ss; n]
        };

        let nc = read_u32_be(&data, stco.off + 12) as usize;
        let chunk_offs: Vec<usize> = (0..nc).map(|i| read_u32_be(&data, stco.off + 16 + i * 4) as usize).collect();

        let ns = read_u32_be(&data, stsc.off + 12) as usize;
        let stsc_tab: Vec<(usize, usize)> = (0..ns)
            .map(|i| (read_u32_be(&data, stsc.off + 16 + i * 12) as usize, read_u32_be(&data, stsc.off + 20 + i * 12) as usize))
            .collect();

        let mut ivs = Vec::new();
        if let Some(s) = senc {
            let sc = read_u32_be(&data, s.off + 12) as usize;
            for i in 0..sc {
                let p = s.off + 16 + i * 8;
                if p + 8 <= data.len() {
                    ivs.push(data[p..p + 8].try_into().unwrap());
                }
            }
        }

        let mut chunk_spc = vec![1usize; nc];
        for i in 0..stsc_tab.len() {
            let fc = stsc_tab[i].0;
            let spc = stsc_tab[i].1;
            let nxt = if i + 1 < stsc_tab.len() { stsc_tab[i + 1].0 } else { nc + 1 };
            for ci in fc.saturating_sub(1)..nxt.saturating_sub(1).min(nc) {
                chunk_spc[ci] = spc;
            }
        }

        let mut sample_offs = Vec::with_capacity(n);
        let mut si = 0usize;
        for (ci, &co) in chunk_offs.iter().enumerate() {
            let mut off = co;
            let spc = chunk_spc[ci];
            for _ in 0..spc {
                if si >= n {
                    break;
                }
                sample_offs.push(off);
                off += sizes[si];
                si += 1;
            }
        }

        tracks.push(TrackDec { sizes, offs: sample_offs, ivs });
    }

    for tr in tracks {
        for (i, &off) in tr.offs.iter().enumerate() {
            let sz = tr.sizes[i];
            if off + sz > total || i >= tr.ivs.len() {
                continue;
            }
            let plain = decrypt_sample(key, &tr.ivs[i], &data[off..off + sz]);
            data[off..off + sz].copy_from_slice(&plain);
        }
    }

    let new_moov = rebuild_moov(&mut data, moov.off, moov.size, &top)?;
    let mut out = Vec::with_capacity(total);
    let mut off = 0usize;
    while off + 8 <= total {
        let mut size = read_u32_be(&data, off) as usize;
        let typ = &data[off + 4..off + 8];
        let mut hdr = 8usize;
        if size == 1 {
            if off + 16 > total {
                break;
            }
            size = read_u64_be(&data, off + 8) as usize;
            hdr = 16;
        } else if size == 0 {
            size = total - off;
        }
        if size < hdr || off + size > total {
            break;
        }
        if typ == b"moov" {
            out.extend_from_slice(&new_moov);
        } else {
            out.extend_from_slice(&data[off..off + size]);
        }
        off += size;
    }
    Ok(out)
}

pub fn decrypt_mp4_file(src_path: &Path, dst_path: &Path, key: &[u8; 16]) -> anyhow::Result<()> {
    let data = fs::read(src_path)?;
    let out = decrypt_mp4_buffer(data, key)?;
    fs::write(dst_path, out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decrypt_sample_roundtrip() {
        let key: [u8; 16] = [0x11; 16];
        let nonce: [u8; 8] = [0x22; 8];
        let plain = b"hello-hongguo-cenc-ctr-sample-1234567890";
        // CTR symmetry: decrypt(encrypt(x)) == x
        let cipher = decrypt_sample(&key, &nonce, plain);
        assert_ne!(&cipher[..], plain);
        let recovered = decrypt_sample(&key, &nonce, &cipher);
        assert_eq!(&recovered[..], plain);
    }

    #[test]
    fn test_derive_key_accepts_hex_and_spade_and_rejects_invalid() {
        let hex_key = "00112233445566778899aabbccddeeff";
        assert_eq!(derive_key(hex_key), Some([0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]));

        // Construct synthetic spade_a encoding "a0123456789abcdef0123456789abcdef" (len=33, hex at 1..33)
        let target_ascii = b"a0123456789abcdef0123456789abcdef";
        let mut work = vec![0u8; target_ascii.len()];
        let mut w11: u8 = 0x55;
        let mut w12: u8 = 0xf6;
        let w10: u8 = 0xeb;
        for (i, &ch) in target_ascii.iter().enumerate() {
            let pc = i.count_ones() as u8;
            let w14 = if (i & 1) == 0 { w12 } else { w11 };
            let w14_sub = w10.wrapping_sub(pc);
            let w13_xor = ch.wrapping_sub(w14_sub);
            let w13 = w14 ^ w13_xor;
            work[i] = w13;
            if (i & 1) == 1 { w11 = w13; } else { w12 = w13; }
        }
        // Choose buf[0], buf[1]=work[0], buf[2]=work[1] such that (buf[0]^buf[1]^buf[2]) == len - w22 + 47
        // Since total len = 34 and w22 = 33 -> key0 = 34 - 33 + 47 = 48
        let b1 = work[0];
        let b2 = work[1];
        let b0 = 48u8 ^ b1 ^ b2;
        let mut raw = vec![b0];
        raw.extend_from_slice(&work);
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&raw);
        assert_eq!(derive_key(&encoded), Some([0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]));

        assert!(derive_key("").is_none());
        assert!(derive_key("ab").is_none());
        assert!(derive_key("invalid_base64_value").is_none());
    }
}
