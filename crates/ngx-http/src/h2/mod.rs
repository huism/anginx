//! HTTP/2 (RFC 7540) support layer — mirrors nginx `src/http/v2/`.
//!
//! Scope: frame codec + connection/stream state machine (pure
//! logic) + `http_server` integration (h2c prior-knowledge and h2
//! over TLS via ALPN). See the [conn] module docs for simplification
//! decisions.

pub mod conn;
pub mod frame;
pub mod hpack;

pub use conn::{H2Conn, H2Event, InvalidPreface, StreamPriority};
pub use frame::{Frame, FrameType, PREFACE};
pub use hpack::{DecodedHeaders, HpackDecoder, HpackError};
