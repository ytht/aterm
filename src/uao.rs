//! Big5-UAO 2.50 增量解码器（PTT 等 BBS 实际使用的字集）。
//!
//! WHATWG Big5（encoding_rs::BIG5）与 UAO 2.50 的对照并不一致：UAO 扩展区的
//! 简体字码（如「国」0x83F6）在 WHATWG 表里被映射到私用区 U+F086，字体没有
//! 对应字形，界面上显示成菱形问号/方框。这里按 PTT 官方 UAO 2.50 的 b2u 表
//! 解码，表内覆盖全部 19782 个合法双字节组合。
//!
//! 表来源：UAO 2.50 b2u（https://moztw.org/docs/big5/table/uao250-b2u.txt），
//! 经 uao-rs 0.1.0（MIT）打包；转换为 65536 项 u16 小端二进制编译进 exe。

use std::collections::HashMap;
use std::sync::OnceLock;

/// 65536 项 u16 小端：索引 = Big5 双字节码，值 = Unicode 码点（0 = 未定义）。
static B2U: &[u8; 131072] = include_bytes!("uao250.dat");

/// Unicode → UAO Big5 码的反查表（懒加载）。仅用于 WHATWG Big5 编码失败时的兜底。
fn reverse_table() -> &'static HashMap<char, u16> {
    static REV: OnceLock<HashMap<char, u16>> = OnceLock::new();
    REV.get_or_init(|| {
        let mut m = HashMap::with_capacity(20000);
        for code in 0x81u16..=0xFE {
            for trail in 0x40u16..=0xFE {
                let cp = ((code << 8) | trail) as usize;
                let i = cp << 1;
                let u = u16::from_le_bytes([B2U[i], B2U[i + 1]]);
                if let Some(c) = char::from_u32(u as u32) {
                    m.entry(c).or_insert((code << 8) | trail);
                }
            }
        }
        m
    })
}

/// 把字符编码为 UAO Big5 双字节码；标准 Big5 未收录但 UAO 收录时可补。
pub fn encode_char(c: char) -> Option<[u8; 2]> {
    reverse_table().get(&c).map(|&code| [(code >> 8) as u8, code as u8])
}

#[inline]
fn valid_trail(b: u8) -> bool {
    (0x40..=0x7E).contains(&b) || (0xA1..=0xFE).contains(&b)
}

#[inline]
fn lookup(lead: u8, trail: u8) -> char {
    let code = ((lead as u16) << 8) | trail as u16;
    let i = (code as usize) << 1;
    let u = u16::from_le_bytes([B2U[i], B2U[i + 1]]);
    char::from_u32(u as u32).unwrap_or('\u{FFFD}')
}

/// 维护跨包前导字节的流式解码器。
#[derive(Default)]
pub struct UaoDecoder {
    lead: Option<u8>,
}

impl UaoDecoder {
    pub fn new() -> Self {
        Self { lead: None }
    }

    /// 解出当前可安全输出的文本；尾部半个双字节留到下一包。
    pub fn feed(&mut self, bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len());
        let mut i = 0usize;
        // 先接上上一包遗留的前导字节
        if let Some(lead) = self.lead.take() {
            if let Some(&first) = bytes.first() {
                if valid_trail(first) {
                    out.push(lookup(lead, first));
                    i = 1;
                } else {
                    out.push('\u{FFFD}');
                    // first 不当作接续字节，留给主循环按普通字节处理
                }
            } else {
                self.lead = Some(lead);
                return out;
            }
        }
        while i < bytes.len() {
            let b = bytes[i];
            if b < 0x80 {
                out.push(b as char);
                i += 1;
            } else if (0x81..=0xFE).contains(&b) {
                if i + 1 < bytes.len() {
                    let trail = bytes[i + 1];
                    if valid_trail(trail) {
                        out.push(lookup(b, trail));
                        i += 2;
                    } else {
                        // 非法的接续字节（例如 ANSI 转义插入双字节中间）：
                        // 前导字节单独替换，当前字节留给下一轮，避免吞掉 ESC 序列。
                        out.push('\u{FFFD}');
                        i += 1;
                    }
                } else {
                    self.lead = Some(b);
                    i += 1;
                }
            } else {
                out.push('\u{FFFD}');
                i += 1;
            }
        }
        out
    }

    /// 流结束时收尾未配对的字节（仅测试用）。
    #[cfg(test)]
    pub fn finish(&mut self) -> String {
        if self.lead.take().is_some() { "\u{FFFD}".into() } else { String::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uao_extended_chars() {
        assert_eq!(UaoDecoder::new().feed(&[0x83, 0xF6]), "国");
        assert_eq!(UaoDecoder::new().feed(&[0x9D, 0xDE]), "\u{2665}");
        assert_eq!(UaoDecoder::new().feed(&[0xC6, 0xE7]), "\u{3041}");
    }

    #[test]
    fn standard_big5_still_works() {
        assert_eq!(UaoDecoder::new().feed(&[0xB0, 0xEA]), "\u{570B}"); // 國
    }

    #[test]
    fn encode_char_finds_uao_only_chars() {
        // 为(简体) 与 爲(异体) 都不在 WHATWG Big5 表，UAO 有码
        assert_eq!(encode_char('\u{7232}'), Some([0xFA, 0x64])); // 爲
        assert_eq!(encode_char('\u{4E3A}'), Some([0x83, 0x6F])); // 为
        assert_eq!(encode_char('\u{570B}'), Some([0xB0, 0xEA])); // 國（标准区）
        assert_eq!(encode_char('\u{65E5}'), Some([0xA4, 0xE9])); // 日
        assert_eq!(encode_char('\u{2603}'), None); // 未收录
    }

    #[test]
    fn ascii_mixed() {
        assert_eq!(UaoDecoder::new().feed(b"AB\x83\xF6CD"), "AB国CD");
    }

    #[test]
    fn split_lead_trail_across_packets() {
        let mut d = UaoDecoder::new();
        assert_eq!(d.feed(&[0x83]), "");
        assert_eq!(d.feed(&[0xF6]), "国");
        assert_eq!(d.finish(), "");
    }

    #[test]
    fn ansi_escape_between_pair_is_preserved() {
        let mut d = UaoDecoder::new();
        let got = d.feed(b"\x83\x1b[31m");
        assert!(got.starts_with('\u{FFFD}'));
        assert!(got.contains("\x1b[31m"));
    }
}
