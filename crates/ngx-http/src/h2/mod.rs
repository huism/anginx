//! HTTP/2（RFC 7540）支持层——对照 nginx `src/http/v2/`。
//!
//! M7 范围：帧编解码 + 连接/流状态机（纯逻辑）+ http_server 集成
//! （h2c prior-knowledge + TLS ALPN h2）。简化决策见 [conn] 模块注释。

pub mod conn;
pub mod frame;

pub use conn::{H2Conn, H2Event};
pub use frame::{Frame, FrameType, PREFACE};
