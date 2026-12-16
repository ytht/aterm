//! 配置密码的对称加密：AES-256-GCM（ring 后端，无新增依赖）。
//!
//! 设计取舍：config.json 便携存放、允许整目录拷到别的电脑继续用，
//! 因此密钥编译进 exe（防明文窥探，不防逆向）。随机 12 字节 nonce
//! 随密文一起存放，格式为 `enc:<base64(nonce || ciphertext || tag)>`，
//! 8 字节密码的密文约 48 字符。
//!
//! serde 挂载点在 config.rs：保存时加密、读取时解密，
//! 登录链路（net.rs）与编辑框（dialogs.rs）看到的始终是明文。

use ring::aead::{
    Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Deserializer, Serializer};

/// 内置主密钥（32 字节）。与 exe 绑定，保证配置可跨机器迁移。
/// 更换此值会使旧密文无法解开——届时需要用户重新填写密码。
const KEY: &[u8; 32] = b"ATerm-v040-config-secret-key-001";
const PREFIX: &str = "enc:";
const TAG_LEN: usize = 16;

fn cipher() -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, KEY).expect("AES-256-GCM key must be 32 bytes"))
}

/// 把明文加密为 `enc:<base64>`；空串保持空串（避免无谓密文）。
pub fn encrypt(plain: &str) -> String {
    if plain.is_empty() {
        return String::new();
    }
    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .expect("system RNG unavailable");
    let nonce = Nonce::try_assume_unique_for_key(&nonce_bytes).expect("nonce length");
    let mut buf = plain.as_bytes().to_vec();
    cipher()
        .seal_in_place_append_tag(nonce, Aad::empty(), &mut buf)
        .expect("seal failed");
    let mut raw = Vec::with_capacity(NONCE_LEN + buf.len());
    raw.extend_from_slice(&nonce_bytes);
    raw.extend_from_slice(&buf);
    format!("{PREFIX}{}", b64_encode(&raw))
}

/// 解密 `enc:` 密文；非 `enc:` 开头视为旧版明文原样返回（兼容迁移）。
/// 解密失败返回空串，绝不把密文当密码发出去。
pub fn decrypt(stored: &str) -> String {
    let Some(rest) = stored.strip_prefix(PREFIX) else {
        return stored.to_string();
    };
    let Some(raw) = b64_decode(rest) else {
        return String::new();
    };
    if raw.len() < NONCE_LEN + TAG_LEN {
        return String::new();
    }
    let Ok(nonce) = Nonce::try_assume_unique_for_key(&raw[..NONCE_LEN]) else {
        return String::new();
    };
    let mut buf = raw[NONCE_LEN..].to_vec();
    match cipher().open_in_place(nonce, Aad::empty(), &mut buf) {
        Ok(plain) => String::from_utf8(plain.to_vec()).unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// 判断是否为新格式密文（供迁移检测用）。
pub fn is_encrypted(s: &str) -> bool {
    s.starts_with(PREFIX)
}

// ---------------------------------------------------------------- serde 适配

pub fn ser_pass<S: Serializer>(val: &String, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&encrypt(val))
}

pub fn de_pass<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(decrypt(&String::deserialize(deserializer)?))
}

// ---------------------------------------------------------------- base64（自实现，零依赖）

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(B64[(b0 >> 2) as usize] as char);
        out.push(B64[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let mut v = [0u8; 4];
        for (i, &c) in chunk.iter().enumerate() {
            v[i] = if c == b'=' {
                0
            } else {
                B64.iter().position(|&x| x == c)? as u8
            };
        }
        out.push((v[0] << 2) | (v[1] >> 4));
        if chunk[2] != b'=' {
            out.push((v[1] << 4) | (v[2] >> 2));
        }
        if chunk[3] != b'=' {
            out.push((v[2] << 6) | v[3]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_ascii() {
        let c = encrypt("cjstzNum");
        assert!(c.starts_with(PREFIX));
        assert!(c.len() < 60, "cipher too long: {}", c.len());
        assert_eq!(decrypt(&c), "cjstzNum");
    }

    #[test]
    fn roundtrip_unicode_and_empty() {
        for plain in ["密码123", "p@ss w0rd!", "ab", "x"] {
            assert_eq!(decrypt(&encrypt(plain)), plain);
        }
        assert_eq!(encrypt(""), "");
        assert_eq!(decrypt(""), "");
    }

    #[test]
    fn random_nonce_each_time() {
        assert_ne!(encrypt("same"), encrypt("same"));
    }

    #[test]
    fn legacy_plaintext_passthrough() {
        assert_eq!(decrypt("009009"), "009009");
        assert!(!is_encrypted("009009"));
        assert!(is_encrypted(&encrypt("x")));
    }

    #[test]
    fn tampered_cipher_yields_empty() {
        let c = encrypt("secret");
        let mut bad = c.clone();
        // 确保替换成与原文不同的字符（原字符可能恰好是 'A'，否则密文未变会偶发失败）
        let repl = if c.as_bytes()[10] == b'A' { "B" } else { "A" };
        bad.replace_range(10..11, repl);
        assert_ne!(bad, c);
        assert_eq!(decrypt(&bad), "");
    }
}
