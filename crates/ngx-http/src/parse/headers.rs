//! Header 行解析状态机。
//!
//! 对照 nginx `ngx_http_parse_header_line`（src/http/ngx_http_parse.c）。
//!
//! # 语义要点（vendor 1.27.4 源码核对）
//!
//! - name 有效字符（lowcase 表，vendor parse.c:834）：`0-9`、`A-Z`→小写、
//!   `a-z`、`-`；其余字符置 invalid_header 标记且**字符丢弃**
//! - `_`：`underscores_in_headers off`（默认）→ invalid 标记
//! - 控制字符（<=0x20、0x7f）与 `\0` → INVALID_HEADER 错误（→ 400）
//! - value：前导空格跳过、尾随空格 trim、中间空格保留；
//!   CR/LF 可产生空值行（`Name:\r\n`、`Name\r\n`）
//! - 空行（sw_start 遇 CR/LF）→ header 集合结束（对照 header_done）
//! - 行尾时序对照 nginx：CR → sw_almost_done 等 LF；lone LF 直接结束行
//! - 行长度 > [`crate::parse::MAX_HEADER_LINE`]（8192）→ TooLongLine
//!   （nginx 内部 494，对外 400，映射在 http 层）
//! - invalid 行：`ignore_invalid_headers on`（默认）→ 静默丢弃（M3 固定
//!   on 语义：照常产出但带 invalid 标记，由 http 层决定丢弃）

use crate::parse::MAX_HEADER_LINE;

/// 解析出的一条 header。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHeader {
    /// 名字（已小写化，对照 lowcase 表映射）
    pub name: Vec<u8>,
    /// 值（首尾空格已 trim——对照 vendor sw_space_after_value 仅处理 ' '，
    /// tab 等其他空白保留）
    pub value: Vec<u8>,
    /// invalid_header 标记（对照 r->invalid_header）：
    /// ignore_invalid_headers on（默认）时 http 层丢弃该行
    pub invalid: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderError {
    /// 对照 NGX_HTTP_PARSE_INVALID_HEADER → 400
    InvalidHeader,
    /// 行超长 → nginx 内部 494，对外 400
    TooLongLine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadersFeed {
    /// 需要更多数据
    NeedMore,
    /// 产出若干完整行；`done=true` 表示遇到空行（全部 header 完成）
    Progress {
        headers: Vec<ParsedHeader>,
        done: bool,
    },
    Error(HeaderError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    Name,
    SpaceBeforeValue,
    Value,
    SpaceAfterValue,
    /// CR 已收等待 LF（对照 sw_almost_done / sw_header_almost_done）。
    /// 挂起结局存 `pending_line`：Some=行尾 CR（LF 发射该行），
    /// None=空行 CR（LF 结束集合）。
    AlmostDone,
}

enum Step {
    Continue,
    Err(HeaderError),
    Line(ParsedHeader),
    Done,
}

pub struct HeadersParser {
    state: State,
    name: Vec<u8>,
    value: Vec<u8>,
    invalid: bool,
    line_len: usize,
    done: bool,
    /// AlmostDone 期间挂起的行（None = 空行 CR）
    pending_line: Option<ParsedHeader>,
}

impl Default for HeadersParser {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadersParser {
    pub fn new() -> Self {
        HeadersParser {
            state: State::Start,
            name: Vec::new(),
            value: Vec::new(),
            invalid: false,
            line_len: 0,
            done: false,
            pending_line: None,
        }
    }

    /// 增量喂入；一次可产出多行（数据含多个 header 时）。
    pub fn feed(&mut self, data: &[u8]) -> HeadersFeed {
        self.feed_progress(data).0
    }

    /// 同 [`feed`]，但返回**已消费字节数**（对照 [`super::request_line::
    /// RequestLineParser::feed_progress`] 的模式）：
    /// - `done=true`/错误：= 触发字节位置 + 1（其后字节属请求体/下一请求，
    ///   M4 body discard 需要该偏移区分 header 与 body）
    /// - `NeedMore`/未完成行：= data.len()（全部吸收入解析状态）
    pub fn feed_progress(&mut self, data: &[u8]) -> (HeadersFeed, usize) {
        if self.done {
            return (
                HeadersFeed::Progress {
                    headers: Vec::new(),
                    done: true,
                },
                data.len(),
            );
        }
        let mut headers = Vec::new();

        for (i, &b) in data.iter().enumerate() {
            self.line_len += 1;
            if self.line_len > MAX_HEADER_LINE {
                self.done = true;
                return (HeadersFeed::Error(HeaderError::TooLongLine), i + 1);
            }

            match self.step(b) {
                Step::Continue => {}
                Step::Err(e) => {
                    self.done = true;
                    return (HeadersFeed::Error(e), i + 1);
                }
                Step::Line(h) => headers.push(h),
                Step::Done => {
                    self.done = true;
                    return (
                        HeadersFeed::Progress {
                            headers,
                            done: true,
                        },
                        i + 1,
                    );
                }
            }
        }

        if headers.is_empty() {
            (HeadersFeed::NeedMore, data.len())
        } else {
            (
                HeadersFeed::Progress {
                    headers,
                    done: false,
                },
                data.len(),
            )
        }
    }

    fn step(&mut self, ch: u8) -> Step {
        match self.state {
            State::Start => {
                // 对照 sw_start：CR/LF → 空行（header 集合结束）
                match ch {
                    b'\r' => {
                        self.pending_line = None; // 空行标记
                        self.state = State::AlmostDone;
                        Step::Continue
                    }
                    b'\n' => Step::Done,
                    _ => {
                        self.begin_line();
                        self.state = State::Name;
                        // 对照 nginx sw_start default：**内联处理首字符**
                        // （与 sw_name 差异：无 ':' 分支；控制字符含
                        // 前导空格 → INVALID_HEADER 400）
                        if let Some(c) = lowcase(ch) {
                            self.name.push(c);
                        } else if ch == b'_' {
                            self.invalid = true;
                        } else if ch == b'\0' || ch <= 0x20 || ch == 0x7f {
                            return Step::Err(HeaderError::InvalidHeader);
                        } else {
                            // ':' 等表外字符：invalid 标记（首字符位置无 ':' 语义）
                            self.invalid = true;
                        }
                        Step::Continue
                    }
                }
            }
            State::Name => self.step_name_char(ch),
            State::SpaceBeforeValue => {
                // 对照 sw_space_before_value：前导空格跳过
                match ch {
                    b' ' => Step::Continue,
                    b'\r' => self.cr_in_line(),
                    b'\n' => self.lf_in_line(),
                    b'\0' => Step::Err(HeaderError::InvalidHeader),
                    _ => {
                        self.value.push(ch);
                        self.state = State::Value;
                        Step::Continue
                    }
                }
            }
            State::Value => {
                // 对照 sw_value：收集（含中间空格）；尾随 trim 在 build 时做
                match ch {
                    b' ' => {
                        self.state = State::SpaceAfterValue;
                        Step::Continue
                    }
                    b'\r' => self.cr_in_line(),
                    b'\n' => self.lf_in_line(),
                    b'\0' => Step::Err(HeaderError::InvalidHeader),
                    _ => {
                        self.value.push(ch);
                        Step::Continue
                    }
                }
            }
            State::SpaceAfterValue => {
                // 对照 sw_space_after_value：空格跳过；常规字符回 Value。
                // 回 Value 时先补回该空格——否则 "va lue" 中间空格被吞
                // （nginx header_end 机制等效保留中间空格）。
                match ch {
                    b' ' => Step::Continue,
                    b'\r' => self.cr_in_line(),
                    b'\n' => self.lf_in_line(),
                    _ => {
                        self.value.push(b' ');
                        self.value.push(ch);
                        self.state = State::Value;
                        Step::Continue
                    }
                }
            }
            State::AlmostDone => {
                // 对照 sw_almost_done / sw_header_almost_done：CR 后必须 LF
                if ch != b'\n' {
                    return Step::Err(HeaderError::InvalidHeader);
                }
                match self.pending_line.take() {
                    Some(h) => {
                        self.reset_line();
                        Step::Line(h)
                    }
                    None => Step::Done,
                }
            }
        }
    }

    /// Name 状态字符处理（对照 sw_name + lowcase 表）。
    /// 与 Start 首字符处理的差异：此位置 ':' 是 name 结束符。
    fn step_name_char(&mut self, ch: u8) -> Step {
        if let Some(c) = lowcase(ch) {
            self.name.push(c);
            return Step::Continue;
        }
        match ch {
            b':' => {
                self.state = State::SpaceBeforeValue;
                Step::Continue
            }
            b'_' => {
                // underscores_in_headers off（默认）→ invalid 标记
                self.invalid = true;
                Step::Continue
            }
            b'\r' => self.cr_in_line(),
            b'\n' => self.lf_in_line(),
            b'\0' => Step::Err(HeaderError::InvalidHeader),
            c if c <= 0x20 || c == 0x7f => Step::Err(HeaderError::InvalidHeader),
            _ => {
                // 其余字符：invalid 标记，字符丢弃（对照 else 分支）
                self.invalid = true;
                Step::Continue
            }
        }
    }

    /// 行内 CR：构建行快照，等 LF 发射（对照 sw_almost_done 时序）。
    fn cr_in_line(&mut self) -> Step {
        let header = self.build_header();
        self.pending_line = Some(header);
        self.state = State::AlmostDone;
        Step::Continue
    }

    /// 行内 lone LF：直接发射（lenient 模式，对照 goto done）。
    fn lf_in_line(&mut self) -> Step {
        let header = self.build_header();
        self.reset_line();
        Step::Line(header)
    }

    fn begin_line(&mut self) {
        self.name.clear();
        self.value.clear();
        self.invalid = false;
        self.line_len = 0; // 8192 上限按行计（对照每行独立 buffer 语义）
    }

    fn build_header(&self) -> ParsedHeader {
        let mut value = self.value.clone();
        // 首尾空白 trim（对照 header_start/header_end 机制）
        let start = value.iter().position(|&b| b != b' ').unwrap_or(value.len());
        let end = value
            .iter()
            .rposition(|&b| b != b' ')
            .map(|p| p + 1)
            .unwrap_or(0);
        value.truncate(end);
        value.drain(..start.min(end));
        ParsedHeader {
            name: self.name.clone(),
            value,
            invalid: self.invalid,
        }
    }

    fn reset_line(&mut self) {
        self.state = State::Start;
        self.name.clear();
        self.value.clear();
        self.invalid = false;
        self.line_len = 0;
        self.pending_line = None;
    }
}

/// lowcase 表映射（对照 vendor ngx_http_parse.c:834 static lowcase[]）：
/// 有效 name 字符 = `0-9`、`A-Z`→小写、`a-z`、`-`；其余 None。
fn lowcase(ch: u8) -> Option<u8> {
    match ch {
        b'-' => Some(b'-'),
        b'0'..=b'9' => Some(ch),
        b'A'..=b'Z' => Some(ch + 0x20),
        b'a'..=b'z' => Some(ch),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(name: &str, value: &str) -> ParsedHeader {
        ParsedHeader {
            name: name.as_bytes().to_vec(),
            value: value.as_bytes().to_vec(),
            invalid: false,
        }
    }

    #[test]
    fn basic_headers_and_done() {
        let mut p = HeadersParser::new();
        match p.feed(b"Host: example.com\r\nAccept: text/html\r\n\r\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(
                    headers,
                    vec![h("host", "example.com"), h("accept", "text/html"),]
                );
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn name_lowercased() {
        let mut p = HeadersParser::new();
        match p.feed(b"X-Custom-Header-MiXeD: v\r\n\r\n") {
            HeadersFeed::Progress { headers, .. } => {
                assert_eq!(headers[0].name, b"x-custom-header-mixed");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn value_trimmed_middle_preserved() {
        let mut p = HeadersParser::new();
        match p.feed(b"A:   val with middle   \r\n\r\n") {
            HeadersFeed::Progress { headers, .. } => {
                assert_eq!(headers[0].value, b"val with middle");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn empty_value_lines() {
        // "Name:\r\n" 与 "Name\r\n"（无冒号）都是合法空值行
        let mut p = HeadersParser::new();
        match p.feed(b"A:\r\nB\r\n\r\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers.len(), 2);
                assert_eq!(headers[0].value, b"");
                assert_eq!(headers[1].value, b"");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn underscore_marks_invalid() {
        // underscores_in_headers off（默认）→ invalid 标记
        let mut p = HeadersParser::new();
        match p.feed(b"X_Forward: v\r\n\r\n") {
            HeadersFeed::Progress { headers, .. } => {
                assert!(headers[0].invalid, "_ 应标记 invalid");
                assert_eq!(headers[0].name, b"xforward", "_ 字符应丢弃");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn invalid_char_marks_and_drops() {
        // '.'/@ 等不在 lowcase 表 → invalid 标记 + 字符丢弃
        let mut p = HeadersParser::new();
        match p.feed(b"X.Custom@!: v\r\n\r\n") {
            HeadersFeed::Progress { headers, .. } => {
                assert!(headers[0].invalid);
                assert_eq!(headers[0].name, b"xcustom");
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn control_char_error() {
        let mut p = HeadersParser::new();
        assert_eq!(
            p.feed(b"A\x01B: v\r\n"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );
        let mut p2 = HeadersParser::new();
        assert_eq!(
            p2.feed(b"A\x7f: v\r\n"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );
    }

    #[test]
    fn null_byte_error() {
        let mut p = HeadersParser::new();
        assert_eq!(
            p.feed(b"A: v\0x\r\n"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );
    }

    #[test]
    fn cr_without_lf_error() {
        let mut p = HeadersParser::new();
        assert_eq!(
            p.feed(b"A: v\rX"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );
    }

    #[test]
    fn lone_lf_tolerated() {
        let mut p = HeadersParser::new();
        match p.feed(b"A: v\nB: w\n\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers.len(), 2);
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn too_long_line() {
        let mut p = HeadersParser::new();
        let mut line = b"A: ".to_vec();
        line.extend(std::iter::repeat_n(b'v', MAX_HEADER_LINE));
        line.extend_from_slice(b"\r\n");
        assert_eq!(p.feed(&line), HeadersFeed::Error(HeaderError::TooLongLine));
    }

    #[test]
    fn fragmented_feed() {
        // CR/LF 跨 feed 边界（对照 sw_almost_done 等 LF 语义）
        let mut p = HeadersParser::new();
        assert_eq!(p.feed(b"A: val"), HeadersFeed::NeedMore);
        assert_eq!(p.feed(b"\r"), HeadersFeed::NeedMore); // CR 收，等 LF
        match p.feed(b"\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(!done);
                assert_eq!(headers, vec![h("a", "val")]);
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn multiple_feeds_mixed() {
        let mut p = HeadersParser::new();
        // 第一个 feed：一行完整 + 下一行开头
        match p.feed(b"A: 1\r\nB: 2") {
            HeadersFeed::Progress { headers, done } => {
                assert!(!done);
                assert_eq!(headers, vec![h("a", "1")]);
            }
            other => panic!("意外: {:?}", other),
        }
        match p.feed(b"\r\n\r\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers, vec![h("b", "2")]);
            }
            other => panic!("意外: {:?}", other),
        }
    }

    #[test]
    fn empty_input_immediately_done() {
        let mut p = HeadersParser::new();
        match p.feed(b"\r\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done && headers.is_empty());
            }
            other => panic!("意外: {:?}", other),
        }
    }
    #[test]
    fn edge_nul_space_lf_and_feed_after_done() {
        // SpaceBeforeValue 段 NUL → InvalidHeader（对照 null_byte 判定同臂）
        let mut p = HeadersParser::new();
        assert_eq!(
            p.feed(b"A: \0x\r\n"),
            HeadersFeed::Error(HeaderError::InvalidHeader)
        );

        // 值后直接 LF（无 CR）：行尾容忍（对照 sw_lf 语义）
        let mut p2 = HeadersParser::new();
        match p2.feed(b"A: v\n\n") {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers, vec![h("a", "v")]);
            }
            other => panic!("意外: {:?}", other),
        }

        // done 后继续 feed_progress：空 headers + done + 全消费偏移
        // （对照 body discard 的偏移语义——header 区外字节归 body）
        let mut p3 = HeadersParser::new();
        let (f1, off1) = p3.feed_progress(b"A: v\r\n\r\nbody-part");
        match f1 {
            HeadersFeed::Progress { headers, done } => {
                assert!(done);
                assert_eq!(headers, vec![h("a", "v")]);
            }
            other => panic!("意外: {:?}", other),
        }
        let (f2, off2) = p3.feed_progress(b"rest");
        match f2 {
            HeadersFeed::Progress { headers, done } => {
                assert!(done && headers.is_empty());
            }
            other => panic!("意外: {:?}", other),
        }
        assert_eq!(off2, b"rest".len(), "done 后全量消费");
        let _ = off1;
    }
}
