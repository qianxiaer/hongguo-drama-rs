use std::collections::BTreeMap;
use std::io::Read;
use std::sync::OnceLock;
use aes::cipher::{block_padding::NoPadding, BlockEncryptMut, KeyIvInit};
use base64::{engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64_URL}, Engine as _};
use flate2::read::GzDecoder;
use md5::{Digest as Md5Digest, Md5};
use rand::rngs::OsRng;
use rand::RngCore;
use sm3::Sm3;
use url::Url;

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

// ===== 551 Argus / Simon / Ladon 常量 =====
const LICENSE_ID: u64 = 1611921764;
const SIGN_KEY_HEX: &str = "fc78e0a9657a0c748ce51559903ccf03510e51d3cff232d71343e88a321c5304";
const AES_KEY_HEX: &str = "d31e3718288a1027baab59f146a09a9c";
const AES_IV_HEX: &str = "ea180a0336ed352fcd24e4d50018ae54";
const MAGIC8: [u8; 8] = [0xf2, 0xf7, 0xfc, 0xff, 0xf2, 0xf7, 0xfc, 0xff];
const TAIL9: [u8; 9] = [0xea, 0xfb, 0x2c, 0xfe, 0x85, 0x68, 0x51, 0x91, 0x54];

pub fn sm3_hash(data: &[u8]) -> [u8; 32] {
    let mut h = Sm3::new();
    h.update(data);
    let out = h.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

pub fn md5_bytes(data: &[u8]) -> [u8; 16] {
    let mut h = Md5::new();
    h.update(data);
    let out = h.finalize();
    let mut arr = [0u8; 16];
    arr.copy_from_slice(&out);
    arr
}

fn pad16(data: &[u8]) -> Vec<u8> {
    let rem = 16 - (data.len() % 16);
    let mut out = Vec::with_capacity(data.len() + rem);
    out.extend_from_slice(data);
    out.resize(data.len() + rem, rem as u8);
    out
}

fn varint_u32(mut n: u32, out: &mut Vec<u8>) {
    while n >= 128 {
        out.push(((n & 127) | 128) as u8);
        n >>= 7;
    }
    out.push(n as u8);
}

#[derive(Default)]
pub struct ProtoBuf {
    parts: Vec<u8>,
}

impl ProtoBuf {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn put_varint(mut self, tag: u32, value: i64) -> Self {
        varint_u32(tag << 3, &mut self.parts);
        varint_u32(value as u32, &mut self.parts);
        self
    }
    pub fn put_bytes(mut self, tag: u32, bytes: &[u8]) -> Self {
        varint_u32((tag << 3) | 2, &mut self.parts);
        varint_u32(bytes.len() as u32, &mut self.parts);
        self.parts.extend_from_slice(bytes);
        self
    }
    pub fn put_utf8(self, tag: u32, value: &str) -> Self {
        self.put_bytes(tag, value.as_bytes())
    }
    pub fn put_protobuf(self, tag: u32, inner: ProtoBuf) -> Self {
        let buf = inner.to_vec();
        self.put_bytes(tag, &buf)
    }
    pub fn to_vec(self) -> Vec<u8> {
        self.parts
    }
}

pub fn simon_key_expansion(key: [u64; 4]) -> Vec<u64> {
    let mut expanded = Vec::with_capacity(72);
    expanded.extend_from_slice(&key);
    for i in 4..72 {
        let mut tmp = expanded[i - 1].rotate_right(3) ^ expanded[i - 3];
        tmp ^= tmp.rotate_right(1);
        let bit = (0x3dc9_4c3a_046d_678bu64 >> ((i - 4) % 62)) & 1;
        expanded.push(!expanded[i - 4] ^ tmp ^ bit ^ 3);
    }
    expanded
}

pub fn simon_encrypt(left: u64, right: u64, key: [u64; 4]) -> (u64, u64) {
    let mut x = left;
    let mut y = right;
    for rk in simon_key_expansion(key) {
        let prev = y;
        y = x ^ (y.rotate_left(1) & y.rotate_left(8)) ^ y.rotate_left(2) ^ rk;
        x = prev;
    }
    (x, y)
}

fn query_param(query: &str, name: &str) -> Option<String> {
    let decode = |s: &str| -> String {
        url::form_urlencoded::parse(s.as_bytes())
            .next()
            .map(|(k, _)| k.into_owned())
            .unwrap_or_else(|| s.replace('+', " "))
    };
    for part in query.split('&') {
        let (raw_k, raw_v) = match part.find('=') {
            Some(i) => (&part[..i], &part[i + 1..]),
            None => (part, ""),
        };
        let k = url::form_urlencoded::parse(format!("{}=", raw_k).as_bytes())
            .next()
            .map(|(k, _)| k.into_owned())
            .unwrap_or_else(|| decode(raw_k));
        if k == name {
            let v = url::form_urlencoded::parse(format!("x={}", raw_v).as_bytes())
                .next()
                .map(|(_, v)| v.into_owned())
                .unwrap_or_else(|| raw_v.replace('+', " "));
            return Some(v);
        }
    }
    None
}

pub fn argus_body_hash(stub_hex: &str) -> [u8; 6] {
    let bytes = if stub_hex.is_empty() {
        vec![0u8; 16]
    } else {
        hex::decode(stub_hex).unwrap_or_default()
    };
    let h = sm3_hash(&bytes);
    h[..6].try_into().unwrap()
}

pub fn argus_query_hash(query: &str) -> [u8; 6] {
    let bytes = if query.is_empty() {
        vec![0u8; 16]
    } else {
        query.as_bytes().to_vec()
    };
    let h = sm3_hash(&bytes);
    h[..6].try_into().unwrap()
}

pub fn argus_sign(
    query: &str,
    stub_hex: &str,
    ts: u64,
    aid: i64,
    license_id: u64,
    device_id: &str,
    install_id: &str,
    rand_field: i32,
) -> String {
    let effective_aid = if aid == 0 { 1967 } else { aid };
    let effective_license = if license_id == 0 { LICENSE_ID } else { license_id };
    let version_name = query_param(query, "version_name").unwrap_or_default();

    let bean = ProtoBuf::new()
        .put_varint(1, 1077940818)
        .put_varint(2, 2)
        .put_varint(3, rand_field as i64)
        .put_utf8(4, &effective_aid.to_string())
        .put_utf8(5, device_id)
        .put_utf8(6, &effective_license.to_string())
        .put_utf8(7, &version_name)
        .put_utf8(8, "v04.04.05-ov-android")
        .put_varint(9, 134744640)
        .put_bytes(10, &[0u8; 8])
        .put_varint(11, 0)
        .put_varint(12, ((ts as u32) << 1) as i64)
        .put_bytes(13, &argus_body_hash(stub_hex))
        .put_bytes(14, &argus_query_hash(query))
        .put_protobuf(
            15,
            ProtoBuf::new()
                .put_varint(1, 1)
                .put_varint(2, 1)
                .put_varint(3, 1)
                .put_varint(7, 0xc792eccc_u32 as i64),
        )
        .put_utf8(16, install_id)
        .put_utf8(20, "none")
        .put_varint(21, 738)
        .put_protobuf(
            23,
            ProtoBuf::new()
                .put_utf8(1, "NX551J")
                .put_varint(2, 8196)
                .put_varint(4, 0x80e0d800_u32 as i64),
        )
        .put_varint(25, 2)
        .to_vec();

    let protobuf = pad16(&bean);
    let sign_key_bytes = hex::decode(SIGN_KEY_HEX).unwrap();
    let key: [u64; 4] = [
        u64::from_le_bytes(sign_key_bytes[0..8].try_into().unwrap()),
        u64::from_le_bytes(sign_key_bytes[8..16].try_into().unwrap()),
        u64::from_le_bytes(sign_key_bytes[16..24].try_into().unwrap()),
        u64::from_le_bytes(sign_key_bytes[24..32].try_into().unwrap()),
    ];

    let mut framed = Vec::with_capacity(8 + protobuf.len() + 9);
    framed.extend_from_slice(&MAGIC8);
    for chunk in protobuf.chunks_exact(16) {
        let l = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let r = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        let (el, er) = simon_encrypt(l, r, key);
        framed.extend_from_slice(&el.to_le_bytes());
        framed.extend_from_slice(&er.to_le_bytes());
    }
    framed.extend_from_slice(&TAIL9);
    for i in 8..framed.len() {
        framed[i] ^= MAGIC8[i % 8];
    }
    framed.reverse();
    framed.extend_from_slice(b"ao");
    let padded = pad16(&framed);

    let aes_key = hex::decode(AES_KEY_HEX).unwrap();
    let aes_iv = hex::decode(AES_IV_HEX).unwrap();
    let mut cipher_buf = padded.clone();
    let ct = Aes128CbcEnc::new_from_slices(&aes_key, &aes_iv)
        .unwrap()
        .encrypt_padded_mut::<NoPadding>(&mut cipher_buf, padded.len())
        .unwrap();

    let mut out = Vec::with_capacity(2 + ct.len());
    out.extend_from_slice(&[0xf2, 0x81]);
    out.extend_from_slice(ct);
    B64.encode(out)
}

pub fn ladon_encrypt(ts: u64, license_id: u64, aid: i64, random_bytes: [u8; 4]) -> String {
    let aid_text = aid.to_string();
    let mut md5_in = Vec::with_capacity(4 + aid_text.len());
    md5_in.extend_from_slice(&random_bytes);
    md5_in.extend_from_slice(aid_text.as_bytes());
    let digest_hex = hex::encode(md5_bytes(&md5_in));
    let ascii = digest_hex.as_bytes();
    let mut words = [0u64; 4];
    for i in 0..4 {
        words[i] = u64::from_le_bytes(ascii[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    let mut table = Vec::with_capacity(35);
    table.push(words[0]);
    let mut queue = std::collections::VecDeque::from([words[2], words[3]]);
    let mut b0 = words[0];
    let mut b8 = words[1];
    for i in 0..34u64 {
        let mut x8 = b8.rotate_right(8).wrapping_add(b0) ^ i;
        queue.push_back(x8);
        x8 ^= b0.rotate_left(3);
        table.push(x8);
        b0 = x8;
        b8 = queue.pop_front().unwrap();
    }

    let plain = format!("{}-{}-{}", ts, license_id, aid_text);
    let input = pad16(plain.as_bytes());
    let mut out = Vec::with_capacity(4 + input.len());
    out.extend_from_slice(&random_bytes);
    for chunk in input.chunks_exact(16) {
        let mut a = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let mut b = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        for rk in table.iter().take(34) {
            b = rk ^ a.wrapping_add(b.rotate_right(8));
            a = b ^ a.rotate_left(3);
        }
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
    }
    B64.encode(out)
}

pub fn sign_player_headers(query: &str, body: Option<&[u8]>, ts: u64) -> BTreeMap<String, String> {
    let aid_val = query_param(query, "aid").unwrap_or_default();
    let aid = aid_val.parse::<i64>().unwrap_or(1967);
    let stub = body
        .filter(|b| !b.is_empty())
        .map(|b| hex::encode(md5_bytes(b)))
        .unwrap_or_default();
    let mut rand_bytes = [0u8; 4];
    OsRng.fill_bytes(&mut rand_bytes);
    let rand_field = i32::from_le_bytes(rand_bytes);
    let mut ladon_rand = [0u8; 4];
    OsRng.fill_bytes(&mut ladon_rand);

    let device_id = query_param(query, "device_id").unwrap_or_default();
    let mut headers = BTreeMap::new();
    headers.insert("x-ss-req-ticket".to_string(), (ts * 1000).to_string());
    headers.insert("x-khronos".to_string(), ts.to_string());
    headers.insert("x-ladon".to_string(), ladon_encrypt(ts, LICENSE_ID, aid, ladon_rand));
    headers.insert(
        "x-argus".to_string(),
        argus_sign(query, &stub, ts, aid, LICENSE_ID, &device_id, "", rand_field),
    );
    if !stub.is_empty() {
        headers.insert("x-ss-stub".to_string(), stub);
    }
    headers
}

// ===== V5 签名实现（移植 playback-v5.js） =====
const V5_MAGIC: [u8; 16] = [
    0x2d, 0x4b, 0x4f, 0xca, 0x49, 0x75, 0x0d, 0x43, 0x3f, 0xb5, 0xae, 0x2c, 0x22, 0x6d, 0xcc, 0x56,
];
const V5_SIGN_KEY: [u8; 32] = [
    0xb2, 0x3c, 0x2a, 0x47, 0x0a, 0x20, 0xd1, 0x05, 0xdc, 0x3f, 0x8c, 0x44, 0x38, 0xf8, 0x27, 0x2e,
    0xd4, 0x6d, 0x6c, 0x89, 0xff, 0xdc, 0xde, 0xdd, 0x51, 0x08, 0x69, 0x8d, 0x26, 0xe9, 0x48, 0x9d,
];
const V5_HASH_TABLE: [u32; 64] = [
    0xebb64faf, 0x07aadcc2, 0xcf3187bf, 0xe01138ff, 0x6d0bfcff, 0x5a30a3be, 0xb41ad638, 0x34180eb8,
    0xf233eb6f, 0xb1a584cc, 0xccc30dc7, 0x47d1db51, 0xd55653de, 0x70a84fa1, 0x57473c12, 0xf76f0288,
    0x2c077f0a, 0xda0dcad0, 0xfbb86f6c, 0xfdc4cf00, 0x688a020d, 0xe676c6a6, 0x8cd6338b, 0x1a3c8d0e,
    0xcce8b06b, 0x6ad0ed0b, 0xa0522717, 0xdc71ac83, 0x2285db71, 0xd5b4dda6, 0x736f8650, 0x6560306c,
    0x617ce2a6, 0xe423417e, 0x0a40e143, 0x544e4032, 0x88dffb2a, 0x716c1ae0, 0x4c467a88, 0x05b23bb3,
    0xe1d0b866, 0xbaa3dcb8, 0xae3374d3, 0xc3381a50, 0x1702f75b, 0xfe6da368, 0xf0b4cf48, 0x4e0ffbb8,
    0x72aad10d, 0x26c53a3d, 0xf2bce0f6, 0xb4557581, 0x4a257fdd, 0x8c3182a2, 0xab0b3b86, 0x3d5dfb14,
    0x4f103634, 0xd37b52d7, 0x444eff16, 0xeb0a33d1, 0x6ca86f6e, 0x00284ba7, 0x08387cfa, 0x5fb37586,
];
const V5_SBOX_HEX: &str = "53290fe9e51f316f90f74a7e034d367784ab49237cd0135cdc632c322fd3be0e2624a417ecd9151a7ff64f60730a87f9445ec6ada2f865d22b696c4188f24c0df37b75510b939f6bc2fe6883e68bc8c722181ba0bdb08c9871b50c9a16b46eea8eed20ba4b8a14e0fcf1468dbbef05a93e5a9d7dcf06898635c1fd99f5de287a80c594daaab19b6279fbd75070cb52eb2555c456e39e7839853874e2f0013ac0b64742d8ca10e4b79c955de8b843ce4ed464a6a72ed508091c92e7b3eedd1e1dd12afac321618fa3d65f9167c982f43d66a53c6a1997585b346dbf9672ff37cdbc073b2dae11453304df00815476b2a13fccdb30b957a8acafe127400248591238922563e36406d37a24100b7902a028044e218453c2a399199c9d13dc40c55ba67e502273850ebdc1a2e2188b8f2d9e3cb909b8c46a2a9f4a6dd93007eafa65b7b3a881aa908cc74f0ad76bbbb58617c37012ca05a469fd44e62eecf1e4272ce860c0ae5eadf99b20d8f0234174006f3f110d7657d01645d4eff8f71471cbfe1cb2f52648727bf3c9de55153e031b4d61757db63dbf7782eeafe9018a8891362fb14759ac32bab03b349aeb5a377c5156be4c8dfbe13a684bda39cf836697c894545fe0f2491acea9fc6252f4ff1e0fe72bd2df6e67a7f635e5bcc6d1a5dd951d89960887a18eb40c785cdb1f80ed42299333ab98cdd67f316cd54346585dccd759fb722789b08807cc0fda293f7e5e1819bb0353517020b31d3d00374952bea2c421e862040a9ec892a05b266b7a0d0cc316f483b81af39715657ffe32ad8de0c13077646035236ee5363e5f900e9a7cf850a81cd9960b6df73317226f99eaa6fff15cec34acb98246639b918ab2851466a7cdfc4ad1b52c2ae95a58d3734e47ddd5b7560193f644ef9c408b7dee39b4d6aabf4de761e3252d4c7ba3843187745d55e6a5db05d42b45caed43c0c5d0b64bfa9d94a4a9d8f2f0e1a108dcfd288fd2bc1fc7bd675412138169cb09249875ba3b68cfb11180afae104fc9789571c6dfce02413886796ae21e3c488cc21b9f423a066c2eabf98e2fdeeb5776e4f5d09a515ba58cbbab3e37b09fd4f6d9244df80512e84cd7956be301cf64f1429d58577cc241f3a2c655144f81aaf95a4e108da894b38970561ae9002619fbbac91fa922ed202bfc62cb08e0de2a7f3631435f8b47c8a3c563b4db4071ce74c46da6fa696a9e282d1e825d663b93bfd56c48dce1884bb10fccea063929f746443fd830a4232e53da21a1f2d1bdfebc3a02c10a1b8ad31d04fd616590d272ac737e98eb33af60528716bee78ec0ee8699031177277d9cff32542c67caf5f44591681335ae0e178f3409a7803db83892dde5b9b7f0c750e24aef077badd678a09b850b84ec1597e4963cb5e675df1c0d6fb618496ecd76c35c798325590c2fb27a5e";

fn v5_varint(mut n: u64, out: &mut Vec<u8>) {
    while n > 127 {
        out.push(((n & 127) | 128) as u8);
        n >>= 7;
    }
    out.push(n as u8);
}

enum V5Field<'a> {
    Sint(u32, i64),
    Float(u32, f32),
    Bytes(u32, &'a [u8]),
}

fn v5_proto(fields: &[V5Field<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for f in fields {
        match f {
            V5Field::Sint(tag, val) => {
                v5_varint((*tag as u64) * 8, &mut out);
                let n = *val as i128;
                let zz = if n < 0 { ((-n) * 2 - 1) as u64 } else { (n * 2) as u64 };
                v5_varint(zz, &mut out);
            }
            V5Field::Float(tag, val) => {
                v5_varint((*tag as u64) * 8 + 5, &mut out);
                out.extend_from_slice(&val.to_le_bytes());
            }
            V5Field::Bytes(tag, bytes) => {
                if !bytes.is_empty() {
                    v5_varint((*tag as u64) * 8 + 2, &mut out);
                    v5_varint(bytes.len() as u64, &mut out);
                    out.extend_from_slice(bytes);
                }
            }
        }
    }
    out
}

fn get_iv(initial: u32, bytes: &[u8]) -> u32 {
    let mut value = initial;
    for (i, &b) in bytes.iter().enumerate() {
        value = if (i & 1) == 0 {
            (value >> 4) ^ value ^ (value << 6) ^ (b as u32)
        } else {
            !((value >> 7) ^ value ^ ((b as u32) | (value << 12)))
        };
    }
    value
}

pub fn v5_branch(query: &[u8], body: &[u8], ts: u32) -> u32 {
    let step1 = get_iv(0x20230928, query);
    let step2 = get_iv(step1, body);
    let step3 = get_iv(step2, &ts.to_le_bytes());
    step3 & 15
}

fn sum_md5(bytes: &[u8]) -> u32 {
    let mut check: u32 = 0x20220420;
    for i in 0..12 {
        let temp = (check >> if (i & 1) == 0 { 3 } else { 5 }) ^ check;
        check = (if (i & 1) == 0 {
            (bytes[i] as u32) ^ (check << 7)
        } else {
            !((bytes[i] as u32) | (check << 11))
        }) ^ temp;
    }
    (check | 4) ^ 0x0100_0000
}

pub fn hash_f13(query: &[u8], body: &[u8], ts: u32) -> anyhow::Result<[u8; 20]> {
    if v5_branch(query, body, ts) != 12 {
        anyhow::bail!("Unsupported v5 hash branch");
    }
    let seed: u32 = 0x9d4a97c2;
    let count = seed.wrapping_add(ts);
    let mut table = [0u32; 64];
    for i in 0..64 {
        table[i] = V5_HASH_TABLE[i].rotate_right(count.wrapping_add(1) & 31);
    }
    let shift = count.wrapping_add(2) & 7;
    let pad: [u8; 4] = [0xfa, 0x45, 0x61, 0xd7].map(|v| (((v as u32) | ((v as u32) << 8)) >> shift) as u8);

    let mut data = Vec::with_capacity(query.len() + body.len() + 16);
    data.extend_from_slice(query);
    data.extend_from_slice(body);
    data.extend_from_slice(&ts.to_le_bytes());
    data.extend_from_slice(&pad);
    data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0]);

    let mut schedule = Vec::with_capacity(128);
    for c in data.chunks_exact(4) {
        schedule.push(u32::from_be_bytes(c.try_into().unwrap()));
    }
    for i in 0..112 {
        let x = schedule[i + 1];
        let y = schedule[i + 14];
        let val = schedule[i]
            .wrapping_add(schedule[i + 9])
            .wrapping_add(x.rotate_left(14) ^ x.rotate_left(25) ^ (x >> 3))
            .wrapping_add(y.rotate_left(13) ^ y.rotate_left(15) ^ (y >> 10));
        schedule.push(val);
    }
    let initial: [u32; 8] = [
        0x7aba4fc8, 0x67166507, 0x6403fa00, 0x340f512f,
        984304912, 3005047866, 2874125293, 2152413264,
    ]
    .map(|v: u32| v.rotate_right(count & 31));
    let mut state = initial;
    for i in 0..96u32 {
        let base = seed.wrapping_add(i);
        let n1 = ((state[4] ^ state[0]) & state[1]) ^ state[4];
        let n2 = state[1].rotate_left(26) ^ state[1].rotate_left(21) ^ state[1].rotate_left(7);
        let n4 = schedule[(base & 127) as usize]
            .wrapping_add(n1)
            .wrapping_add(n2)
            .wrapping_add(table[(base & 63) as usize])
            .wrapping_add(state[6]);
        let n5 = state[3].rotate_left(30) ^ state[3].rotate_left(19) ^ state[3].rotate_left(10);
        let n6 = (state[3] & state[5]) | ((state[3] | state[5]) & state[2]);
        let old = state[7];
        state.rotate_right(1);
        state[7] = n5.wrapping_add(n6).wrapping_add(n4);
        state[0] = old.wrapping_add(n4);
    }
    let mut output = [0u8; 32];
    for i in 0..8 {
        output[i * 4..(i + 1) * 4].copy_from_slice(&state[i].wrapping_add(initial[i]).to_be_bytes());
    }
    let mut folded = [0u8; 16];
    for i in 0..16 {
        folded[i] = output[i] ^ output[i + 16];
    }
    let tail = (sum_md5(&folded) | 0x20).to_le_bytes();
    let mut res = [0u8; 20];
    res[..16].copy_from_slice(&folded);
    res[16..20].copy_from_slice(&tail);
    Ok(res)
}

struct CarrierV5 {
    box_tbl: [u8; 256],
    con: [usize; 4],
    order: [usize; 16],
    keys: [[u8; 4]; 12],
}

impl CarrierV5 {
    fn new(key: [u8; 16], ts: u32) -> Self {
        let sbox_all = hex::decode(V5_SBOX_HEX).unwrap();
        let word = (ts & 3) as usize;
        let mut box_tbl = [0u8; 256];
        box_tbl.copy_from_slice(&sbox_all[word * 256..(word + 1) * 256]);
        let con = [[2, 0, 3, 1], [1, 3, 2, 0], [3, 2, 1, 0], [2, 3, 1, 0]][word];
        let order = [
            [0, 9, 14, 15, 4, 13, 2, 7, 8, 1, 6, 3, 12, 5, 10, 11],
            [0, 9, 14, 11, 4, 13, 2, 3, 8, 1, 6, 15, 12, 5, 10, 7],
            [0, 9, 14, 3, 4, 13, 2, 15, 8, 1, 6, 11, 12, 5, 10, 7],
            [0, 9, 14, 15, 4, 13, 2, 3, 8, 1, 6, 11, 12, 5, 10, 7],
        ][word];
        let initial = [0xbbb5de72u32, 0xd4638d5b, 0x92a5f73b, 0x89f8a1c9][word];
        let init_le = initial.to_le_bytes();
        let mut expanded = [0u8; 48];
        for i in 0..16 {
            expanded[i] = init_le[i & 3] ^ key[i];
        }
        let mut rounds = 8u32;
        for i in 4..12 {
            let at = 4 * (i - 1);
            let mut a = expanded[at];
            let mut b = expanded[at + 1];
            let mut c = expanded[at + 2];
            let mut d = expanded[at + 3];
            if (i & 3) == 0 {
                let temp = (((initial >> (rounds & 24)) as u8) ^ box_tbl[b as usize]) & 255;
                b = box_tbl[c as usize];
                c = box_tbl[d as usize];
                d = box_tbl[a as usize];
                a = temp;
            }
            rounds += 2;
            expanded[at + 4] = a ^ expanded[at - 12];
            expanded[at + 5] = b ^ expanded[at - 11];
            expanded[at + 6] = c ^ expanded[at - 10];
            expanded[at + 7] = d ^ expanded[at - 9];
        }
        let mut keys = [[0u8; 4]; 12];
        for i in 0..12 {
            keys[i].copy_from_slice(&expanded[i * 4..(i + 1) * 4]);
        }
        Self { box_tbl, con, order, keys }
    }

    fn block(&self, value: &[u8; 16]) -> [u8; 16] {
        let mut rows = [[0u8; 4]; 4];
        for i in 0..4 {
            rows[i].copy_from_slice(&value[i * 4..(i + 1) * 4]);
        }
        let add = |rows: &mut [[u8; 4]; 4], offset: usize| {
            for i in 0..4 {
                for j in 0..4 {
                    rows[i][j] ^= self.keys[offset + i][self.con[j]];
                }
            }
        };
        add(&mut rows, 0);
        for round in 1..=2 {
            let mut before = [[0u8; 4]; 4];
            for i in 0..4 {
                for j in 0..4 {
                    before[i][j] = self.box_tbl[rows[i][j] as usize];
                }
            }
            let mut flat = [0u8; 16];
            for (idx, &ci) in self.con.iter().enumerate() {
                flat[idx * 4..(idx + 1) * 4].copy_from_slice(&before[ci]);
            }
            for i in 0..4 {
                for j in 0..4 {
                    rows[i][j] = flat[self.order[i * 4 + j]];
                }
            }
            if round == 1 {
                let old = rows;
                for i in 0..4 {
                    for j in 0..4 {
                        rows[i][j] = old[i][self.con[j]];
                    }
                }
                let xt = |x: u8| -> u8 { (x << 1) ^ if (x & 128) != 0 { 0x1b } else { 0 } };
                for i in 0..4 {
                    let t = rows[0][i] ^ rows[1][i] ^ rows[2][i] ^ rows[3][i];
                    let u = rows[0][i];
                    rows[0][i] ^= t ^ xt(rows[0][i] ^ rows[1][i]);
                    rows[1][i] ^= t ^ xt(rows[1][i] ^ rows[2][i]);
                    rows[2][i] ^= t ^ xt(rows[2][i] ^ rows[3][i]);
                    rows[3][i] ^= t ^ xt(rows[3][i] ^ u);
                }
            }
            add(&mut rows, round * 4);
        }
        for i in 0..4 {
            for j in 0..4 {
                rows[i][j] ^= self.keys[4 + i][j];
            }
        }
        let mut out = [0u8; 16];
        for i in 0..4 {
            out[i * 4..(i + 1) * 4].copy_from_slice(&rows[i]);
        }
        out
    }

    fn encrypt(&self, source: &[u8], iv: [u8; 16]) -> Vec<u8> {
        let wire = [6u8, 5, 3, 4, 2, 7, 1, 0];
        let compact = [1u8, 7, 3, 6, 2, 0, 4, 5];
        let mut plaintext = [0u8; 32];
        for i in 0..31 {
            for j in 0..8 {
                plaintext[i] |= ((source[i * 8 + j] >> wire[j]) & 1) << compact[j];
            }
        }
        plaintext[31] = 1;
        let mut x0 = [0u8; 16];
        for i in 0..16 {
            x0[i] = plaintext[i] ^ iv[i];
        }
        let first = self.block(&x0);
        let mut x1 = [0u8; 16];
        for i in 0..16 {
            x1[i] = plaintext[16 + i] ^ first[i];
        }
        let second = self.block(&x1);
        let mut key = [0u8; 32];
        key[..16].copy_from_slice(&first);
        key[16..].copy_from_slice(&second);
        let mut output = source.to_vec();
        for i in 0..31 {
            for j in 0..8 {
                let at = i * 8 + j;
                output[at] = (output[at] & !(1u8 << wire[j])) | (((key[i] >> compact[j]) & 1) << wire[j]);
            }
        }
        let mut res = Vec::with_capacity(1 + output.len());
        res.push(key[31]);
        res.extend_from_slice(&output);
        res
    }
}

fn xmxor(data: &[u8], key: &[u8; 32]) -> Vec<u8> {
    let n = data.len();
    let mut encoded = vec![0u8; n];
    for i in 0..n {
        let at = (i * 4) & 28;
        let d0 = key[at];
        let d1 = key[at + 1];
        let mut value = (!(((data[i].rotate_left(4)).wrapping_add(d0)))) ^ d1;
        value = value.rotate_left(3);
        encoded[n - i - 1] = !((value.wrapping_add(d1)) ^ d0);
    }
    let last = encoded[n - 1] ^ encoded[n - 2];
    let first = encoded[0];
    encoded[0] = (!last).wrapping_add(first);
    encoded[1] = (encoded[0] ^ encoded[n - 1] ^ 254).wrapping_add(encoded[1]);
    encoded[2] = encoded[2].wrapping_add((last.wrapping_sub(first)) ^ encoded[1].rotate_left(3) ^ 2);
    for i in 0..(n - 4) {
        let temp = encoded[i + 2].rotate_left(3) ^ encoded[i + 1] ^ ((i + 3) as u8);
        encoded[i + 3] = (!temp).wrapping_add(encoded[i + 3]);
    }
    encoded[n - 1] ^= encoded[n - 2];
    let mut sum: u8 = 0;
    for i in 1..n {
        sum = sum.wrapping_add(encoded[i]);
    }
    encoded[0] = (encoded[0] ^ encoded[1]).wrapping_add(sum);
    encoded
}

fn helios(ts: u32, nonce: u32) -> String {
    let nonce_le = nonce.to_le_bytes();
    let mut md5_in = Vec::with_capacity(8);
    md5_in.extend_from_slice(&nonce_le);
    md5_in.extend_from_slice(b"8662");
    let ascii_hex = hex::encode(md5_bytes(&md5_in));
    let ascii = ascii_hex.as_bytes();
    let mut words = std::collections::VecDeque::from([
        u64::from_le_bytes(ascii[0..8].try_into().unwrap()),
        u64::from_le_bytes(ascii[8..16].try_into().unwrap()),
        u64::from_le_bytes(ascii[16..24].try_into().unwrap()),
        u64::from_le_bytes(ascii[24..32].try_into().unwrap()),
    ]);
    let mut table = Vec::with_capacity(35);
    table.push(words[0]);
    let mut b0 = words.pop_front().unwrap();
    let mut b8 = words.pop_front().unwrap();
    for i in 0..34u64 {
        let mut v = b8.rotate_right(8).wrapping_add(b0) ^ i;
        words.push_back(v);
        v ^= b0.rotate_right(61);
        table.push(v);
        b0 = v;
        b8 = words.pop_front().unwrap();
    }
    let text = format!("{}-646637794-8662", ts);
    let data = pad16(text.as_bytes());
    let mut output = Vec::with_capacity(4 + data.len());
    output.extend_from_slice(&nonce_le);
    for chunk in data.chunks_exact(16) {
        let mut a = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let mut b = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        for rk in table.iter().take(34) {
            b = rk ^ a.wrapping_add(b.rotate_right(8));
            a = b ^ a.rotate_right(61);
        }
        output.extend_from_slice(&a.to_le_bytes());
        output.extend_from_slice(&b.to_le_bytes());
    }
    B64.encode(output)
}

pub fn encode_v5_param(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.as_bytes() {
        let c = *b;
        let unreserved = c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'*' | b'~');
        if unreserved {
            out.push(c as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", c));
        }
    }
    out
}

#[derive(Clone, Debug)]
pub struct V5DeviceIdentity {
    pub device_id: String,
    pub iid: String,
    pub cdid: String,
    pub version_name: String,
    pub channel: String,
    pub os_version: String,
    pub device_type: String,
    pub device_brand: String,
    pub device_token: String,
    pub process_started_ms: i64,
}

pub fn sign_playback_v5(
    base: &str,
    values: &[(String, String)],
    body: Option<&[u8]>,
    now_ms: i64,
    field21: u16,
    identity: &V5DeviceIdentity,
) -> anyhow::Result<(String, BTreeMap<String, String>)> {
    let parsed = Url::parse(base)?;
    if parsed.scheme() != "https" {
        anyhow::bail!("V5 base must be HTTPS");
    }
    let has_body = body.is_some();
    let body_hash = if let Some(b) = body {
        let mut dec = GzDecoder::new(b);
        let mut tmp = Vec::new();
        dec.read_to_end(&mut tmp)?;
        md5_bytes(b)
    } else {
        md5_bytes(&[])
    };

    let ts = (now_ms / 1000) as u32;

    for offset in 0..1024i64 {
        let ticket = (now_ms + offset).to_string();
        let mut query = String::new();
        for (k, v) in values {
            if !query.is_empty() {
                query.push('&');
            }
            let val = if k == "ts" { ts.to_string() } else { v.clone() };
            query.push_str(&encode_v5_param(k));
            query.push('=');
            query.push_str(&encode_v5_param(&val));
        }
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str("_rticket=");
        query.push_str(&encode_v5_param(&ticket));

        let query_hash = sm3_hash(query.as_bytes());
        if v5_branch(&query_hash, &body_hash, ts) != 12 {
            continue;
        }
        let f13 = hash_f13(&query_hash, &body_hash, ts)?;

        let brand = if identity.device_brand.is_empty() { "HONOR" } else { &identity.device_brand };
        let flags = [0u8; 8];
        let env_launch = 100 + (OsRng.next_u32() % 21) as i64;
        let env_pid = 10001 + (OsRng.next_u32() % 2000) as i64;

        let device_buf = v5_proto(&[
            V5Field::Sint(1, 1),
            V5Field::Sint(2, 2),
            V5Field::Bytes(3, b"8662"),
            V5Field::Bytes(4, identity.device_id.as_bytes()),
            V5Field::Bytes(5, identity.device_token.as_bytes()),
            V5Field::Bytes(6, b"!noperm!"),
            V5Field::Sint(7, -888888),
            V5Field::Sint(8, -888888),
            V5Field::Sint(9, 3),
            V5Field::Sint(10, -888888),
            V5Field::Bytes(11, b"!notset!"),
            V5Field::Bytes(12, b"Asia/Shanghai,8"),
            V5Field::Bytes(13, b"zh_CN"),
            V5Field::Sint(14, 4),
            V5Field::Float(16, 0.0),
            V5Field::Float(17, 0.0),
            V5Field::Float(18, 0.0),
            V5Field::Float(19, 0.0),
            V5Field::Float(20, 0.0),
            V5Field::Float(21, 0.0),
            V5Field::Bytes(22, identity.os_version.as_bytes()),
            V5Field::Sint(23, 41),
            V5Field::Sint(24, 36),
            V5Field::Sint(25, identity.process_started_ms),
            V5Field::Sint(26, identity.process_started_ms),
            V5Field::Sint(27, identity.process_started_ms),
            V5Field::Sint(28, now_ms),
            V5Field::Sint(29, -1),
            V5Field::Bytes(30, identity.device_type.as_bytes()),
            V5Field::Bytes(31, brand.as_bytes()),
            V5Field::Bytes(32, identity.device_type.as_bytes()),
            V5Field::Bytes(33, identity.device_type.as_bytes()),
            V5Field::Bytes(34, brand.as_bytes()),
            V5Field::Bytes(35, brand.as_bytes()),
            V5Field::Bytes(36, brand.as_bytes()),
            V5Field::Sint(38, 31),
        ]);
        let env_inner13 = v5_proto(&[
            V5Field::Sint(1, ts as i64),
            V5Field::Sint(2, -2),
            V5Field::Sint(4, 200),
        ]);
        let env_buf = v5_proto(&[
            V5Field::Sint(1, env_launch),
            V5Field::Sint(2, 247235599),
            V5Field::Sint(3, 247235596),
            V5Field::Sint(5, 7),
            V5Field::Bytes(6, b"v04.10.03.04-bugfix"),
            V5Field::Sint(7, env_pid),
            V5Field::Bytes(8, identity.channel.as_bytes()),
            V5Field::Bytes(12, &device_buf),
            V5Field::Bytes(13, &env_inner13),
            V5Field::Bytes(14, identity.version_name.as_bytes()),
        ]);
        let f15 = v5_proto(&[
            V5Field::Sint(1, 305),
            V5Field::Sint(2, 4),
            V5Field::Sint(3, 694367),
            V5Field::Sint(5, 1621072674),
        ]);
        let message = v5_proto(&[
            V5Field::Bytes(1, &V5_MAGIC),
            V5Field::Sint(2, 5),
            V5Field::Sint(3, OsRng.next_u32() as i64),
            V5Field::Bytes(4, b"8662"),
            V5Field::Bytes(5, identity.device_id.as_bytes()),
            V5Field::Bytes(6, b"646637794"),
            V5Field::Bytes(7, identity.version_name.as_bytes()),
            V5Field::Bytes(8, b"v04.10.03-ml-android"),
            V5Field::Sint(9, 0x040a0300),
            V5Field::Bytes(10, &flags),
            V5Field::Sint(12, ts as i64),
            V5Field::Bytes(13, &f13),
            V5Field::Bytes(14, &query_hash[..6]),
            V5Field::Bytes(15, &f15),
            V5Field::Bytes(16, identity.device_token.as_bytes()),
            V5Field::Sint(17, ts as i64),
            V5Field::Bytes(20, b"none"),
            V5Field::Sint(21, field21 as i64),
            V5Field::Bytes(23, &env_buf),
            V5Field::Bytes(24, br#"{"cmr":16777216,"cmr2":16777216,"un_h":11,"vpn":0,"kd":0,"dyn":"","do":1,"tk":true}"#),
        ]);

        let nonce = OsRng.next_u32();
        let high = (nonce >> 16) & 255;
        let mut h_in = Vec::with_capacity(68);
        h_in.extend_from_slice(&V5_SIGN_KEY);
        h_in.extend_from_slice(&nonce.to_le_bytes());
        h_in.extend_from_slice(&V5_SIGN_KEY);
        let hash = sm3_hash(&h_in);
        let seed_val = !(((high << 11) | (nonce >> 24)) ^ (high >> 5) ^ high);
        let seed = seed_val.to_le_bytes();

        let xm = xmxor(&message, &hash);
        let mut transformed = Vec::with_capacity(8 + xm.len());
        transformed.extend_from_slice(&flags);
        transformed.extend_from_slice(&xm);
        transformed.reverse();
        for (i, b) in transformed.iter_mut().enumerate() {
            *b ^= seed[(!i) & 3];
        }
        let check: u32 = 0x18000001 | (((query_hash[0] as u32) & 63) << 14) | (((f13[0] as u32) & 63) << 8);
        let mut packed = Vec::with_capacity(11 + transformed.len());
        packed.push(0xca);
        packed.extend_from_slice(&OsRng.next_u32().to_le_bytes());
        packed.extend_from_slice(&check.to_le_bytes());
        packed.extend_from_slice(&transformed);
        packed.push((nonce >> 16) as u8);
        packed.push((nonce >> 24) as u8);

        let carrier = CarrierV5::new(md5_bytes(&V5_SIGN_KEY[..16]), ts);
        let encrypted = carrier.encrypt(&packed, md5_bytes(&V5_SIGN_KEY[16..]));
        let mut prefix = Vec::with_capacity(20);
        prefix.extend_from_slice(&5u32.to_le_bytes());
        prefix.extend_from_slice(&V5_MAGIC);
        let time_le = ts.to_le_bytes();
        for (i, b) in prefix.iter_mut().enumerate() {
            *b ^= time_le[i & 3];
        }
        let mut medusa_bytes = Vec::with_capacity(prefix.len() + 4 + encrypted.len());
        medusa_bytes.extend_from_slice(&prefix);
        medusa_bytes.push(nonce as u8);
        medusa_bytes.push((nonce >> 8) as u8);
        medusa_bytes.push(0);
        medusa_bytes.push(1);
        medusa_bytes.extend_from_slice(&encrypted);

        let mut headers = BTreeMap::new();
        headers.insert("x-khronos".to_string(), ts.to_string());
        headers.insert("x-helios".to_string(), helios(ts, OsRng.next_u32()));
        headers.insert("x-medusa".to_string(), B64.encode(medusa_bytes));
        if has_body {
            headers.insert("x-ss-stub".to_string(), hex::encode_upper(body_hash));
        }
        return Ok((format!("{}?{}", parsed.as_str(), query), headers));
    }
    anyhow::bail!("Unable to select V5 playback signature branch within 1024 tickets")
}

// ===== V3 搜索签名实现（移植 app-source.js: x-gorgon / AesV3 / Medusa V3 / Helios V3） =====
const V3_SBOX_B64: &str = "+n0Ia5xZs0sEXznQOEqRmQBnpiCf9U2Ccybu3xhmgzOAAxn72f6uqqmwUsYL83klTni0NqxdGieeiNu9PGPsSRXBMB/cuFbUbM3KCUPINaPvHvSW0vwOcnuUhNHqRVpiAj/TEoE0K91+5ijypUYTATsh9mE3KSoN7Yyvv51cuyR2D3XkU4nhmI2xmmVwT1RMWKtub4sjxAcRDLrPoKSO2AU9FLLadMPX577Wf95IFj6FkKFVt3dCIsmGUC4X+WQxLJvxbRxEaOPpqJOXyzJX6+Vxaq3AzMfF/WAdoi1Hp+JRaV56zgpBtpWP97mH4DoGEIq1+FvV8LyS/3wvwugbQOwb2r26mJEMsiuDQTRn+wrYdrVGBVlhI3WQhyrjUBVMrLF5667llUcEaPCGPVGLD8qO5LlO8hKCvA7V9+8oJc9bXelqVQLhM76T5/WtnT45JKji+hdX0HoNCDDWuKON/QeaxB5uImSX0h2wv0VmP2zd2yeApxHcpsVS+MC2yFwAc2B7oBkTqsk1SEvTpM2fmfMQREBUfin0Bh+iq6EvPPavhWI2IX9e3yAas7Tm/3KEj2UmlFp36kN4x0rMLBRrxuh0U/zUHM4xcAMYjJY4MonxOl/X+alpt2M3WMI7w3HLnpIBigtNiJu7T21v4P6lSd5WFgntnMEt7oF92XzRLkJbTcGmXepE/UVOG6E/0YnhfS+q26utWcuxzpooyeD2cDlK1/8w9d28VzsRjbLuALbmGlp8+d7EzS6Au7lMpZ+ECMZvQmzwJ+eLOpxR+2chdUExp8ogQyq3v9l68rX4jCwjg0+PYKAEEzcU4wHFY2ZcdIHfWL1okD3SszT0GZMyKdZJrg1L2AeerB4tC0C4crp2EHGo5FYdSP7lwkeR2ocmnR+Ia8CYviUJlzOjhRZef9xuVOn3qcjow3fQgivsAmKKkg4+sA8F8/GWeDiGNhg8JM8KtFPMYWWkx5TVFX5t73kiNRJqjlIGVXtGZFCV4gzt0xcDopuZ6xz8r9Rzafpf9ywev8jh8592gHFIqpStZPuJxmDDMrNN0uBE3V+oscdoIzTJbRJ/t+sVvqnReJOgDJKk10fjisJwqyZBmnmn2BSFj8BvVtCMEbkuPOKdzw7eA11GPs04Qw8zWtkaZWwiO/wwpojqN6K0jY5RnNZA7vn4hPSul+nKCkVnVwQvg1zVxcSCtqORmB9KrJaBbssbCQivGJVJfVTt+hYxOtq4ZvWl8f4QAQZ0zGPffCgl9s6yT4vlvIdpu4YhBwA25wtQWZsc6GJYGWHyvSdeuh3mmUI9DSq13Fsp8C1MU3tqc04/df9LoTUXVXI5INOw/e8C7Hd+5CvbkMEFnnrUUmskEw==";
const V3_IV_LIST: [u32; 6] = [0xc4a78580, 0xb3c0fd39, 0xc58c5686, 0xc9aa3ba7, 0xf5a7adf2, 0x963c2ed1];
const V3_CHOSEN: [[usize; 11]; 6] = [
    [101, 5, 7, 6, 3, 2, 1, 0, 5, 4, 3],
    [96, 0, 6, 7, 5, 3, 2, 1, 5, 4, 4],
    [96, 7, 6, 2, 1, 4, 0, 5, 4, 3, 5],
    [99, 3, 6, 2, 4, 5, 1, 0, 0, 7, 6],
    [96, 0, 5, 6, 7, 3, 1, 2, 5, 4, 4],
    [100, 2, 0, 3, 5, 4, 6, 7, 2, 1, 5],
];

pub fn branch_v3(query_part: &str, body: Option<&[u8]>, khronos: u32) -> u32 {
    let body_md5 = body.map(md5_bytes).unwrap_or([0u8; 16]);
    let q_sm3 = sm3_hash(query_part.as_bytes());
    let s1 = get_iv(0x20230928, &q_sm3);
    let s2 = get_iv(s1, &body_md5);
    let iv = get_iv(s2, &khronos.to_le_bytes());
    let low = iv & 15;
    low - (((low * 171) >> 9) * 3)
}

fn hash_f13_v3_branch0(query_sm3: &[u8; 32], body_md5: &[u8; 16], ts_bytes: &[u8; 4], khronos: u32) -> [u8; 20] {
    let iv = get_iv(get_iv(get_iv(0x20230928, query_sm3), body_md5), ts_bytes);
    let low = iv & 15;
    let iv_v0 = ((low * 171) >> 9) as usize;
    let branch = low - (iv_v0 as u32) * 3;
    if branch != 0 {
        let mut combined = Vec::with_capacity(48);
        combined.extend_from_slice(query_sm3);
        combined.extend_from_slice(body_md5);
        let sum = sum_md5(&combined);
        let mut res = [0u8; 20];
        res[..16].copy_from_slice(&query_sm3[..16]);
        res[16..20].copy_from_slice(&sum.to_le_bytes());
        return res;
    }
    let iv_v1 = V3_IV_LIST[iv_v0];
    let count_v1 = iv_v1.wrapping_add(khronos).wrapping_add(1) & 255;
    let count_v2 = iv_v1.wrapping_add(khronos);
    let mut tt = [0u32; 64];
    for i in 0..64 {
        tt[i] = V5_HASH_TABLE[i].rotate_right(count_v1 & 31);
    }
    let n0 = count_v2.wrapping_add(2) & 7;
    let pad: [u8; 4] = [0xfa, 0x45, 0x61, 0xd7].map(|v| (((v as u32) | ((v as u32) << 8)) >> n0) as u8);
    let mut data = Vec::with_capacity(64);
    data.extend_from_slice(query_sm3);
    data.extend_from_slice(body_md5);
    data.extend_from_slice(ts_bytes);
    data.extend_from_slice(&pad);
    data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0]);

    let mut di = Vec::with_capacity(128);
    for c in data.chunks_exact(4) {
        di.push(u32::from_be_bytes(c.try_into().unwrap()));
    }
    let mut di0 = di[0];
    for i in 0..112 {
        let di1 = di[i + 1];
        let di14 = di[i + 14];
        let r1 = di1.rotate_left(14) ^ di1.rotate_left(25) ^ (di1 >> 3);
        let r2 = di14.rotate_left(13) ^ di14.rotate_left(15) ^ (di14 >> 10);
        di.push(di0.wrapping_add(di[i + 9]).wrapping_add(r1).wrapping_add(r2));
        di0 = di1;
    }
    let init: [u32; 8] = [
        0x7aba4fc8, 0x67166507, 0x6403fa00, 0x340f512f,
        984304912, 3005047866, 2874125293, 2152413264,
    ]
    .map(|v: u32| v.rotate_right(count_v2 & 31));
    let ch = V3_CHOSEN[iv_v0];
    let mut d = init;
    for i in 0..ch[0] {
        let base = iv_v1.wrapping_add(i as u32);
        let n0v = di[(base & 127) as usize];
        let n1 = ((d[ch[3]] ^ d[ch[4]]) & d[ch[1]]) ^ d[ch[3]];
        let n2 = d[ch[1]].rotate_left(26) ^ d[ch[1]].rotate_left(21) ^ d[ch[1]].rotate_left(7);
        let n4 = n0v.wrapping_add(n1).wrapping_add(n2).wrapping_add(tt[(base & 63) as usize]).wrapping_add(d[ch[5]]);
        let n5 = d[ch[2]].rotate_left(30) ^ d[ch[2]].rotate_left(19) ^ d[ch[2]].rotate_left(10);
        let n6 = (d[ch[2]] & d[ch[6]]) | ((d[ch[2]] | d[ch[6]]) & d[ch[7]]);
        let n7 = n5.wrapping_add(n6);
        let old = d[ch[9]];
        d.rotate_right(1);
        d[ch[10]] = n7.wrapping_add(n4);
        d[ch[8]] = old.wrapping_add(n4);
    }
    let mut ret = [0u8; 32];
    for i in 0..8 {
        ret[i * 4..(i + 1) * 4].copy_from_slice(&d[i].wrapping_add(init[i]).to_be_bytes());
    }
    let mut folded = [0u8; 16];
    for i in 0..16 {
        folded[i] = ret[i] ^ ret[i + 16];
    }
    let tail = sum_md5(&folded).to_le_bytes();
    let mut res = [0u8; 20];
    res[..16].copy_from_slice(&folded);
    res[16..20].copy_from_slice(&tail);
    res
}

fn rc4_gorgon(data: &[u8], key: &[u8; 8]) -> Vec<u8> {
    let mut s: [u8; 256] = core::array::from_fn(|i| i as u8);
    let mut j: u8 = 0;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % 8]);
        s[i] = s[j as usize];
    }
    let mut i: u8 = 0;
    j = 0;
    let mut out = Vec::with_capacity(data.len());
    for &val in data {
        i = i.wrapping_add(1);
        let x = s[i as usize];
        j = j.wrapping_add(x);
        let y = s[j as usize];
        s[i as usize] = y;
        out.push(val ^ s[(y.wrapping_add(y)) as usize]);
    }
    out
}

pub fn x_gorgon(query: &str, body: Option<&[u8]>, timestamp: u32, random: u16) -> String {
    let q_md5 = md5_bytes(query.as_bytes());
    let b_md5 = body.map(md5_bytes).unwrap_or([0u8; 16]);
    let sdk: u32 = 67503104;
    let mut input = Vec::with_capacity(20);
    input.extend_from_slice(&q_md5[..4]);
    input.extend_from_slice(&b_md5[..4]);
    input.extend_from_slice(&[0u8; 4]);
    input.extend_from_slice(&sdk.to_le_bytes());
    input.extend_from_slice(&timestamp.to_be_bytes());

    let key = [
        0x4a, 0x40, 0x16, (random >> 8) as u8,
        0x47, 0x6c, 0x01, (random & 0xff) as u8,
    ];
    let mut out = rc4_gorgon(&input, &key);
    let len = out.len();
    let orig = out.clone();
    for idx in 0..len {
        let mut v = out[idx];
        v = (v >> 4) | (v << 4);
        let next = if idx + 1 < len { orig[idx + 1] } else { out[0] };
        let rev = (next ^ v).reverse_bits();
        out[idx] = !(rev ^ 20);
    }
    let mut full = Vec::with_capacity(6 + out.len());
    full.extend_from_slice(&[0x84, 0x04, (random & 0xff) as u8, (random >> 8) as u8, 0x40, 0x01]);
    full.extend_from_slice(&out);
    hex::encode(full)
}

struct AesV3 {
    box_tbl: [u8; 256],
    con2: [usize; 4],
    order: [usize; 16],
    keys: [[u8; 4]; 12],
}

impl AesV3 {
    fn new(key: &[u8; 16], khronos: u32) -> Self {
        let sbox_all = B64.decode(V3_SBOX_B64).unwrap();
        let word = (khronos & 3) as usize;
        let mut box_tbl = [0u8; 256];
        box_tbl.copy_from_slice(&sbox_all[word * 256..(word + 1) * 256]);
        let con2 = [[1, 0, 2, 3], [2, 0, 3, 1], [0, 1, 3, 2], [1, 0, 2, 3]][word];
        let order = [
            [0, 9, 14, 11, 4, 13, 2, 7, 8, 1, 6, 15, 12, 5, 10, 3],
            [0, 9, 14, 15, 4, 13, 2, 7, 8, 1, 6, 3, 12, 5, 10, 11],
            [0, 9, 14, 7, 4, 13, 2, 11, 8, 1, 6, 3, 12, 5, 10, 15],
            [0, 9, 14, 11, 4, 13, 2, 7, 8, 1, 6, 15, 12, 5, 10, 3],
        ][word];
        let init = [0xca025ddcu32, 0x823dc546, 0xc9420583, 0xc298225f][word];
        let init_le = init.to_le_bytes();
        let mut expanded = [0u8; 48];
        for i in 0..16 {
            expanded[i] = init_le[i & 3] ^ key[i];
        }
        let mut rounds = 8u32;
        for i in 4..12 {
            let at = 4 * (i - 1);
            let mut a = expanded[at];
            let mut b = expanded[at + 1];
            let mut c = expanded[at + 2];
            let mut d = expanded[at + 3];
            if (i & 3) == 0 {
                let t = ((init >> (rounds & 24)) as u8) ^ box_tbl[b as usize];
                b = box_tbl[c as usize];
                c = box_tbl[d as usize];
                d = box_tbl[a as usize];
                a = t;
            }
            rounds += 2;
            expanded[at + 4] = a ^ expanded[at - 12];
            expanded[at + 5] = b ^ expanded[at - 11];
            expanded[at + 6] = c ^ expanded[at - 10];
            expanded[at + 7] = d ^ expanded[at - 9];
        }
        let mut keys = [[0u8; 4]; 12];
        for i in 0..12 {
            keys[i].copy_from_slice(&expanded[i * 4..(i + 1) * 4]);
        }
        Self { box_tbl, con2, order, keys }
    }

    fn block(&self, value: &[u8; 16]) -> [u8; 16] {
        let mut rows = [[0u8; 4]; 4];
        for i in 0..4 {
            rows[i].copy_from_slice(&value[i * 4..(i + 1) * 4]);
        }
        for i in 0..4 {
            for j in 0..4 {
                rows[i][j] ^= self.keys[i][self.con2[j]];
            }
        }
        for round in 1..=2 {
            let mut sub = [[0u8; 4]; 4];
            for i in 0..4 {
                for j in 0..4 {
                    sub[i][j] = self.box_tbl[rows[i][j] as usize];
                }
            }
            for i in 0..4 {
                rows[i] = sub[self.con2[i]];
            }
            let mut flat = [0u8; 16];
            for i in 0..4 {
                flat[i * 4..(i + 1) * 4].copy_from_slice(&rows[i]);
            }
            for i in 0..16 {
                rows[i / 4][i % 4] = flat[self.order[i]];
            }
            if round == 1 {
                let old = rows;
                for i in 0..4 {
                    for j in 0..4 {
                        rows[i][j] = old[i][self.con2[j]];
                    }
                }
                let xt = |x: u8| -> u8 { (x << 1) ^ if (x & 128) != 0 { 0x1b } else { 0 } };
                for i in 0..4 {
                    let t = rows[0][i] ^ rows[1][i] ^ rows[2][i] ^ rows[3][i];
                    let u = rows[0][i];
                    rows[0][i] ^= t ^ xt(rows[0][i] ^ rows[1][i]);
                    rows[1][i] ^= t ^ xt(rows[1][i] ^ rows[2][i]);
                    rows[2][i] ^= t ^ xt(rows[2][i] ^ rows[3][i]);
                    rows[3][i] ^= t ^ xt(rows[3][i] ^ u);
                }
            }
            for i in 0..4 {
                for j in 0..4 {
                    rows[i][j] ^= self.keys[round * 4 + i][self.con2[j]];
                }
            }
        }
        for i in 0..4 {
            for j in 0..4 {
                rows[i][j] ^= self.keys[4 + i][j];
            }
        }
        let mut out = [0u8; 16];
        for i in 0..4 {
            out[i * 4..(i + 1) * 4].copy_from_slice(&rows[i]);
        }
        out
    }

    fn encrypt(&self, source: &[u8], iv: &[u8; 16]) -> Vec<u8> {
        let mut plaintext = [0u8; 32];
        for i in 0..31 {
            let at = i * 8;
            let n0 = (source[at] >> 4) & 2;
            let n1 = n0 | (source[at + 1] & 64);
            let n2 = n1 | ((source[at + 2] >> 2) & 1);
            let n3 = n2 | ((source[at + 3] << 3) & 128);
            let n4 = n3 | ((source[at + 4] >> 1) & 4);
            let n5 = n4 | ((source[at + 5] << 3) & 16);
            let n6 = n5 | ((source[at + 6] << 5) & 32);
            plaintext[i] = n6 | ((source[at + 7] >> 4) & 8);
        }
        plaintext[31] = 1;
        let mut prev = *iv;
        let mut key = [0u8; 32];
        for b in 0..2 {
            let mut x = [0u8; 16];
            for i in 0..16 {
                x[i] = plaintext[b * 16 + i] ^ prev[i];
            }
            let val = self.block(&x);
            key[b * 16..(b + 1) * 16].copy_from_slice(&val);
            prev = val;
        }
        let mut out = source.to_vec();
        for i in 0..31 {
            let at = i * 8;
            let k = key[i];
            out[at] = (out[at] & 0xdf) | ((k << 4) & 32);
            out[at + 1] = (out[at + 1] & 0xbf) | (k & 64);
            out[at + 2] = (out[at + 2] & 0xfb) | ((k << 2) & 4);
            out[at + 3] = (out[at + 3] & 0xef) | ((k >> 3) & 16);
            out[at + 4] = (out[at + 4] & 0xf7) | (k.wrapping_add(k) & 8);
            out[at + 5] = (out[at + 5] & 0xfd) | ((k >> 3) & 2);
            out[at + 6] = (out[at + 6] & 0xfe) | ((k >> 5) & 1);
            out[at + 7] = (out[at + 7] & 0x7f) | ((k << 4) & 128);
        }
        let mut res = Vec::with_capacity(1 + out.len());
        res.push(key[31]);
        res.extend_from_slice(&out);
        res
    }
}

fn helios_v3(khronos: u32) -> String {
    let random = OsRng.next_u32();
    let nonce_le = random.to_le_bytes();
    let mut md5_in = Vec::with_capacity(8);
    md5_in.extend_from_slice(&nonce_le);
    md5_in.extend_from_slice(b"8662");
    let ascii_hex = hex::encode(md5_bytes(&md5_in));
    let ascii = ascii_hex.as_bytes();
    let mut words = std::collections::VecDeque::from([
        u64::from_le_bytes(ascii[0..8].try_into().unwrap()),
        u64::from_le_bytes(ascii[8..16].try_into().unwrap()),
        u64::from_le_bytes(ascii[16..24].try_into().unwrap()),
        u64::from_le_bytes(ascii[24..32].try_into().unwrap()),
    ]);
    let mut table = Vec::with_capacity(35);
    table.push(words[0]);
    let mut b0 = words.pop_front().unwrap();
    let mut b8 = words.pop_front().unwrap();
    for i in 0..34u64 {
        let mut x8 = b8.rotate_right(8).wrapping_add(b0) ^ i;
        words.push_back(x8);
        x8 ^= b0.rotate_right(61);
        table.push(x8);
        b0 = x8;
        b8 = words.pop_front().unwrap();
    }
    let text = format!("{}-1588093228-8662", khronos);
    let pad = pad16(text.as_bytes());
    let mut out = Vec::with_capacity(4 + pad.len());
    out.extend_from_slice(&nonce_le);
    for chunk in pad.chunks_exact(16) {
        let mut a = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let mut b = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        for rk in table.iter().take(34) {
            b = rk ^ a.wrapping_add(b.rotate_right(8));
            a = b ^ a.rotate_right(61);
        }
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
    }
    B64.encode(out)
}

fn build_medusa_v3(
    query_part: &str,
    body: Option<&[u8]>,
    khronos: u32,
    identity: &V5DeviceIdentity,
    version_name: &str,
    os_api: i64,
) -> String {
    let body_md5 = body.map(md5_bytes).unwrap_or([0u8; 16]);
    let query_sm3 = sm3_hash(query_part.as_bytes());
    let ts_bytes = khronos.to_le_bytes();
    let query_body_ts = hash_f13_v3_branch0(&query_sm3, &body_md5, &ts_bytes, khronos);

    let nested = v5_proto(&[
        V5Field::Sint(1, 111),
        V5Field::Sint(2, 10),
        V5Field::Sint(3, 694367),
        V5Field::Sint(5, 586952199),
    ]);
    let message_rand = OsRng.next_u32() as i64;
    let env_launch = 100 + (OsRng.next_u32() % 21) as i64;
    let env_pid = 10001 + (OsRng.next_u32() % 2000) as i64;
    let dev_proto = v5_proto(&[
        V5Field::Sint(1, 1),
        V5Field::Sint(2, 2),
        V5Field::Bytes(3, b"8662"),
        V5Field::Bytes(4, identity.device_id.as_bytes()),
        V5Field::Bytes(5, identity.device_token.as_bytes()),
        V5Field::Bytes(6, b"!noperm!"),
        V5Field::Sint(7, -888888),
        V5Field::Sint(8, -888888),
        V5Field::Sint(9, 3),
        V5Field::Sint(10, -888888),
        V5Field::Bytes(11, b"!notset!"),
        V5Field::Bytes(12, b"Asia/Shanghai,8"),
        V5Field::Bytes(13, b"zh_CN"),
        V5Field::Sint(14, 4),
        V5Field::Float(16, 0.0),
        V5Field::Float(17, 0.0),
        V5Field::Float(18, 0.0),
        V5Field::Float(19, 0.0),
        V5Field::Float(20, 0.0),
        V5Field::Float(21, 0.0),
        V5Field::Bytes(22, identity.os_version.as_bytes()),
        V5Field::Sint(23, 41),
        V5Field::Sint(24, os_api),
        V5Field::Sint(25, identity.process_started_ms),
        V5Field::Sint(26, identity.process_started_ms),
        V5Field::Sint(27, identity.process_started_ms),
        V5Field::Sint(28, identity.process_started_ms),
        V5Field::Sint(29, -1),
        V5Field::Bytes(30, identity.device_type.as_bytes()),
        V5Field::Bytes(31, identity.device_brand.as_bytes()),
        V5Field::Bytes(32, identity.device_type.as_bytes()),
        V5Field::Bytes(33, identity.device_type.as_bytes()),
        V5Field::Bytes(34, identity.device_brand.as_bytes()),
        V5Field::Bytes(35, identity.device_brand.as_bytes()),
        V5Field::Bytes(36, identity.device_brand.as_bytes()),
        V5Field::Sint(38, 31),
    ]);
    let env = v5_proto(&[
        V5Field::Sint(1, env_launch),
        V5Field::Sint(2, 146331399),
        V5Field::Sint(3, 146331396),
        V5Field::Sint(5, 7),
        V5Field::Bytes(6, b"v04.06.04.03-bugfix"),
        V5Field::Sint(7, env_pid),
        V5Field::Bytes(12, &dev_proto),
        V5Field::Bytes(13, &v5_proto(&[V5Field::Sint(1, khronos as i64), V5Field::Sint(2, -2), V5Field::Sint(4, 200)])),
        V5Field::Bytes(14, version_name.as_bytes()),
    ]);

    let mut qh_in = Vec::with_capacity(query_part.len() + 20);
    qh_in.extend_from_slice(query_part.as_bytes());
    qh_in.extend_from_slice(&body_md5);
    qh_in.extend_from_slice(b"none");
    let query_hash = sm3_hash(&qh_in);

    let v3_magic = hex::decode("f7e85ffad7d7dc3bd62ac87057cf6118").unwrap();
    let v3_flags = hex::decode("4001000000000000").unwrap();
    let message = v5_proto(&[
        V5Field::Bytes(1, &v3_magic),
        V5Field::Sint(2, 3),
        V5Field::Sint(3, message_rand),
        V5Field::Bytes(4, b"8662"),
        V5Field::Bytes(5, identity.device_id.as_bytes()),
        V5Field::Bytes(6, b"1588093228"),
        V5Field::Bytes(7, version_name.as_bytes()),
        V5Field::Bytes(8, b"v04.06.04-ml-android"),
        V5Field::Sint(9, 67503104),
        V5Field::Bytes(10, &v3_flags),
        V5Field::Sint(12, khronos as i64),
        V5Field::Bytes(13, &query_body_ts),
        V5Field::Bytes(14, &query_sm3[..6]),
        V5Field::Bytes(15, &nested),
        V5Field::Bytes(16, identity.device_token.as_bytes()),
        V5Field::Sint(17, khronos as i64),
        V5Field::Bytes(19, &query_hash),
        V5Field::Bytes(20, b"none"),
        V5Field::Sint(21, 312),
        V5Field::Bytes(23, &env),
        V5Field::Bytes(24, br#"{"cmr":16777216,"cmr2":16777216,"un_h":1879194040,"vpn":0,"kd":0,"fkd":3672518972,"pd":-1872573247,"dyn":"","do":0,"tk":true}"#),
    ]);

    let random = OsRng.next_u32();
    let sign_key = hex::decode("8ebdfa3806ecc5cee79423e6029ed82540bc2218bb7eaef71cb691f7aa8aa2f5").unwrap();
    let mut h_in = Vec::with_capacity(68);
    h_in.extend_from_slice(&sign_key);
    h_in.extend_from_slice(&random.to_le_bytes());
    h_in.extend_from_slice(&sign_key);
    let hash = sm3_hash(&h_in);
    let d1 = (random >> 16) & 255;
    let d2 = !(((d1 << 11) | (random >> 24)) ^ (d1 >> 5) ^ d1);
    let seed = d2.to_le_bytes();

    let xm = xmxor(&message, &hash);
    let mut transformed = Vec::with_capacity(8 + xm.len());
    transformed.extend_from_slice(&v3_flags);
    transformed.extend_from_slice(&xm);
    transformed.reverse();
    for (i, b) in transformed.iter_mut().enumerate() {
        *b ^= seed[(!i) & 3];
    }
    let check = (((query_sm3[0] as u32) & 63) << 14) | 0x1800_0001 | (((query_body_ts[0] as u32) & 63) << 8);
    let mut packed = Vec::with_capacity(11 + transformed.len());
    packed.push(0x35);
    packed.extend_from_slice(&OsRng.next_u32().to_le_bytes());
    packed.extend_from_slice(&check.to_le_bytes());
    packed.extend_from_slice(&transformed);
    packed.push((random >> 16) as u8);
    packed.push((random >> 24) as u8);

    let aes_key: [u8; 16] = hex::decode("f1593376766ea98d34f31b057a9d5be4").unwrap().try_into().unwrap();
    let aes_iv: [u8; 16] = hex::decode("1fe109a4125283f418de9e051a969e12").unwrap().try_into().unwrap();
    let encrypted = AesV3::new(&aes_key, khronos).encrypt(&packed, &aes_iv);

    let ver = hex::decode("03000000f7e85ffad7d7dc3bd62ac87057cf6118").unwrap();
    let mut prefix = [0u8; 20];
    for i in (0..20).step_by(4) {
        let w = u32::from_le_bytes(ver[i..i + 4].try_into().unwrap()) ^ khronos;
        prefix[i..i + 4].copy_from_slice(&w.to_le_bytes());
    }
    let mut full = Vec::with_capacity(24 + encrypted.len());
    full.extend_from_slice(&prefix);
    full.push((random & 255) as u8);
    full.push(((random >> 8) & 255) as u8);
    full.push(0);
    full.push(1);
    full.extend_from_slice(&encrypted);
    B64.encode(full)
}

pub fn sign_app_search_request(
    keyword: &str,
    page: i64,
    search_id: Option<&str>,
    passback: Option<&str>,
    next_offset: Option<i64>,
    identity: &V5DeviceIdentity,
) -> anyhow::Result<(String, BTreeMap<String, String>)> {
    let pg = page.clamp(1, 50);
    let kw: String = keyword.chars().take(80).collect();
    let offset = next_offset.unwrap_or((pg - 1) * 20).to_string();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let khronos = (now_ms / 1000) as u32;

    let mut base: Vec<(&str, String)> = vec![
        ("ac", "wifi".into()),
        ("channel", "update_64".into()),
        ("aid", "8662".into()),
        ("app_name", "novelread".into()),
        ("version_code", "72232".into()),
        ("version_name", "7.2.2.32".into()),
        ("device_platform", "android".into()),
        ("os", "android".into()),
        ("ssmix", "a".into()),
        ("device_type", "25053RT47C".into()),
        ("device_brand", "Redmi".into()),
        ("language", "zh".into()),
        ("os_api", "36".into()),
        ("os_version", "16".into()),
        ("manifest_version_code", "72232".into()),
        ("resolution", "1280*2772".into()),
        ("dpi", "520".into()),
        ("update_version_code", "72232".into()),
        ("host_abi", "arm64-v8a".into()),
        ("dragon_device_type", "phone".into()),
        ("pv_player", "72232".into()),
        ("compliance_status", "0".into()),
        ("need_personal_recommend", "1".into()),
        ("player_so_load", "1".into()),
        ("is_android_pad_screen", "0".into()),
        ("iid", identity.iid.clone()),
        ("device_id", identity.device_id.clone()),
        ("cdid", identity.cdid.clone()),
        ("query", kw),
        ("count", "20".into()),
        ("tab_type", "11".into()),
        ("bookshelf_search_plan", "4".into()),
        ("use_correct", "true".into()),
        ("user_is_login", "0".into()),
        ("offset", offset),
    ];
    if let Some(sid) = search_id.filter(|s| !s.is_empty()) {
        base.push(("search_id", sid.to_string()));
    }
    if let Some(pb) = passback.filter(|s| !s.is_empty()) {
        base.push(("passback", pb.to_string()));
    }

    for n in 0..128i64 {
        let ticket = (now_ms + n).to_string();
        let mut query = String::new();
        for (k, v) in &base {
            if !query.is_empty() {
                query.push('&');
            }
            query.push_str(&encode_v5_param(k));
            query.push('=');
            query.push_str(&encode_v5_param(v));
        }
        query.push_str("&ts=");
        query.push_str(&khronos.to_string());
        query.push_str("&_rticket=");
        query.push_str(&ticket);

        if branch_v3(&query, None, khronos) == 0 {
            let rand16 = (OsRng.next_u32() & 0xffff) as u16;
            let mut headers = BTreeMap::new();
            headers.insert(
                "User-Agent".into(),
                "com.phoenix.read/72232 (Linux; U; Android 16; zh_CN; 25053RT47C; Build/BP2A.250605.031.A3)".into(),
            );
            headers.insert("Accept".into(), "application/json; charset=utf-8,application/x-protobuf".into());
            headers.insert("x-ss-req-ticket".into(), ticket);
            headers.insert("x-tt-request-tag".into(), "t=0;n=0".into());
            headers.insert("sdk-version".into(), "2".into());
            headers.insert("passport-sdk-version".into(), "50561".into());
            headers.insert("x-xs-from-web".into(), "0".into());
            headers.insert("x-ss-dp".into(), "8662".into());
            headers.insert("x-tt-store-region".into(), "cn".into());
            headers.insert("x-tt-store-region-src".into(), "did".into());
            headers.insert("x-khronos".into(), khronos.to_string());
            headers.insert("x-ladon".into(), B64.encode(khronos.to_be_bytes()));
            headers.insert("x-argus".into(), B64.encode(khronos.to_le_bytes()));
            headers.insert("x-gorgon".into(), x_gorgon(&query, None, khronos, rand16));
            headers.insert("x-helios".into(), helios_v3(khronos));
            headers.insert("x-medusa".into(), build_medusa_v3(&query, None, khronos, identity, "7.2.2.32", 36));
            headers.insert("x-tt-dt".into(), String::new());
            let url = format!("https://api5-normal-sinfonlinea.fqnovel.com/reading/bookapi/search/tab/v?{}", query);
            return Ok((url, headers));
        }
    }
    anyhow::bail!("无法生成 App 搜索请求签名")
}

fn random_local_id() -> String {
    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b[2..8]);
    let suffix = u64::from_be_bytes(b);
    (1_000_000_000_000_000u64 + suffix).to_string()
}

fn metadata_device_identity() -> V5DeviceIdentity {
    static METADATA_DEVICE: OnceLock<V5DeviceIdentity> = OnceLock::new();
    METADATA_DEVICE
        .get_or_init(|| {
            let mut nonce = [0u8; 18];
            OsRng.fill_bytes(&mut nonce);
            V5DeviceIdentity {
                device_id: random_local_id(),
                iid: random_local_id(),
                cdid: uuid::Uuid::new_v4().to_string(),
                version_name: "7.3.5.32".into(),
                channel: "update_64".into(),
                os_version: "16".into(),
                device_type: "25053RT47C".into(),
                device_brand: "Redmi".into(),
                device_token: B64_URL.encode(nonce),
                process_started_ms: chrono::Utc::now().timestamp_millis(),
            }
        })
        .clone()
}

pub fn sign_metadata_request(
    api_path: &str,
    values: &[(&str, String)],
    body: Option<&[u8]>,
) -> anyhow::Result<(String, BTreeMap<String, String>)> {
    if !matches!(
        api_path,
        "/reading/distribution/category/landpage/v/"
            | "/reading/bookapi/bookmall/cell/change/v"
            | "/novel/player/album_detail/v1/"
            | "/reading/bookapi/plan/v"
    ) {
        anyhow::bail!("不支持的 App 目录接口: {}", api_path);
    }

    let mut device = metadata_device_identity();
    if api_path == "/novel/player/album_detail/v1/" {
        device.iid = random_local_id();
        device.device_id = random_local_id();
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    let khronos = (now_ms / 1000) as u32;

    let mut base: Vec<(&str, String)> = values.to_vec();
    base.extend([
        ("ac", "wifi".into()),
        ("channel", "update_64".into()),
        ("aid", "8662".into()),
        ("app_name", "novelread".into()),
        ("version_code", "73532".into()),
        ("version_name", "7.3.5.32".into()),
        ("device_platform", "android".into()),
        ("os", "android".into()),
        ("ssmix", "a".into()),
        ("device_type", "25053RT47C".into()),
        ("device_brand", "Redmi".into()),
        ("language", "zh".into()),
        ("os_api", "36".into()),
        ("os_version", "16".into()),
        ("manifest_version_code", "73532".into()),
        ("resolution", "1280*2772".into()),
        ("dpi", "520".into()),
        ("update_version_code", "73532".into()),
        ("host_abi", "arm64-v8a".into()),
        ("dragon_device_type", "phone".into()),
        ("pv_player", "73532".into()),
        ("compliance_status", "0".into()),
        ("need_personal_recommend", "1".into()),
        ("player_so_load", "1".into()),
        ("is_android_pad_screen", "0".into()),
        ("iid", device.iid.clone()),
        ("device_id", device.device_id.clone()),
    ]);

    for n in 0..128i64 {
        let ticket = (now_ms + n).to_string();
        let mut query = String::new();
        for (k, v) in &base {
            if !query.is_empty() {
                query.push('&');
            }
            query.push_str(&encode_v5_param(k));
            query.push('=');
            query.push_str(&encode_v5_param(v));
        }
        query.push_str("&ts=");
        query.push_str(&khronos.to_string());
        query.push_str("&_rticket=");
        query.push_str(&ticket);

        if branch_v3(&query, body, khronos) == 0 {
            let rand16 = (OsRng.next_u32() & 0xffff) as u16;
            let mut headers = BTreeMap::new();
            headers.insert(
                "User-Agent".into(),
                "com.phoenix.read/73532 (Linux; U; Android 16; zh_CN; 25053RT47C; Build/BP2A.250605.031.A3; Cronet/TTNetVersion:04657795 2026-01-23 QuicVersion:c67e9834 2025-09-08)".into(),
            );
            headers.insert("Accept".into(), "application/json".into());
            headers.insert("Accept-Encoding".into(), "identity".into());
            headers.insert("x-xs-from-web".into(), "0".into());
            headers.insert("sdk-version".into(), "2".into());
            headers.insert("x-ss-dp".into(), "8662".into());
            headers.insert("x-tt-store-region".into(), "cn".into());
            headers.insert("x-tt-store-region-src".into(), "did".into());
            headers.insert("x-ss-req-ticket".into(), ticket);
            headers.insert("x-khronos".into(), khronos.to_string());
            headers.insert("x-gorgon".into(), x_gorgon(&query, body, khronos, rand16));
            headers.insert("x-ladon".into(), B64.encode(khronos.to_be_bytes()));
            headers.insert("x-argus".into(), B64.encode(khronos.to_le_bytes()));
            headers.insert("x-helios".into(), helios_v3(khronos));
            headers.insert("x-medusa".into(), build_medusa_v3(&query, body, khronos, &device, "7.3.5.32", 36));
            headers.insert("x-tt-dt".into(), String::new());
            if let Some(b) = body {
                headers.insert("Content-Type".into(), "application/json; charset=utf-8".into());
                headers.insert("x-ss-stub".into(), hex::encode_upper(md5_bytes(b)));
            }
            let url = format!("https://api5-normal-sinfonlineb.fqnovel.com{}?{}", api_path, query);
            return Ok((url, headers));
        }
    }
    anyhow::bail!("无法生成 App 目录请求签名")
}

pub fn sign_account_get_request(
    api_path: &str,
    host: &str,
    values: &[(&str, String)],
    identity: &V5DeviceIdentity,
) -> anyhow::Result<(String, BTreeMap<String, String>)> {
    if api_path != "/reading/bookapi/multi-detail/v1/" {
        anyhow::bail!("不支持的账号读取接口: {}", api_path);
    }
    if identity.device_id.is_empty() || identity.iid.is_empty() || identity.cdid.is_empty() {
        anyhow::bail!("账号设备身份无效");
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    let khronos = (now_ms / 1000) as u32;

    let mut base: Vec<(&str, String)> = values.to_vec();
    base.extend([
        ("ac", "wifi".into()),
        ("channel", "update_64".into()),
        ("aid", "8662".into()),
        ("app_name", "novelread".into()),
        ("version_code", "72232".into()),
        ("version_name", "7.2.2.32".into()),
        ("device_platform", "android".into()),
        ("os", "android".into()),
        ("ssmix", "a".into()),
        ("device_type", "25053RT47C".into()),
        ("device_brand", "Redmi".into()),
        ("language", "zh".into()),
        ("os_api", "36".into()),
        ("os_version", "16".into()),
        ("manifest_version_code", "72232".into()),
        ("resolution", "1280*2772".into()),
        ("dpi", "520".into()),
        ("update_version_code", "72232".into()),
        ("host_abi", "arm64-v8a".into()),
        ("dragon_device_type", "phone".into()),
        ("pv_player", "72232".into()),
        ("compliance_status", "0".into()),
        ("need_personal_recommend", "1".into()),
        ("player_so_load", "1".into()),
        ("is_android_pad_screen", "0".into()),
        ("iid", identity.iid.clone()),
        ("device_id", identity.device_id.clone()),
        ("cdid", identity.cdid.clone()),
    ]);

    for n in 0..128i64 {
        let ticket = (now_ms + n).to_string();
        let mut query = String::new();
        for (k, v) in &base {
            if !query.is_empty() {
                query.push('&');
            }
            query.push_str(&encode_v5_param(k));
            query.push('=');
            query.push_str(&encode_v5_param(v));
        }
        query.push_str("&ts=");
        query.push_str(&khronos.to_string());
        query.push_str("&_rticket=");
        query.push_str(&ticket);

        if branch_v3(&query, None, khronos) == 0 {
            let rand16 = (OsRng.next_u32() & 0xffff) as u16;
            let mut headers = BTreeMap::new();
            headers.insert(
                "User-Agent".into(),
                "com.phoenix.read/72232 (Linux; U; Android 16; zh_CN; 25053RT47C; Build/BP2A.250605.031.A3)".into(),
            );
            headers.insert("Accept".into(), "application/json; charset=utf-8,application/x-protobuf".into());
            headers.insert("x-ss-req-ticket".into(), ticket);
            headers.insert("x-tt-request-tag".into(), "t=0;n=0".into());
            headers.insert("sdk-version".into(), "2".into());
            headers.insert("passport-sdk-version".into(), "50561".into());
            headers.insert("x-xs-from-web".into(), "0".into());
            headers.insert("x-khronos".into(), khronos.to_string());
            headers.insert("x-ladon".into(), B64.encode(khronos.to_be_bytes()));
            headers.insert("x-argus".into(), B64.encode(khronos.to_le_bytes()));
            headers.insert("x-gorgon".into(), x_gorgon(&query, None, khronos, rand16));
            headers.insert("x-helios".into(), helios_v3(khronos));
            headers.insert("x-medusa".into(), build_medusa_v3(&query, None, khronos, identity, "7.2.2.32", 36));
            headers.insert("x-tt-dt".into(), String::new());
            let url = format!("https://{}{}?{}", host, api_path, query);
            return Ok((url, headers));
        }
    }
    anyhow::bail!("无法生成账号读取请求签名")
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    #[test]
    fn test_protobuf_and_simon_and_ladon_golden() {
        let bean = ProtoBuf::new()
            .put_varint(1, 1077940818)
            .put_varint(2, 2)
            .put_varint(3, 305419896)
            .put_utf8(4, "1967")
            .put_utf8(5, "test_device_id")
            .put_utf8(6, "1611921764")
            .put_utf8(7, "")
            .put_utf8(8, "")
            .put_varint(9, 0)
            .put_utf8(10, "")
            .put_utf8(11, "")
            .put_varint(12, 3400000000)
            .put_bytes(13, &hex::decode("106e34a2b8c7").unwrap())
            .put_bytes(14, &hex::decode("ac5095fc674e").unwrap())
            .put_protobuf(
                15,
                ProtoBuf::new()
                    .put_varint(1, 1)
                    .put_varint(2, 1)
                    .put_varint(3, 1)
                    .put_varint(7, 0xc792eccc_u32 as i64),
            )
            .put_utf8(16, "")
            .put_utf8(20, "none")
            .put_varint(21, 738)
            .put_protobuf(
                23,
                ProtoBuf::new()
                    .put_utf8(1, "NX551J")
                    .put_varint(2, 8196)
                    .put_varint(4, 0x80e0d800_u32 as i64),
            )
            .put_varint(25, 2)
            .to_vec();
        assert_eq!(
            hex::encode(bean),
            "08d2a4808204100218f8acd191012204313936372a0e746573745f6465766963655f6964320a313631313932313736343a004200480052005a006080c49fd50c6a06106e34a2b8c77206ac5095fc674e7a0c08011001180138ccd9cbbc0c820100a201046e6f6e65a801e205ba01110a064e583535314a1084402080b0838708c80102"
        );

        let k = [1111111111111111111u64, 2222222222222222222, 3333333333333333333, 4444444444444444444];
        assert_eq!(simon_encrypt(1234567890123456789, 9876543210987654321, k), (6071150433487837324, 2027321285990159935));
        assert_eq!(&simon_key_expansion(k)[68..], &[13679004903447286117, 6988159389011166349, 12845848347567849394, 14469362449063813004]);

        assert_eq!(
            ladon_encrypt(1700000000, 1611921764, 1967, [1, 2, 3, 4]),
            "AQIDBKM7Y7bWnOIUXmTybD6/MpGbuge4sBwUJsyHVivhtMsH"
        );
        assert_eq!(hex::encode(argus_body_hash("")), "106e34a2b8c7");
        assert_eq!(hex::encode(argus_query_hash("aid=1967&device_id=123")), "925b8d86b20f");
        assert_eq!(hex::encode(argus_body_hash("ac3ef48caa08fa3ed5e025da69edc645")), "5048b6e949d0");
    }

    #[test]
    fn test_argus551_four_golden_ciphertexts() {
        let cases = [
            (
                "aid=1967&device_id=dev_aaaaaaaa&iid=111",
                1700000000u64,
                "dev_aaaaaaaa",
                659662259i32,
                "8oHyrVYEy1xDCDlx64ko40qC6JC9VYY/ZkjJzEl50iSFDw8Yfph1hupLxfKrA9GswSEz0Yi4goA7OQ4u+H8ECdOaQDL4GduQ3LULSq9Q4iSEGbS3L6G24GXChtnmPr6n46M2PLlKpXvF7uE0lhH4yD+X69FpdM41gQwx5Y5U3NdwXFaxlqYFszyp7dlUE6BEBWqwDsiAH8Jk9TGKr/jfHt4fVmMc9zRyNRdGeV0x6aP//x7aV+8Po8a/9KK3UNG5KEpmIgzRT6NUttkBP9gRNUh3",
            ),
            (
                "aid=1967&device_id=dev_bbbbbbbbbbbbbbbb&iid=222",
                1700000001u64,
                "dev_bbbbbbbbbbbbbbbb",
                1315257197i32,
                "8oGWgilKQHD4eCdd0VB0vBSbTAkv/3xWE2YWJkxic35CgXkxrUlMTz05HJAak5b5Xx9yxohnoAAcEX//MI9t7XBBtnPwOTaJzkJgBLaYOOotfI7YuqhsEbE5BB363bhKz/Qw/+MI5gH6pgdAXfsRj68u7Qwu3gqCY1NYstqNZFFVrph7dWtXDBYM1aoVEyfkYD2haoaOr9D/gl1zdzAAzbW7we6lr9/zFApbuNsbr2dagdUrQc51QNN0HBOtIkpVBVunDwXM8qR271Ei+Pa4EgKy",
            ),
            (
                "aid=1967&device_id=X&iid=333",
                1234567890u64,
                "X",
                554000487i32,
                "8oEOCRTb0LQf+M+MsliYu4M9kBzAlzXvFgL/Ub198hyoBGxYfNXLAENmH+K/10JQ+Rbhm2zRxNtNv5wVd885xcb6C6F10zp/9jVeGHGz8plz8W3UXHHNrFKjJptjQElGDbyaVLSKt56+HfwO7ENYMfjVv/5PNi1upVciiHqyOPDDAtwi/fZkwBoU1kC7RolMOuedn4lCg/s0CjnNvxFT0QpF/K0yoW3Zpu30tkadIET7WbZ3+7KT3c1yAA6RKWI4mmw=",
            ),
            (
                "aid=1967&device_id=test_device_id&iid=456&version_name=6.5.1.32",
                1700000000u64,
                "test_device_id",
                420072733i32,
                "8oHu8LnZm0OtJJIaSr1427D+yeH70h5aZTVjoSW7MfFi/hk1LhjTqsEEWYpwcHfK4/2SXuJxTtopRcPeHzVpeFpUD4B4yxEG7REejpCZ1OqeAaLsw/lMebwUjUHrUjnAZCKq0QyimnwdiTiYIsH3GfiK/xlPcFcARqwX7RkI1qnnWUgiJVDEacSm8yhBat6MvDVOa7+U2MgcLu7Q26pFzX8VX5F+ryP76ETs1nRGLmlhHkwyiKb6CETstvGQnJgocgZBNNvlHD2/P+4LWjFMvhNK",
            ),
        ];
        for (query, ts, dev, rand_field, want) in cases {
            assert_eq!(argus_sign(query, "", ts, 1967, 1611921764, dev, "", rand_field), want);
        }
    }

    #[test]
    fn test_v5_signing_pipeline() {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(br#"{"mixed_video_id_map":{"1004":["123"]},"dr_scene":"player"}"#).unwrap();
        let gz = enc.finish().unwrap();
        let values = vec![
            ("aid".into(), "8662".into()),
            ("app_name".into(), "novelread".into()),
            ("device_id".into(), "1234567890123456789".into()),
            ("iid".into(), "2234567890123456789".into()),
            ("cdid".into(), "synthetic-device".into()),
            ("version_name".into(), "7.4.3.32".into()),
            ("channel".into(), "vivo_8662_64".into()),
            ("os_version".into(), "12".into()),
            ("device_type".into(), "PGT-AN10".into()),
        ];
        let id = V5DeviceIdentity {
            device_id: "1234567890123456789".into(),
            iid: "2234567890123456789".into(),
            cdid: "synthetic-device".into(),
            version_name: "7.4.3.32".into(),
            channel: "vivo_8662_64".into(),
            os_version: "12".into(),
            device_type: "PGT-AN10".into(),
            device_brand: "HONOR".into(),
            device_token: "Atesttoken".into(),
            process_started_ms: 1799999000000,
        };
        let (url, headers) = sign_playback_v5("https://example.test/model", &values, Some(&gz), 1800000000000, 369, &id).unwrap();
        assert!(url.starts_with("https://example.test/model?"));
        assert!(headers.contains_key("x-medusa"));
        assert!(headers.contains_key("x-helios"));
        assert!(headers.contains_key("x-ss-stub"));
    }
}
