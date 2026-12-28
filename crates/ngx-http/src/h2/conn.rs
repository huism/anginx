//! HTTP/2 连接状态机（对照 nginx `src/http/v2/ngx_http_v2.c` 的
//! connection/stream 处理子集，M7）。
//!
//! 设计：纯逻辑层（宿主机可测）——`feed` 输入字节产出事件 + 待输出
//! 帧；调用方（http_server）驱动 I/O 与请求管线；`response_frames`
//! 产出响应帧。
//!
//! 流完成条件：`headers_done && end_stream_seen`（h2 请求 body 以
//! END_STREAM 定界——对照 RFC 7540 §8.1）。
//!
//! M7 简化决策（记录于 docs/PROGRESS.md）：
//! - 流控：接收侧按消费批量回 WINDOW_UPDATE（连接级）；发送侧不做
//!   窗口约束（对照 ngx_http_v2 严格 send window——留后续）
//! - PRIORITY 忽略；ENABLE_PUSH 忽略（无 server push）
//! - 连接特定头（Connection/Keep-Alive/Transfer-Encoding/Upgrade）
//!   宽容丢弃（对照 RFC 7540 §8.1.2.2 应为 stream error）
//! - 伪头必需性：:method/:path 必需；:scheme/:authority 宽容
//!   （对照 RFC 应为必需——留严格化）
//! - HPACK：自研 [super::hpack]（RFC 7541 合规静态/动态表 + Huffman
//!   经 hpack crate 解码器；crate 编码器不可互通——记录于 hpack.rs）

use std::collections::HashMap;

use super::hpack::{encode as hpack_encode, HpackDecoder};

use crate::parse::{Method, ParsedHeader};

use super::frame::{
    flags, parse_frame, parse_settings, parse_window_update, setting, write_frame, Frame,
    FrameType, PREFACE,
};

/// 请求组装中间态。
struct Stream {
    id: u32,
    /// HPACK 块累积（HEADERS + CONTINUATION）
    header_block: Vec<u8>,
    body: Vec<u8>,
    headers_done: bool,
    end_stream_seen: bool,
}

/// feed 产出的事件。
#[derive(Debug)]
pub enum H2Event {
    /// 完整请求（头 + body 齐；伪头分解后要素）
    RequestComplete {
        stream_id: u32,
        method: Method,
        /// :path（含 ?args 原样）
        path: Vec<u8>,
        /// :authority（对照 Host 语义）
        authority: Option<Vec<u8>>,
        /// 普通头（伪头剔除；h2 线路名字必小写）
        headers: Vec<ParsedHeader>,
        body: Vec<u8>,
    },
    /// 协议错误（调用方 → GOAWAY 已入 out + 关连接）
    ProtocolError(&'static str),
}

/// preface 不匹配错误（对照 ngx_http_v2_state_preface：连接级错误）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidPreface;

/// h2 连接状态机。
pub struct H2Conn {
    decoder: HpackDecoder,
    preface_seen: bool,
    /// 本端 SETTINGS 已发出（对照 RFC 7540 §6.5：SETTINGS 应为
    /// 连接首帧）
    settings_sent: bool,
    streams: HashMap<u32, Stream>,
    /// 待回 WINDOW_UPDATE 的已消费字节（连接级批量）
    pending_window: u32,
    settings_acked: bool,
    closed: bool,
}

impl Default for H2Conn {
    fn default() -> Self {
        Self::new()
    }
}

impl H2Conn {
    pub fn new() -> Self {
        H2Conn {
            decoder: HpackDecoder::new(),
            preface_seen: false,
            settings_sent: false,
            streams: HashMap::new(),
            pending_window: 0,
            settings_acked: false,
            closed: false,
        }
    }

    pub fn preface_seen(&self) -> bool {
        self.preface_seen
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// preface 校验（对照 ngx_http_v2_state_preface：前 24 字节必须
    /// 等于常量）。buf 不足 24 → Ok(false)（等更多）；不匹配 → Err。
    /// 匹配则置位并返回 Ok(true)（调用方剥离 24 字节后续喂 feed）。
    pub fn consume_preface(&mut self, buf: &[u8]) -> Result<bool, InvalidPreface> {
        if buf.len() < PREFACE.len() {
            return Ok(false);
        }
        if !buf.starts_with(PREFACE) {
            return Err(InvalidPreface);
        }
        self.preface_seen = true;
        Ok(true)
    }

    /// 喂入帧数据（preface 已剥离）→ 事件；待输出帧写入 `out`。
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<u8>) -> Vec<H2Event> {
        let mut events = Vec::new();
        let mut buf = data;
        // 本端 SETTINGS 首帧（对照 RFC 7540 §6.5 / ngx_http_v2 初始化）
        if !self.settings_sent {
            self.settings_sent = true;
            write_frame(FrameType::Settings, 0, 0, &[], out);
        }
        while !buf.is_empty() && !self.closed {
            if buf.len() < super::frame::FRAME_HEADER_LEN {
                break;
            }
            // 线路帧长（帧头 length 字段；payload 剥离后以此为准）
            let wire_len = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
            let frame = match parse_frame(buf) {
                Ok(Some(f)) => f,
                Ok(None) => break, // 帧不完整
                Err(_) => {
                    events.push(H2Event::ProtocolError("frame error"));
                    self.send_goaway(out);
                    return events;
                }
            };
            if buf.len() < super::frame::FRAME_HEADER_LEN + wire_len {
                break;
            }
            buf = &buf[super::frame::FRAME_HEADER_LEN + wire_len..];

            match frame.kind {
                FrameType::Settings => self.on_settings(&frame, out),
                FrameType::Ping => {
                    if frame.flags & flags::ACK == 0 {
                        // PING ACK 回显（对照 payload 反转语义）
                        let mut p = frame.payload.clone();
                        p.reverse();
                        write_frame(FrameType::Ping, flags::ACK, 0, &p, out);
                    }
                }
                FrameType::Headers => self.on_headers(&frame, &mut events, out),
                FrameType::Continuation => self.on_continuation(&frame, &mut events, out),
                FrameType::Data => self.on_data(&frame, &mut events),
                FrameType::WindowUpdate => {
                    // M7：发送侧窗口不约束——忽略（记录偏差）
                    let _ = parse_window_update(&frame.payload);
                }
                FrameType::RstStream => {
                    self.streams.remove(&frame.stream_id);
                }
                FrameType::GoAway => {
                    self.closed = true;
                }
                FrameType::Priority | FrameType::PushPromise => {}
            }
        }
        // 批量 WINDOW_UPDATE（连接级消费回补）
        if self.pending_window > 0 && !self.closed {
            let inc = std::mem::take(&mut self.pending_window);
            let mut p = Vec::with_capacity(4);
            p.extend_from_slice(&inc.to_be_bytes());
            write_frame(FrameType::WindowUpdate, 0, 0, &p, out);
        }
        events
    }

    fn on_settings(&mut self, frame: &Frame, out: &mut Vec<u8>) {
        for (id, val) in parse_settings(&frame.payload) {
            if id == setting::HEADER_TABLE_SIZE {
                self.decoder.set_max_table_size(val as usize);
            }
            // INITIAL_WINDOW_SIZE/MAX_CONCURRENT_STREAMS/ENABLE_PUSH：
            // M7 不生效（记录偏差）
        }
        if frame.flags & flags::ACK == 0 && !self.settings_acked {
            write_frame(FrameType::Settings, flags::ACK, 0, &[], out);
            self.settings_acked = true;
        }
    }

    fn on_headers(&mut self, frame: &Frame, events: &mut Vec<H2Event>, out: &mut Vec<u8>) {
        if frame.stream_id == 0 {
            events.push(H2Event::ProtocolError("HEADERS on stream 0"));
            self.send_goaway(out);
            return;
        }
        if self.streams.contains_key(&frame.stream_id) {
            events.push(H2Event::ProtocolError("duplicate HEADERS"));
            self.send_goaway(out);
            return;
        }
        let s = Stream {
            id: frame.stream_id,
            header_block: frame.payload.clone(),
            body: Vec::new(),
            headers_done: frame.has_end_headers(),
            end_stream_seen: frame.has_end_stream(),
        };
        let id = s.id;
        let done = s.headers_done && s.end_stream_seen;
        self.streams.insert(id, s);
        if done {
            self.maybe_complete(id, events);
        }
    }

    fn on_continuation(&mut self, frame: &Frame, events: &mut Vec<H2Event>, out: &mut Vec<u8>) {
        let (id, done) = {
            match self.streams.get_mut(&frame.stream_id) {
                Some(s) if !s.headers_done => {
                    s.header_block.extend_from_slice(&frame.payload);
                    if frame.has_end_headers() {
                        s.headers_done = true;
                    }
                    (s.id, s.headers_done && s.end_stream_seen)
                }
                _ => {
                    events.push(H2Event::ProtocolError("stray CONTINUATION"));
                    self.send_goaway(out);
                    return;
                }
            }
        };
        if done {
            self.maybe_complete(id, events);
        }
    }

    fn on_data(&mut self, frame: &Frame, events: &mut Vec<H2Event>) {
        let (id, done) = {
            match self.streams.get_mut(&frame.stream_id) {
                Some(s) => {
                    if !s.headers_done {
                        // DATA 先于头完 → 协议错误（对照 §5.1 顺序）
                        events.push(H2Event::ProtocolError("DATA before END_HEADERS"));
                        return;
                    }
                    s.body.extend_from_slice(&frame.payload);
                    self.pending_window = self
                        .pending_window
                        .saturating_add(frame.payload.len() as u32);
                    if frame.has_end_stream() {
                        s.end_stream_seen = true;
                    }
                    (s.id, s.headers_done && s.end_stream_seen)
                }
                None => return, // 已关流上的 DATA：忽略
            }
        };
        if done {
            self.maybe_complete(id, events);
        }
    }

    /// 完成判定：头齐 + END_STREAM → HPACK 解码 + 伪头分解 →
    /// RequestComplete 事件。
    fn maybe_complete(&mut self, id: u32, events: &mut Vec<H2Event>) {
        let s = match self.streams.remove(&id) {
            Some(s) => s,
            None => return,
        };
        let decoded = match self.decoder.decode(&s.header_block) {
            Ok(h) => h,
            Err(_e) => {
                events.push(H2Event::ProtocolError("hpack decode error"));
                return;
            }
        };
        let mut method = None;
        let mut path = None;
        let mut authority = None;
        let mut headers = Vec::new();
        for (n, v) in decoded {
            if n.first() == Some(&b':') {
                match n.as_slice() {
                    b":method" => method = Some(v),
                    b":path" => path = Some(v),
                    b":authority" => authority = Some(v),
                    b":scheme" => {}
                    _ => {
                        events.push(H2Event::ProtocolError("unknown pseudo-header"));
                        return;
                    }
                }
            } else {
                headers.push(ParsedHeader {
                    name: n,
                    value: v,
                    invalid: false,
                });
            }
        }
        let method = match method.and_then(|m| Method::parse(&m)) {
            Some(m) => m,
            None => {
                events.push(H2Event::ProtocolError("missing/invalid :method"));
                return;
            }
        };
        let path = match path {
            Some(p) if !p.is_empty() => p,
            _ => {
                events.push(H2Event::ProtocolError("missing :path"));
                return;
            }
        };
        events.push(H2Event::RequestComplete {
            stream_id: id,
            method,
            path,
            authority,
            headers,
            body: s.body,
        });
    }

    /// GOAWAY（对照 ngx_http_v2 的 goaway；last_stream=0 简化）。
    fn send_goaway(&mut self, out: &mut Vec<u8>) {
        if self.closed {
            return;
        }
        self.closed = true;
        let mut p = Vec::with_capacity(8);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes()); // NO_ERROR
        write_frame(FrameType::GoAway, 0, 0, &p, out);
    }

    /// 响应帧构造（对照 ngx_http_v2 的 headers/data 序列化）：
    /// `:status` + 普通头（连接特定头剔除）经 HPACK 编码；body →
    /// DATA 帧（END_STREAM）。
    pub fn response_frames(
        &mut self,
        stream_id: u32,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Vec<u8> {
        // 小写化名字持有区（h2 线路要求头名小写——RFC 7540 §8.1.2；
        // 先收集再引用——String 堆地址稳定，借用寿命超出 encode）
        let kept: Vec<(String, &[u8])> = headers
            .iter()
            .filter(|(n, _)| {
                !matches!(
                    n.to_lowercase().as_str(),
                    "connection"
                        | "keep-alive"
                        | "transfer-encoding"
                        | "upgrade"
                        | "proxy-connection"
                )
            })
            .map(|(n, v)| (n.to_lowercase(), v.as_bytes()))
            .collect();
        let hdrs: Vec<(&[u8], &[u8])> = kept.iter().map(|(n, v)| (n.as_bytes(), *v)).collect();
        let block = hpack_encode(status, &hdrs);
        let mut out = Vec::with_capacity(block.len() + body.len() + 16);
        if body.is_empty() {
            write_frame(
                FrameType::Headers,
                flags::END_STREAM | flags::END_HEADERS,
                stream_id,
                &block,
                &mut out,
            );
        } else {
            write_frame(
                FrameType::Headers,
                flags::END_HEADERS,
                stream_id,
                &block,
                &mut out,
            );
            write_frame(
                FrameType::Data,
                flags::END_STREAM,
                stream_id,
                body,
                &mut out,
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::frame::{write_frame, FrameType};
    use super::*;

    fn client_preface_and_settings() -> Vec<u8> {
        let mut v = PREFACE.to_vec();
        // 空 SETTINGS
        write_frame(FrameType::Settings, 0, 0, &[], &mut v);
        v
    }

    /// 测试用请求块构造：新名形式字面量（0x00 + name + value 原始字节）。
    fn hpack_encode(headers: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (n, v) in headers {
            out.push(0x00);
            out.push(n.len() as u8);
            out.extend_from_slice(n);
            out.push(v.len() as u8);
            out.extend_from_slice(v);
        }
        out
    }

    fn request_frames(stream_id: u32, method: &[u8], path: &[u8], body: Option<&[u8]>) -> Vec<u8> {
        let hdrs: Vec<(&[u8], &[u8])> = vec![
            (b":method", method),
            (b":path", path),
            (b":scheme", b"http"),
            (b":authority", b"example.com"),
        ];
        let block = hpack_encode(&hdrs);
        let mut v = Vec::new();
        match body {
            None => {
                write_frame(
                    FrameType::Headers,
                    flags::END_STREAM | flags::END_HEADERS,
                    stream_id,
                    &block,
                    &mut v,
                );
            }
            Some(b) => {
                write_frame(
                    FrameType::Headers,
                    flags::END_HEADERS,
                    stream_id,
                    &block,
                    &mut v,
                );
                write_frame(FrameType::Data, flags::END_STREAM, stream_id, b, &mut v);
            }
        }
        v
    }

    #[test]
    fn preface_validation() {
        let mut c = H2Conn::new();
        // 不足 24 字节 → 等待
        assert!(!c.consume_preface(b"PRI * HT").unwrap());
        // 错误前言
        assert!(c.consume_preface(b"GET / HTTP/1.1\r\nHost: x\r").is_err());
        // 正确
        assert!(c.consume_preface(PREFACE).unwrap());
        assert!(c.preface_seen());
    }

    #[test]
    fn settings_ack_and_ping_echo() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        write_frame(FrameType::Settings, 0, 0, &[], &mut data);
        // PING payload 8 字节
        let mut ping = Vec::new();
        ping.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        write_frame(FrameType::Ping, 0, 0, &ping, &mut data);
        let events = c.feed(&data, &mut out);
        assert!(events.is_empty());
        // 输出：自家 SETTINGS + SETTINGS ACK + PING ACK（回显反转）
        // （RFC 7540 §6.5：服务器首个帧必须是SETTINGS——feed 最先行产出）
        assert!(out.len() > 9);
        // 第一帧：自家 SETTINGS（flags = 0）
        let f1 = super::super::frame::parse_frame(&out).unwrap().unwrap();
        assert_eq!(f1.kind, FrameType::Settings);
        assert_eq!(f1.flags, 0);
        // 第二帧：SETTINGS ACK
        let off = super::super::frame::FRAME_HEADER_LEN + f1.payload.len();
        let f2 = super::super::frame::parse_frame(&out[off..])
            .unwrap()
            .unwrap();
        assert_eq!(f2.kind, FrameType::Settings);
        assert_eq!(f2.flags & flags::ACK, flags::ACK);
        // 第三帧：PING ACK（payload 反转回显）
        let off2 = off + super::super::frame::FRAME_HEADER_LEN + f2.payload.len();
        let f3 = super::super::frame::parse_frame(&out[off2..])
            .unwrap()
            .unwrap();
        assert_eq!(f3.kind, FrameType::Ping);
        assert_eq!(f3.flags & flags::ACK, flags::ACK);
        assert_eq!(f3.payload, vec![8, 7, 6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn simple_get_completes() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        // preface 由调用方剥离（对照集成路径）——此处只喂帧
        let mut data = client_preface_and_settings();
        let _ = data.drain(..PREFACE.len());
        data.extend_from_slice(&request_frames(1, b"GET", b"/hello.txt", None));
        let events = c.feed(&data, &mut out);
        assert_eq!(events.len(), 1);
        match &events[0] {
            H2Event::RequestComplete {
                stream_id,
                method,
                path,
                authority,
                headers,
                body,
            } => {
                assert_eq!(*stream_id, 1);
                assert_eq!(*method, Method::Get);
                assert_eq!(path, b"/hello.txt");
                assert_eq!(authority.as_deref(), Some(b"example.com".as_slice()));
                assert!(headers.is_empty());
                assert!(body.is_empty());
            }
            other => panic!("unexpected event: {:?}", other),
        }
        // SETTINGS ACK 已产出
        assert!(!out.is_empty());
    }

    #[test]
    fn post_with_body_completes() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let data = request_frames(3, b"POST", b"/up", Some(b"payload"));
        let events = c.feed(&data, &mut out);
        assert_eq!(events.len(), 1);
        match &events[0] {
            H2Event::RequestComplete { body, .. } => assert_eq!(body, b"payload"),
            other => panic!("{:?}", other),
        }
        // 消费回补 WINDOW_UPDATE（帧头 length=4/type=8/stream=0）
        let has_wu = out
            .windows(9)
            .any(|w| w[2] == 4 && w[3] == 8 && w[4] == 0 && w[5..9] == [0, 0, 0, 0]);
        assert!(has_wu, "期待 WINDOW_UPDATE 帧: {:?}", out);
    }

    #[test]
    fn fragmented_headers_and_data() {
        // HEADERS（无 END_HEADERS）+ CONTINUATION + DATA 分片
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"GET"), (b":path", b"/x")];
        let block = hpack_encode(&hdrs);
        let mid = block.len() / 2;
        let mut data = Vec::new();
        write_frame(FrameType::Headers, 0, 5, &block[..mid], &mut data);
        write_frame(
            FrameType::Continuation,
            flags::END_HEADERS,
            5,
            &block[mid..],
            &mut data,
        );
        write_frame(FrameType::Data, 0, 5, b"ab", &mut data);
        write_frame(FrameType::Data, flags::END_STREAM, 5, b"cd", &mut data);

        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let events = c.feed(&data, &mut out);
        assert_eq!(events.len(), 1);
        match &events[0] {
            H2Event::RequestComplete {
                method, path, body, ..
            } => {
                assert_eq!(*method, Method::Get);
                assert_eq!(path, b"/x");
                assert_eq!(body, b"abcd");
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn headers_without_end_stream_waits() {
        // 头齐但无 END_STREAM/DATA → 不完成（等待）
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"GET"), (b":path", b"/y")];
        let block = hpack_encode(&hdrs);
        let mut data = Vec::new();
        write_frame(FrameType::Headers, flags::END_HEADERS, 7, &block, &mut data);
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let events = c.feed(&data, &mut out);
        assert!(events.is_empty());
        // 后续 END_STREAM DATA → 完成
        let mut data2 = Vec::new();
        write_frame(FrameType::Data, flags::END_STREAM, 7, &[], &mut data2);
        let events = c.feed(&data2, &mut out);
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn protocol_errors() {
        // HEADERS on stream 0
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        write_frame(FrameType::Headers, 0, 0, b"x", &mut data);
        let events = c.feed(&data, &mut out);
        assert!(matches!(events[0], H2Event::ProtocolError(_)));
        assert!(c.is_closed());
        // GOAWAY 已产出
        assert!(out.len() >= 9 + 8);

        // DATA before END_HEADERS
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        write_frame(FrameType::Headers, 0, 1, b"\x82", &mut data); // 头未完
        write_frame(FrameType::Data, flags::END_STREAM, 1, b"x", &mut data);
        let events = c.feed(&data, &mut out);
        assert!(events
            .iter()
            .any(|e| matches!(e, H2Event::ProtocolError(_))));
    }

    #[test]
    fn response_frames_shape() {
        let mut c = H2Conn::new();
        let out = c.response_frames(
            1,
            200,
            &[
                ("Content-Type".into(), "text/plain".into()),
                ("Connection".into(), "close".into()), // 剔除
            ],
            b"hello",
        );
        // 两帧：HEADERS(END_HEADERS) + DATA(END_STREAM)
        let f1 = super::super::frame::parse_frame(&out).unwrap().unwrap();
        assert_eq!(f1.kind, FrameType::Headers);
        assert_eq!(f1.stream_id, 1);
        assert!(f1.has_end_headers());
        assert!(!f1.has_end_stream());
        let hdr_len = ((out[0] as usize) << 16) | ((out[1] as usize) << 8) | out[2] as usize;
        let rest = &out[super::super::frame::FRAME_HEADER_LEN + hdr_len..];
        let f2 = super::super::frame::parse_frame(rest).unwrap().unwrap();
        assert_eq!(f2.kind, FrameType::Data);
        assert_eq!(f2.payload, b"hello");
        assert!(f2.has_end_stream());
    }

    #[test]
    fn response_frames_no_body() {
        let mut c = H2Conn::new();
        let out = c.response_frames(1, 204, &[], b"");
        let f = super::super::frame::parse_frame(&out).unwrap().unwrap();
        assert_eq!(f.kind, FrameType::Headers);
        assert!(f.has_end_stream());
        assert!(f.has_end_headers());
    }

    #[test]
    fn rst_stream_closes_stream() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        // 头齐未 END_STREAM 的流
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"GET"), (b":path", b"/z")];
        let block = hpack_encode(&hdrs);
        write_frame(FrameType::Headers, flags::END_HEADERS, 9, &block, &mut data);
        write_frame(FrameType::RstStream, 0, 9, &0u32.to_be_bytes(), &mut data);
        let events = c.feed(&data, &mut out);
        assert!(events.is_empty());
        // RST 后 DATA 忽略（不再产出事件）
        let mut data2 = Vec::new();
        write_frame(FrameType::Data, flags::END_STREAM, 9, b"x", &mut data2);
        let events = c.feed(&data2, &mut out);
        assert!(events.is_empty());
    }
}
