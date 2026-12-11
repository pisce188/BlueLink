//! 线协议：帧格式与编解码。
//!
//! 帧布局（大端）：
//! [type:1B][flags:1B][len:4B][payload:len][crc32:4B]
//! crc32 覆盖 type..payload。

use serde::{Deserialize, Serialize};

/// 文件分块大小。
///
/// 这个值直接决定「传输期间输入事件能多快插进来」：一个块要在蓝牙上占
/// CHUNK_SIZE / 速率 秒，期间写线程无法被输入打断。64 KB 在 130 KB/s 下
/// 是半秒，鼠标会明显卡顿；16 KB 约 120 ms，基本可接受。
pub const FILE_CHUNK_SIZE: usize = 16 * 1024;
pub const MAX_PAYLOAD: usize = 1024 * 1024; // 单帧上限 1 MiB，文件靠分块拼接，不限总大小

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameType {
    Hello = 0x01,
    Text = 0x10,
    FileOffer = 0x20,
    FileAccept = 0x21,
    FileChunk = 0x22,
    FileAck = 0x23,
    FileDone = 0x24,
    FileCancel = 0x25,
    FilePause = 0x26,
    FileResume = 0x27,
    InputEvent = 0x30,
    InputCtrl = 0x31,
    Ping = 0x40,
    Pong = 0x41,
    // 代理隧道
    ProxyOpen = 0x50,
    ProxyData = 0x51,
    ProxyClose = 0x52,
    ProxySync = 0x53,
    LinkInfo = 0x54,
}

impl FrameType {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0x01 => Self::Hello,
            0x10 => Self::Text,
            0x20 => Self::FileOffer,
            0x21 => Self::FileAccept,
            0x22 => Self::FileChunk,
            0x23 => Self::FileAck,
            0x24 => Self::FileDone,
            0x25 => Self::FileCancel,
            0x26 => Self::FilePause,
            0x27 => Self::FileResume,
            0x30 => Self::InputEvent,
            0x31 => Self::InputCtrl,
            0x40 => Self::Ping,
            0x41 => Self::Pong,
            0x50 => Self::ProxyOpen,
            0x51 => Self::ProxyData,
            0x52 => Self::ProxyClose,
            0x53 => Self::ProxySync,
            0x54 => Self::LinkInfo,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub kind: FrameType,
    pub flags: u8,
    pub payload: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    NeedMore,
    UnknownType(u8),
    TooLarge(usize),
    BadCrc { expected: u32, got: u32 },
}

pub fn encode(frame: &Frame) -> Vec<u8> {
    let len = frame.payload.len() as u32;
    let mut out = Vec::with_capacity(10 + frame.payload.len());
    out.push(frame.kind as u8);
    out.push(frame.flags);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&frame.payload);
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

/// 尝试从缓冲区头部解出一帧。成功返回 (帧, 消耗字节数)。
pub fn decode(buf: &[u8]) -> Result<(Frame, usize), DecodeError> {
    if buf.len() < 6 {
        return Err(DecodeError::NeedMore);
    }
    let kind = FrameType::from_u8(buf[0]).ok_or(DecodeError::UnknownType(buf[0]))?;
    let flags = buf[1];
    let len = u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(DecodeError::TooLarge(len));
    }
    let total = 6 + len + 4;
    if buf.len() < total {
        return Err(DecodeError::NeedMore);
    }
    let body = &buf[..6 + len];
    let got = u32::from_be_bytes([buf[6 + len], buf[7 + len], buf[8 + len], buf[9 + len]]);
    let expected = crc32fast::hash(body);
    if expected != got {
        return Err(DecodeError::BadCrc { expected, got });
    }
    Ok((
        Frame {
            kind,
            flags,
            payload: buf[6..6 + len].to_vec(),
        },
        total,
    ))
}

/// 流式解码器：喂入任意切片，产出完整帧。
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    /// 错位后重新找帧头：逐字节找"类型合法 + 长度合理"的位置，
    /// 比每次只挪 1 字节再重试快得多。
    fn resync(&mut self) {
        let limit = self.buf.len().saturating_sub(6).min(8192);
        let mut i = 1usize;
        while i < limit {
            if FrameType::from_u8(self.buf[i]).is_some() {
                let mut lb = [0u8; 4];
                lb.copy_from_slice(&self.buf[i + 2..i + 6]);
                if u32::from_be_bytes(lb) as usize <= MAX_PAYLOAD {
                    self.buf.drain(..i);
                    return;
                }
            }
            i += 1;
        }
        if !self.buf.is_empty() {
            self.buf.drain(..1);
        }
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Result<Frame, DecodeError>> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            match decode(&self.buf) {
                Ok((frame, used)) => {
                    self.buf.drain(..used);
                    out.push(Ok(frame));
                }
                Err(DecodeError::NeedMore) => {
                    // 长度字段可能是一段垃圾（字节流错位后常见）。
                    // 攒到超过一帧上限还没解出来，就重新找帧头。
                    if self.buf.len() > MAX_PAYLOAD + 64 {
                        self.resync();
                        continue;
                    }
                    break;
                }
                Err(e) => {
                    // 不要整段清空：错位一个字节就让后面所有帧都失效。
                    out.push(Err(e));
                    if self.buf.len() > 1 {
                        self.resync();
                        continue;
                    }
                    self.buf.clear();
                    break;
                }
            }
        }
        out
    }
}

// ---------- 业务消息（JSON 编码在 payload 中，便于演进） ----------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Hello {
    pub peer_id: String,
    pub nickname: String,
    pub platform: String, // "windows" | "macos"
    pub version: u32,
    /// 对端屏幕尺寸 [宽, 高]，用于把远程光标坐标落到正确的位置
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<[i32; 2]>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TextMsg {
    pub id: String,
    pub body: String,
    pub ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileOffer {
    pub xfer_id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String, // 十六进制
    pub mime: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileChunk {
    pub xfer_id: String,
    pub index: u64,
    pub offset: u64,
    // 数据走二进制尾部更省：payload = json_header_len(4B) + json + raw_bytes，见 encode_chunk
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileAck {
    pub xfer_id: String,
    /// 已连续接收到的字节偏移，用于断点续传
    pub next_offset: u64,
}

/// 一条代理配置。既用于本机列表，也随 ProxySync 发给对端展示。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyEntry {
    pub id: String,
    /// 说明，比如「公司 HTTP 代理」
    pub label: String,
    pub host: String,
    pub port: u16,
    /// http / https / socks4 / socks5
    pub kind: String,
}

/// 请求对端为某条隧道建立到 host:port 的连接。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyOpen {
    pub conn_id: String,
    pub host: String,
    pub port: u16,
    /// Some(id) = 用对端列表里的这条代理出站；None = 对端直连
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// 条目的完整快照：对端不必依赖 ProxySync 的先后顺序也能连
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_entry: Option<ProxyEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyClose {
    pub conn_id: String,
}

/// 代理数据帧头，真正的字节走 payload 尾部。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyData {
    pub conn_id: String,
}

/// 把本机代理列表同步给对端展示。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxySync {
    pub entries: Vec<ProxyEntry>,
    /// 本机是否允许对方借用我的代理
    pub enabled: bool,
}

/// 将 FileChunk 元数据与数据编码为 payload：[hdr_len:4B][hdr_json][data]
pub fn encode_chunk(meta: &FileChunk, data: &[u8]) -> Vec<u8> {
    let hdr = serde_json::to_vec(meta).expect("chunk meta serialize");
    let mut out = Vec::with_capacity(4 + hdr.len() + data.len());
    out.extend_from_slice(&(hdr.len() as u32).to_be_bytes());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(data);
    out
}

pub fn decode_chunk(payload: &[u8]) -> Option<(FileChunk, &[u8])> {
    if payload.len() < 4 {
        return None;
    }
    let hl = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    if payload.len() < 4 + hl {
        return None;
    }
    let meta: FileChunk = serde_json::from_slice(&payload[4..4 + hl]).ok()?;
    Some((meta, &payload[4 + hl..]))
}

/// 代理数据帧的 payload：同 [hdr_len:4B][hdr_json][data] 布局，省掉 base64 的 33% 膨胀。
pub fn encode_proxy_data(conn_id: &str, data: &[u8]) -> Vec<u8> {
    let meta = ProxyData { conn_id: conn_id.to_string() };
    let hdr = serde_json::to_vec(&meta).expect("proxy meta serialize");
    let mut out = Vec::with_capacity(4 + hdr.len() + data.len());
    out.extend_from_slice(&(hdr.len() as u32).to_be_bytes());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(data);
    out
}

pub fn decode_proxy_data(payload: &[u8]) -> Option<(String, &[u8])> {
    if payload.len() < 4 {
        return None;
    }
    let hl = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    if payload.len() < 4 + hl {
        return None;
    }
    let meta: ProxyData = serde_json::from_slice(&payload[4..4 + hl]).ok()?;
    Some((meta.conn_id, &payload[4 + hl..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 新增帧类型时最容易漏的就是 from_u8 —— 漏了以后对端会把它当成
    /// 垃圾字节丢掉，表现成「UnknownType」，而且没有任何编译期提示。
    #[test]
    fn all_frame_types_from_u8() {
        let all = [
            FrameType::Hello,
            FrameType::Text,
            FrameType::FileOffer,
            FrameType::FileAccept,
            FrameType::FileChunk,
            FrameType::FileAck,
            FrameType::FileDone,
            FrameType::FileCancel,
            FrameType::FilePause,
            FrameType::FileResume,
            FrameType::InputEvent,
            FrameType::InputCtrl,
            FrameType::Ping,
            FrameType::Pong,
            FrameType::ProxyOpen,
            FrameType::ProxyData,
            FrameType::ProxyClose,
            FrameType::ProxySync,
            FrameType::LinkInfo,
        ];
        for k in all {
            assert_eq!(FrameType::from_u8(k as u8), Some(k), "missing from_u8 for {k:?}");
        }
    }

    #[test]
    fn roundtrip_text_frame() {
        let f = Frame {
            kind: FrameType::Text,
            flags: 0,
            payload: b"hello".to_vec(),
        };
        let bytes = encode(&f);
        let (got, used) = decode(&bytes).unwrap();
        assert_eq!(got, f);
        assert_eq!(used, bytes.len());
    }

    #[test]
    fn stream_split_and_bad_crc() {
        let f = Frame {
            kind: FrameType::Ping,
            flags: 0,
            payload: vec![],
        };
        let bytes = encode(&f);
        let mut d = FrameDecoder::default();
        assert!(d.push(&bytes[..3]).is_empty());
        let out = d.push(&bytes[3..]);
        assert_eq!(out.len(), 1);
        assert!(out[0].is_ok());

        let mut bad = bytes.clone();
        let n = bad.len();
        bad[n - 1] ^= 0xff;
        assert!(matches!(decode(&bad), Err(DecodeError::BadCrc { .. })));
    }

    #[test]
    fn proxy_data_roundtrip() {
        let data = vec![9u8; 10];
        let p = encode_proxy_data("c1", &data);
        let (id, d) = decode_proxy_data(&p).unwrap();
        assert_eq!(id, "c1");
        assert_eq!(d, &data[..]);
    }

    #[test]
    fn resync_after_garbage() {
        // 前面粘了几个垃圾字节，后面跟一个正常帧：应该能重新对齐并解出来，
        // 而不是像以前那样把整段缓冲丢掉。
        let good = encode(&Frame {
            kind: FrameType::Text,
            flags: 0,
            payload: b"hi".to_vec(),
        });
        let mut bad = vec![0u8, 0u8, 0u8];
        bad.extend_from_slice(&good);
        let mut dec = FrameDecoder::default();
        let out = dec.push(&bad);
        assert!(
            out.iter().any(|r| matches!(r, Ok(f) if f.kind == FrameType::Text)),
            "应能跳过垃圾重新对齐"
        );
    }

    #[test]
    fn chunk_roundtrip() {
        let meta = FileChunk { xfer_id: "x1".into(), index: 3, offset: 196608 };
        let data = vec![1u8, 2, 3, 4, 5];
        let p = encode_chunk(&meta, &data);
        let (m2, d2) = decode_chunk(&p).unwrap();
        assert_eq!(m2, meta);
        assert_eq!(d2, &data[..]);
    }
}

/// 链路信息：本机当前还连着几个别的蓝牙设备（鼠标/键盘/耳机）。
///
/// 两端各报一次，各自取最大值来算限速 —— 否则一端有蓝牙键鼠、
/// 另一端没有，就会有一端按「无设备」全速发，把对端的键鼠挤掉。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkInfo {
    pub others: u32,
    /// 0 = 自动（按设备数推导）；1 = 不限速；>1 = 字节/秒。
    /// 两端都给了具体值就取较小者，保证两边节奏一致。
    #[serde(default)]
    pub rate: u64,
}
