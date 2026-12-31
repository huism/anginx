//! HTTP/2 connection state machine (subset of nginx
//! `src/http/v2/ngx_http_v2.c` connection/stream handling).
//!
//! Design: a pure logic layer (testable on the host) — `feed` takes
//! bytes and emits events plus outgoing frames; the caller
//! (http_server) drives I/O and the request pipeline;
//! `response_frames` builds response frames.
//!
//! Stream completion condition: `headers_done && end_stream_seen`
//! (h2 request bodies are delimited by END_STREAM — RFC 7540 §8.1).
//!
//! Simplification decisions (flow control is implemented):
//! - Flow control: connection-level and stream-level windows in both
//!   directions (mirrors ngx_http_v2's two-layer connection/stream
//!   windows) — sent DATA is constrained by min(conn window, stream
//!   window); over-window body is held and resumed on WINDOW_UPDATE
//!   (END_STREAM rides the last chunk); on the receive side,
//!   connection-level WINDOW_UPDATE is returned in batches per
//!   consumption and the peer is forced to respect the window:
//!   connection overrun → CONNECTION_FLOW_CONTROL_ERROR + GOAWAY;
//!   stream overrun → RST_STREAM(FLOW_CONTROL_ERROR) (mirrors the
//!   ngx_http_v2 stream error path; the connection continues).
//!   INITIAL_WINDOW_SIZE takes effect (initial value for new streams
//!   and delta adjustment for open streams — mirrors
//!   ngx_http_v2_update_stream_window_size)
//! - PRIORITY: frame parsing (dependency/weight/exclusive — mirrors
//!   the ngx_http_v2_state_priority byte layout) plus priority-tree
//!   rank/rel_weight computation (mirrors the set_dependency formula
//!   and the waiting_queue comparison key); http_server's serial
//!   queue orders by dependency satisfaction + (rank ascending,
//!   rel_weight descending) — which is exactly nginx 1.27's
//!   semantics (vendor has no byte-level bandwidth allocation;
//!   weight/rel_weight only key the waiting queue); priority_limit
//!   DoS throttle implemented (ENHANCE_YOUR_CALM); ENABLE_PUSH
//!   ignored (no server push)
//! - Connection-specific headers (Connection/Keep-Alive/
//!   Transfer-Encoding/Upgrade) are leniently dropped (RFC 7540
//!   §8.1.2.2 says stream error)
//! - Pseudo-header strictness: :method/:path required;
//!   :scheme/:authority lenient (the RFC requires them — strictness
//!   deferred)
//! - HPACK: the self-contained [super::hpack] (RFC 7541-compliant
//!   static/dynamic tables + Huffman via the hpack crate decoder;
//!   the crate encoder is not interoperable — recorded in hpack.rs)

use std::collections::HashMap;

use super::hpack::{encode as hpack_encode, HpackDecoder};

use crate::parse::{Method, ParsedHeader};

use super::frame::{
    flags, parse_frame, parse_settings, parse_window_update, setting, write_frame, Frame,
    FrameType, PREFACE,
};

/// Connection-level default window (RFC 7540 §6.9.2 default 65535)
const DEFAULT_WINDOW: i32 = 65535;

/// concurrent_streams default (cf. the http2_max_concurrent_streams
/// default of ngx_http_v2_module — the config directive is not
/// implemented yet).
const V2_CONCURRENT_STREAMS: i64 = 128;
/// priority_limit initial value (cf. `ngx_max(h2scf->concurrent_streams,
/// 100)` — ngx_http_v2.c around line 250).
const PRIORITY_BUDGET_INIT: i64 = 128; // max(128, 100)
/// ENHANCE_YOUR_CALM error code (RFC 7540 §7.2).
const GOAWAY_ENHANCE_YOUR_CALM: u32 = 0x0b;
/// PROTOCOL_ERROR error code (RFC 7540 §7.2) — the GOAWAY code of the
/// client-header-timeout termination (cf. ngx_http_v2_read_handler's
/// timedout path finalizing with NGX_HTTP_V2_PROTOCOL_ERROR).
const GOAWAY_PROTOCOL_ERROR: u32 = 0x01;
/// Window upper bound (RFC: 2^31-1)
const MAX_WINDOW: i32 = 0x7FFF_FFFF;
/// Default max frame length (RFC §6.5.2: MAX_FRAME_SIZE may only be
/// raised — chunking at 16384 is always legal)
const MAX_FRAME: usize = 16384;

/// Request-assembly intermediate state.
struct Stream {
    id: u32,
    /// HPACK block accumulation (HEADERS + CONTINUATION)
    header_block: Vec<u8>,
    body: Vec<u8>,
    headers_done: bool,
    end_stream_seen: bool,
    /// Stream-level receive window (mirrors hirc->window_size; the
    /// window is enforced before END_STREAM — overrun → RST_STREAM
    /// FLOW_CONTROL_ERROR)
    recv_window: i32,
}

/// Events emitted by `feed`.
#[derive(Debug, PartialEq)]
pub enum H2Event {
    /// A complete request (headers + body; pseudo-headers decomposed)
    RequestComplete {
        stream_id: u32,
        method: Method,
        /// `:path` (with `?args` verbatim)
        path: Vec<u8>,
        /// `:authority` (Host-header semantics)
        authority: Option<Vec<u8>>,
        /// Regular headers (pseudo-headers removed; h2 wire names
        /// must be lowercase)
        headers: Vec<ParsedHeader>,
        body: Vec<u8>,
    },
    /// Protocol error (the caller should send the GOAWAY already in
    /// `out` and close the connection)
    ProtocolError(&'static str),
    /// RST_STREAM (the caller aborts the task for this stream —
    /// mirrors h2 proxy stream abort)
    StreamReset(u32),
}

/// Preface mismatch error (mirrors ngx_http_v2_state_preface: a
/// connection-level error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidPreface;

/// Stream priority fields (mirrors `ngx_http_v2_node_t`'s
/// weight/dependency — the product of PRIORITY frame parsing; input
/// to http_server's queue scheduling).
///
/// Parsing mirrors ngx_http_v2_state_priority: dependency = the first
/// u32 of the payload (bit 31 = exclusive); weight = payload[4] + 1
/// (1..256).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamPriority {
    /// Dependency stream id (0 = no dependency / root)
    pub dependency: u32,
    /// Weight (1..256)
    pub weight: u32,
    /// Exclusive flag (dependency bit 31)
    pub exclusive: bool,
    /// Tree depth (mirrors `ngx_http_v2_node_t.rank`: children of the
    /// root = 1, +1 per level — first scheduling key: shallower wins)
    pub rank: u32,
    /// Relative weight (mirrors `node->rel_weight`: child of root =
    /// weight/256; deeper = parent.rel_weight/256 * weight — within
    /// the same rank, larger wins; the ngx_http_v2_waiting_queue
    /// comparison key)
    pub rel_weight: f64,
}

/// Default priority (streams with no PRIORITY frame): root-child form
/// (rank 1) with zero relative weight — scheduled below any sibling
/// that declares a weight (preserving the existing ordering
/// semantics: higher weight first), above deeper streams (rank
/// ascending).
impl Default for StreamPriority {
    fn default() -> Self {
        Self {
            dependency: 0,
            weight: 0,
            exclusive: false,
            rank: 1,
            rel_weight: 0.0,
        }
    }
}

/// The h2 connection state machine.
///
/// ```
/// use ngx_http::h2::conn::H2Conn;
/// use ngx_http::h2::frame::PREFACE;
///
/// let mut conn = H2Conn::new();
/// // Consume the 24-byte connection preface first.
/// assert!(conn.consume_preface(PREFACE).unwrap());
/// // Feeding a SETTINGS ack frame produces no events; the local
/// // SETTINGS frame is emitted on the first feed.
/// let mut out = Vec::new();
/// let events = conn.feed(&[], &mut out);
/// assert!(events.is_empty());
/// assert!(conn.settings_sent());
/// assert!(!out.is_empty());
/// ```
pub struct H2Conn {
    decoder: HpackDecoder,
    preface_seen: bool,
    /// The local SETTINGS frame has been emitted (mirrors RFC 7540
    /// §6.5: SETTINGS must be the first frame of the connection)
    settings_sent: bool,
    streams: HashMap<u32, Stream>,
    /// Consumed bytes awaiting a WINDOW_UPDATE return (connection-level,
    /// batched)
    pending_window: u32,
    /// Consumed request DATA awaiting a stream-level WINDOW_UPDATE
    /// return (stream_id → accumulated increment, batched to the end
    /// of the frame batch — mirrors the ngx_http_v2 per-stream request
    /// body window update path: without it the peer stalls at the
    /// initial stream window when uploading more than 65535 bytes)
    pending_stream_wu: HashMap<u32, u32>,
    /// Connection-level send window (mirrors the ngx_http_v2 send
    /// window; constrains DATA)
    send_window: i32,
    /// Connection-level receive window (peer window enforcement;
    /// negative → FLOW_CONTROL_ERROR)
    recv_window: i32,
    /// Stream-level send window table (response streams: stream_id →
    /// remaining credit; mirrors the hws window of ngx_http_v2_stream_t).
    /// Removed once the stream is finalized (END_STREAM fully sent);
    /// WINDOW_UPDATE for unknown streams is ignored — mirroring RFC
    /// §6.9: updates arriving after the stream closed are dropped.
    send_windows: HashMap<u32, i32>,
    /// Stream-level initial window (peer SETTINGS INITIAL_WINDOW_SIZE;
    /// mirrors the ngx_http_v2 stream window size default — RFC §6.9.2
    /// 65535)
    initial_window: i32,
    /// Stream priority table (product of PRIORITY frame parsing —
    /// mirrors the weight/dependency of ngx_http_v2_node_t; input to
    /// http_server's queue scheduling)
    priorities: HashMap<u32, StreamPriority>,
    /// PRIORITY frame budget (mirrors the DoS throttle of
    /// ngx_http_v2_connection_t.priority_limit: initial value =
    /// max(concurrent_streams, 100); decremented per PRIORITY frame →
    /// 0 → ENHANCE_YOUR_CALM connection error; on stream open +=
    /// concurrent_streams — cf. ngx_http_v2.c lines 250/1990/3099)
    priority_budget: i64,
    /// Over-window DATA awaiting send ((stream_id, remainder);
    /// END_STREAM rides the last chunk — sent after a WINDOW_UPDATE,
    /// mirroring the ngx_http_v2_send_chain window check)
    pending_data: Vec<(u32, Vec<u8>)>,
    settings_acked: bool,
    closed: bool,
    /// Unconsumed bytes from the previous feed — a frame may span read
    /// boundaries (cf. the incremental frame state machine of
    /// ngx_http_v2); prepended to the next feed
    pending: Vec<u8>,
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
            pending_stream_wu: HashMap::new(),
            send_window: DEFAULT_WINDOW,
            recv_window: DEFAULT_WINDOW,
            send_windows: HashMap::new(),
            initial_window: DEFAULT_WINDOW,
            priorities: HashMap::new(),
            priority_budget: PRIORITY_BUDGET_INIT,
            pending_data: Vec::new(),
            settings_acked: false,
            closed: false,
            pending: Vec::new(),
        }
    }

    pub fn preface_seen(&self) -> bool {
        self.preface_seen
    }

    /// The current connection-level send window (the mirror-sync read
    /// source — cf. the http_server window accounting)
    pub fn send_window_value(&self) -> i32 {
        self.send_window
    }

    /// The current INITIAL_WINDOW_SIZE (the stream-window default for
    /// the relay mirror)
    pub fn initial_window_value(&self) -> i32 {
        self.initial_window
    }

    /// The stream-level send window entry (`None` = no entry for the
    /// stream — a stream-level WINDOW_UPDATE for it is ignored, cf.
    /// RFC §6.9)
    pub fn stream_window_value(&self, stream_id: u32) -> Option<i32> {
        self.send_windows.get(&stream_id).copied()
    }

    /// Create the stream-level send window entry (lazy — mirrors the
    /// response_frames entry creation; the proxy relay needs it at
    /// dispatch/queue time so the stream-level WINDOW_UPDATE deltas
    /// land in the truth instead of being dropped)
    pub fn ensure_stream_window(&mut self, stream_id: u32) {
        self.send_windows
            .entry(stream_id)
            .or_insert(self.initial_window);
    }

    /// Absorb the relay's window consumption into the truth (the
    /// stream task decrements the shared mirror only — the H2Conn
    /// lives in the conn task): the connection window and the stream
    /// entry take the spent bytes (clamped — consumers clamp at use)
    pub fn absorb_relay_spent(&mut self, stream_id: u32, conn_spent: i32, stream_spent: i32) {
        self.send_window = (self.send_window as i64 - conn_spent as i64)
            .clamp(i32::MIN as i64, MAX_WINDOW as i64) as i32;
        if stream_spent != 0 {
            if let Some(w) = self.send_windows.get_mut(&stream_id) {
                *w = (*w as i64 - stream_spent as i64).clamp(i32::MIN as i64, MAX_WINDOW as i64)
                    as i32;
            }
        }
    }

    /// Whether the local SETTINGS frame has been emitted (used on
    /// the first `feed` — the SETTINGS-first channel criterion).
    pub fn settings_sent(&self) -> bool {
        self.settings_sent
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Preface check (mirrors ngx_http_v2_state_preface: the first
    /// 24 bytes must equal the constant). Fewer than 24 bytes →
    /// `Ok(false)` (wait for more); mismatch → `Err`. On match, sets
    /// the flag and returns `Ok(true)` (the caller strips the 24
    /// bytes and feeds the rest to `feed`).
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

    /// Feed frame data (preface already stripped) and get events;
    /// outgoing frames are appended to `out`.
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<u8>) -> Vec<H2Event> {
        let mut events = Vec::new();
        // our own SETTINGS first frame (cf. RFC 7540 §6.5 / ngx_http_v2 initialization)
        if !self.settings_sent {
            self.settings_sent = true;
            write_frame(FrameType::Settings, 0, 0, &[], out);
        }
        // frame reassembly across feed calls: a frame may span read
        // boundaries (cf. the incremental frame state machine of
        // ngx_http_v2) — prepend the leftover of the previous feed and
        // retain any incomplete tail for the next one
        let combined: Vec<u8>;
        let mut buf: &[u8] = if self.pending.is_empty() {
            data
        } else {
            combined = {
                let mut v = std::mem::take(&mut self.pending);
                v.extend_from_slice(data);
                v
            };
            &combined
        };
        while !buf.is_empty() && !self.closed {
            if buf.len() < super::frame::FRAME_HEADER_LEN {
                self.pending.extend_from_slice(buf);
                break;
            }
            // wire frame length (the frame header length field; authoritative after payload stripping)
            let wire_len = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
            let frame = match parse_frame(buf) {
                Ok(Some(f)) => f,
                Ok(None) => {
                    // frame incomplete: retain the partial bytes for the next feed
                    self.pending.extend_from_slice(buf);
                    break;
                }
                Err(_) => {
                    events.push(H2Event::ProtocolError("frame error"));
                    self.send_goaway(out);
                    return events;
                }
            };
            if buf.len() < super::frame::FRAME_HEADER_LEN + wire_len {
                self.pending.extend_from_slice(buf);
                break;
            }
            buf = &buf[super::frame::FRAME_HEADER_LEN + wire_len..];

            match frame.kind {
                FrameType::Settings => self.on_settings(&frame, &mut events, out),
                FrameType::Ping => {
                    if frame.flags & flags::ACK == 0 {
                        // PING ACK echo (cf. the payload-reversal semantics)
                        let mut p = frame.payload.clone();
                        p.reverse();
                        write_frame(FrameType::Ping, flags::ACK, 0, &p, out);
                    }
                }
                FrameType::Headers => self.on_headers(&frame, &mut events, out),
                FrameType::Continuation => self.on_continuation(&frame, &mut events, out),
                FrameType::Data => {
                    // frame length cap (RFC §6.5.2: over MAX_FRAME_SIZE →
                    // FRAME_SIZE_ERROR connection error)
                    if wire_len > MAX_FRAME {
                        events.push(H2Event::ProtocolError("frame size error"));
                        self.send_goaway(out);
                        return events;
                    }
                    self.on_data(&frame, &mut events, out);
                }
                FrameType::WindowUpdate => {
                    // window replenishment → resume pending DATA (cf. the ngx_http_v2
                    // send-window update path): stream 0 = connection level;
                    // nonzero = stream level (cf. the hirc/hws window updates; unknown streams
                    // ignored — RFC §6.9 discards updates arriving after stream close)
                    if let Some(inc) = parse_window_update(&frame.payload) {
                        if frame.stream_id == 0 {
                            self.send_window = (self.send_window as i64 + inc as i64)
                                .min(MAX_WINDOW as i64)
                                as i32;
                        } else if let Some(w) = self.send_windows.get_mut(&frame.stream_id) {
                            *w = (*w as i64 + inc as i64).min(MAX_WINDOW as i64) as i32;
                        }
                        self.flush_pending(out);
                    }
                }
                FrameType::RstStream => {
                    self.streams.remove(&frame.stream_id);
                    // stream-level send window and pending DATA dropped on stream reset
                    self.send_windows.remove(&frame.stream_id);
                    self.pending_data.retain(|(sid, _)| *sid != frame.stream_id);
                    events.push(H2Event::StreamReset(frame.stream_id));
                }
                FrameType::GoAway => {
                    self.closed = true;
                }
                FrameType::Priority => self.on_priority(&frame, &mut events, out),
                FrameType::PushPromise => {}
            }
        }
        // batched WINDOW_UPDATE (connection-level consumption replenish; receive window synced)
        if self.pending_window > 0 && !self.closed {
            let inc = std::mem::take(&mut self.pending_window);
            self.recv_window = (self.recv_window as i64 + inc as i64).min(MAX_WINDOW as i64) as i32;
            let mut p = Vec::with_capacity(4);
            p.extend_from_slice(&inc.to_be_bytes());
            write_frame(FrameType::WindowUpdate, 0, 0, &p, out);
        }
        // batched stream-level WINDOW_UPDATE (consumed request DATA
        // replenished per stream; the local stream receive window is
        // raised in step — the peer's send credit grows by the same
        // delta. Streams closed within the batch are skipped: the peer
        // ignores updates for closed streams (RFC §6.9), and the
        // accounting dies with the stream entry)
        if !self.pending_stream_wu.is_empty() && !self.closed {
            let takes = std::mem::take(&mut self.pending_stream_wu);
            for (sid, inc) in takes {
                if inc == 0 {
                    continue;
                }
                // a stream closed within the batch (END_STREAM / RST)
                // keeps no entry: the accounting dies with it and the
                // peer would ignore the update anyway (RFC §6.9)
                if let Some(s) = self.streams.get_mut(&sid) {
                    s.recv_window =
                        (s.recv_window as i64 + inc as i64).min(MAX_WINDOW as i64) as i32;
                    let mut p = Vec::with_capacity(4);
                    p.extend_from_slice(&inc.to_be_bytes());
                    write_frame(FrameType::WindowUpdate, 0, sid, &p, out);
                }
            }
        }
        // pending DATA resume (within window headroom)
        if !self.closed {
            self.flush_pending(out);
        }
        events
    }

    /// Resume pending DATA (mirrors the ngx_http_v2_send_chain window
    /// check): chunks by min(connection window, stream window) and
    /// MAX_FRAME; the last chunk carries END_STREAM (the stream window
    /// table entry is removed once the stream is finalized).
    fn flush_pending(&mut self, out: &mut Vec<u8>) {
        loop {
            if self.send_window <= 0 {
                break; // connection window exhausted: wait for a connection-level WINDOW_UPDATE
            }
            // candidates: the first pending with "non-empty and stream window > 0" (FIFO order kept —
            // cf. the send-chain order)
            let pos = match self.pending_data.iter().position(|(sid, d)| {
                !d.is_empty() && self.send_windows.get(sid).map(|w| *w > 0).unwrap_or(false)
            }) {
                Some(p) => p,
                None => break,
            };
            let sid = self.pending_data[pos].0;
            let sw = self.send_windows[&sid];
            let n = self.send_window.min(sw).max(0) as usize;
            let n = n.min(MAX_FRAME).min(self.pending_data[pos].1.len());
            let chunk = self.pending_data[pos].1[..n].to_vec();
            self.pending_data[pos].1.drain(..n);
            self.send_window -= n as i32;
            *self.send_windows.get_mut(&sid).expect("候选已检") -= n as i32;
            let last = self.pending_data[pos].1.is_empty();
            if last {
                // stream finalized: stream-window table entry removed (cf. the stream-destroy path)
                self.send_windows.remove(&sid);
            }
            write_frame(
                FrameType::Data,
                if last { flags::END_STREAM } else { 0 },
                sid,
                &chunk,
                out,
            );
        }
        self.pending_data.retain(|(_, d)| !d.is_empty());
    }

    /// Query stream priority (including tree depth / relative weight
    /// computation — mirrors `ngx_http_v2_node_t`'s rank/rel_weight):
    /// collects the dependency chain upward (cycle guard: chain length
    /// capped at 64), then computes top-down using the nginx formula —
    /// rank increments per level (children of root = 1);
    /// rel_weight = parent.rel/256 times weight (virtual root rel =
    /// 1.0 — mirrors set_dependency line 4815 and NGX_HTTP_V2_ROOT).
    /// Scheduling semantics mirror the ngx_http_v2_waiting_queue
    /// comparison key (rank ascending, rel_weight descending within
    /// the same rank).
    pub fn stream_priority(&self, id: u32) -> Option<StreamPriority> {
        let mut rec = *self.priorities.get(&id)?;
        // dependency-chain collection: [id, parent, grandparent, ...] (stops at root/unknown/cycle;
        // cf. set_dependency line 4806: dependency on unknown/closed nodes → parent
        // falls back to ROOT — this node is a child of the root)
        let mut chain: Vec<u32> = vec![id];
        let mut cur = id;
        while let Some(r) = self.priorities.get(&cur) {
            let dep = r.dependency;
            if dep == 0 || chain.contains(&dep) || chain.len() >= 64 {
                break;
            }
            if self.priorities.contains_key(&dep) {
                chain.push(dep);
                cur = dep;
            } else {
                break;
            }
        }
        // top-down rank/rel_weight computation (virtual root rel = 1.0)
        let mut parent_rel = 1.0f64;
        for &sid in chain.iter().rev() {
            let w = self.priorities[&sid].weight as f64;
            parent_rel = (parent_rel / 256.0) * w;
        }
        rec.rank = chain.len() as u32;
        rec.rel_weight = parent_rel;
        Some(rec)
    }

    /// PRIORITY frame (mirrors the per-item checks of
    /// ngx_http_v2_state_priority): length ≠ 5 → SIZE_ERROR (RFC 7540
    /// §5.3 payload = E + 31-bit dependency + 8-bit weight — cf.
    /// `NGX_HTTP_V2_PRIORITY_SIZE`; a real client sends 5 octets, an
    /// 8-octet check would reject every legitimate frame);
    /// sid == 0 / self dependency → PROTOCOL_ERROR; parses dependency
    /// (bit 31 = exclusive) and weight (payload[4] + 1 — mirrors the
    /// nginx byte layout).
    fn on_priority(&mut self, frame: &Frame, events: &mut Vec<H2Event>, out: &mut Vec<u8>) {
        if frame.payload.len() != 5 {
            events.push(H2Event::ProtocolError("frame size error"));
            self.send_goaway(out);
            return;
        }
        if frame.stream_id == 0 {
            events.push(H2Event::ProtocolError("PRIORITY on stream 0"));
            self.send_goaway(out);
            return;
        }
        let dep_raw = u32::from_be_bytes([
            frame.payload[0],
            frame.payload[1],
            frame.payload[2],
            frame.payload[3],
        ]);
        let depend = dep_raw & 0x7fff_ffff;
        let excl = dep_raw >> 31 != 0;
        let weight = frame.payload[4] as u32 + 1;
        if depend == frame.stream_id {
            events.push(H2Event::ProtocolError("PRIORITY self dependency"));
            self.send_goaway(out);
            return;
        }
        // priority_limit decrement (cf. line 1990: --priority_limit == 0 →
        // ENHANCE_YOUR_CALM)
        self.priority_budget -= 1;
        if self.priority_budget == 0 {
            events.push(H2Event::ProtocolError("too many PRIORITY frames"));
            self.send_goaway_code(GOAWAY_ENHANCE_YOUR_CALM, out);
            return;
        }
        self.priorities.insert(
            frame.stream_id,
            StreamPriority {
                dependency: depend,
                weight,
                exclusive: excl,
                // rank/rel_weight computed along the dependency chain at query time (stream_priority)
                rank: 0,
                rel_weight: 0.0,
            },
        );
    }

    fn on_settings(&mut self, frame: &Frame, events: &mut Vec<H2Event>, out: &mut Vec<u8>) {
        for (id, val) in parse_settings(&frame.payload) {
            if id == setting::HEADER_TABLE_SIZE {
                self.decoder.set_max_table_size(val as usize);
            } else if id == setting::INITIAL_WINDOW_SIZE {
                // stream-level window initial value (cf. the ngx_http_v2 stream window
                // size setup path): out of bounds → connection error (RFC §6.5.2);
                // open-stream incremental adjustment (cf. the update_stream_window_size
                // delta semantics); the connection-level window is unaffected (RFC: INITIAL_
                // WINDOW_SIZE is stream-level only)
                if val > MAX_WINDOW as u32 {
                    events.push(H2Event::ProtocolError("initial window size error"));
                    self.send_goaway(out);
                    return;
                }
                let delta = val as i64 - self.initial_window as i64;
                self.initial_window = val as i32;
                for w in self.send_windows.values_mut() {
                    *w = (*w as i64 + delta).clamp(i32::MIN as i64, MAX_WINDOW as i64) as i32;
                }
            }
            // MAX_CONCURRENT_STREAMS/ENABLE_PUSH: not effective (deviation recorded)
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
        // RFC 7540 §4.3 PRIORITY flag (0x20): the payload is prefixed
        // with the 5-octet stream-dependency field (E + 31-bit
        // dependency + 8-bit weight); the HPACK block follows. A client
        // that conveys priority inline (browsers do on navigations)
        // would otherwise feed the dependency octets into HPACK as a
        // corrupt block start. cf. ngx_http_v2_state_headers (the
        // priority skip and the dependency fold below).
        let mut header_block: &[u8] = &frame.payload;
        if frame.flags & flags::PRIORITY != 0 {
            // length < 5 + empty block → SIZE_ERROR (cf. nginx
            // "HEADERS frame with incorrect length" / "empty header block")
            if frame.payload.len() < 6 {
                events.push(H2Event::ProtocolError("HEADERS priority size error"));
                self.send_goaway(out);
                return;
            }
            let dep_raw = u32::from_be_bytes([
                frame.payload[0],
                frame.payload[1],
                frame.payload[2],
                frame.payload[3],
            ]);
            let depend = dep_raw & 0x7fff_ffff;
            let excl = dep_raw >> 31 != 0;
            let weight = frame.payload[4] as u32 + 1;
            if depend == frame.stream_id {
                events.push(H2Event::ProtocolError("HEADERS self dependency"));
                self.send_goaway(out);
                return;
            }
            header_block = &frame.payload[5..];
            // fold into the priority table (cf. nginx: `priority ||
            // node->parent == NULL → node->weight = weight;
            // ngx_http_v2_set_dependency(depend, excl)` — rank /
            // rel_weight are computed along the chain at query time,
            // same as the PRIORITY-frame path)
            self.priorities.insert(
                frame.stream_id,
                StreamPriority {
                    dependency: depend,
                    weight,
                    exclusive: excl,
                    rank: 0,
                    rel_weight: 0.0,
                },
            );
        }
        let s = Stream {
            id: frame.stream_id,
            header_block: header_block.to_vec(),
            body: Vec::new(),
            headers_done: frame.has_end_headers(),
            end_stream_seen: frame.has_end_stream(),
            recv_window: self.initial_window,
        };
        let id = s.id;
        let done = s.headers_done && s.end_stream_seen;
        self.streams.insert(id, s);
        // Send-window entry at stream open: a stream-level WINDOW_UPDATE
        // may arrive in the same batch as — or immediately after — the
        // opening HEADERS, before any server-side dispatch registers the
        // stream. From this point the stream is known, so the entry must
        // exist for the update delta to land (RFC §6.9 discards updates
        // only for unknown streams). Clients that replenish their receive
        // window at stream setup — before any response data flows — rely
        // on this: dropping those updates leaves the relay parked at the
        // default window while the client believes its replenishment was
        // delivered (it will not send another one).
        self.send_windows.entry(id).or_insert(self.initial_window);
        // priority_limit replenish (cf. line 3099: stream creation += concurrent_streams)
        self.priority_budget += V2_CONCURRENT_STREAMS;
        if done {
            self.maybe_complete(id, events, out);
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
            self.maybe_complete(id, events, out);
        }
    }

    fn on_data(&mut self, frame: &Frame, events: &mut Vec<H2Event>, out: &mut Vec<u8>) {
        // peer window-guard enforcement (cf. the ngx_http_v2 recv-window check:
        // CONNECTION_FLOW_CONTROL_ERROR — RFC §6.9.1 over-window is a connection error)
        self.recv_window = self.recv_window.saturating_sub(frame.payload.len() as i32);
        if self.recv_window < 0 {
            events.push(H2Event::ProtocolError("connection flow control error"));
            self.send_goaway(out);
            return;
        }
        let (id, done) = {
            match self.streams.get_mut(&frame.stream_id) {
                Some(s) => {
                    if !s.headers_done {
                        // DATA before headers complete → protocol error (cf. the §5.1
                        // ordering); connection-level GOAWAY — a bare event without
                        // termination leaves the client hanging
                        events.push(H2Event::ProtocolError("DATA before END_HEADERS"));
                        self.send_goaway(out);
                        return;
                    }
                    // stream-level window-guard enforcement (cf. the ngx_http_v2 stream-window check:
                    // stream error RST_STREAM FLOW_CONTROL_ERROR — the connection
                    // continues, cf. RFC §6.9.1)
                    s.recv_window = s.recv_window.saturating_sub(frame.payload.len() as i32);
                    if s.recv_window < 0 {
                        let sid = s.id;
                        self.streams.remove(&sid);
                        self.send_windows.remove(&sid);
                        self.pending_data.retain(|(x, _)| *x != sid);
                        // RST_STREAM payload = error code (RFC §7.2)
                        let mut p = Vec::with_capacity(4);
                        p.extend_from_slice(&3u32.to_be_bytes()); // FLOW_CONTROL_ERROR
                        write_frame(FrameType::RstStream, 0, sid, &p, out);
                        events.push(H2Event::StreamReset(sid));
                        return;
                    }
                    s.body.extend_from_slice(&frame.payload);
                    self.pending_window = self
                        .pending_window
                        .saturating_add(frame.payload.len() as u32);
                    // stream-level replenish accounting (flushed at
                    // batch end next to the connection-level one)
                    self.pending_stream_wu
                        .entry(s.id)
                        .and_modify(|acc| *acc = acc.saturating_add(frame.payload.len() as u32))
                        .or_insert(frame.payload.len() as u32);
                    if frame.has_end_stream() {
                        s.end_stream_seen = true;
                    }
                    (s.id, s.headers_done && s.end_stream_seen)
                }
                None => return, // DATA on a closed stream: ignored
            }
        };
        if done {
            self.maybe_complete(id, events, out);
        }
    }

    /// Completion check: headers done + END_STREAM → HPACK decode +
    /// pseudo-header decomposition → RequestComplete event.
    fn maybe_complete(&mut self, id: u32, events: &mut Vec<H2Event>, out: &mut Vec<u8>) {
        let s = match self.streams.remove(&id) {
            Some(s) => s,
            None => return,
        };
        let decoded = match self.decoder.decode(&s.header_block) {
            Ok(h) => h,
            Err(_e) => {
                // compression failure is connection-level (cf. the
                // COMPRESSION_ERROR path of ngx_http_v2 / RFC 7540
                // §6.2): GOAWAY + close — a bare event without
                // termination leaves the client waiting for a response
                // that never arrives
                events.push(H2Event::ProtocolError("hpack decode error"));
                self.send_goaway(out);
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
                        self.send_goaway(out);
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
                self.send_goaway(out);
                return;
            }
        };
        let path = match path {
            Some(p) if !p.is_empty() => p,
            _ => {
                events.push(H2Event::ProtocolError("missing :path"));
                self.send_goaway(out);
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

    /// GOAWAY (mirrors the ngx_http_v2 goaway; last_stream=0 is a
    /// simplification).
    fn send_goaway(&mut self, out: &mut Vec<u8>) {
        self.send_goaway_code(0, out);
    }

    /// GOAWAY with an explicit error code (mirrors the error argument
    /// of ngx_http_v2_connection_error; last_stream_id = 0 — cf.
    /// connection-level errors without stream context).
    fn send_goaway_code(&mut self, code: u32, out: &mut Vec<u8>) {
        if self.closed {
            return;
        }
        self.closed = true;
        let mut p = Vec::with_capacity(8);
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&code.to_be_bytes());
        write_frame(FrameType::GoAway, 0, 0, &p, out);
    }

    /// Build the GOAWAY frame terminating the connection on a
    /// client-header timeout (mirrors ngx_http_v2_read_handler's
    /// timedout path: ngx_http_finalize_connection with
    /// NGX_HTTP_V2_PROTOCOL_ERROR). The caller flushes the frame and
    /// then closes the connection; an already-closed state produces
    /// an empty vec (nothing left to announce).
    pub fn timeout_goaway_frames(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        self.send_goaway_code(GOAWAY_PROTOCOL_ERROR, &mut out);
        out
    }

    /// Build response frames (mirrors ngx_http_v2's headers/data
    /// serialization): `:status` + regular headers (connection-specific
    /// headers removed) encoded with HPACK; body → DATA frame
    /// (END_STREAM).
    pub fn response_frames(
        &mut self,
        stream_id: u32,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Vec<u8> {
        // lowercased name retention area (h2 wire requires lowercase header names — RFC 7540 §8.1.2;
        // collect first then reference — the String heap address is stable, the borrow outlives encode)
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
            // send-window constraint (cf. ngx_http_v2_send_chain): the first chunk is limited by
            // min(connection window, stream window) and MAX_FRAME; over-window headroom is pending
            // (resumed by WINDOW_UPDATE, END_STREAM rides the last chunk). The stream-window entry
            // is created lazily (initial = the current INITIAL_WINDOW_SIZE); stream finalization
            // (single frame fully sent) removes it
            let w = self
                .send_windows
                .entry(stream_id)
                .or_insert(self.initial_window);
            let avail = self.send_window.min(*w).max(0) as usize;
            let n = avail.min(MAX_FRAME).min(body.len());
            if n > 0 {
                write_frame(
                    FrameType::Data,
                    if n == body.len() {
                        flags::END_STREAM
                    } else {
                        0
                    },
                    stream_id,
                    &body[..n],
                    &mut out,
                );
                self.send_window -= n as i32;
                *w -= n as i32;
            }
            if n == body.len() {
                // stream finalized: entry removed (cf. stream destroy)
                self.send_windows.remove(&stream_id);
            } else {
                self.pending_data.push((stream_id, body[n..].to_vec()));
            }
            // Push the rest of the window headroom immediately: the
            // sender may emit DATA up to the current windows without
            // waiting for a WINDOW_UPDATE (RFC 7540 §6.9 — the credit
            // is already granted). Holding the remainder until the next
            // client frame deadlocks the transfer: the client is
            // entitled to wait for data within its granted window and
            // may never send the replenishment (demo observation: the
            // second request on a reused h2 connection stalled after
            // the first 16384-octet chunk until the client timed out).
            // cf. ngx_http_v2_send_chain: the send loop runs while
            // window credit and body data remain.
            self.flush_pending(&mut out);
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
        // empty SETTINGS
        write_frame(FrameType::Settings, 0, 0, &[], &mut v);
        v
    }

    /// Test request-block construction: new-name-form literal
    /// (0x00 + name + value as raw bytes).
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
        // fewer than 24 bytes → wait
        assert!(!c.consume_preface(b"PRI * HT").unwrap());
        // wrong preamble
        assert!(c.consume_preface(b"GET / HTTP/1.1\r\nHost: x\r").is_err());
        // correct
        assert!(c.consume_preface(PREFACE).unwrap());
        assert!(c.preface_seen());
    }

    /// Client-header-timeout GOAWAY: type GOAWAY, stream 0, error
    /// code PROTOCOL_ERROR (cf. the ngx_http_v2_read_handler timedout
    /// path finalizing the connection); a second call produces
    /// nothing (the closed state suppresses duplicate GOAWAY).
    #[test]
    fn timeout_goaway_frames_protocol_error() {
        let mut c = H2Conn::new();
        let frames = c.timeout_goaway_frames();
        assert_eq!(frames.len(), 9 + 8);
        // frame header: length (3 bytes) = 8, type = 0x07 (GOAWAY)
        assert_eq!(&frames[0..3], &[0, 0, 8]);
        assert_eq!(frames[3], 0x07);
        // flags + stream id (offsets 4..9), then the payload at 9..17:
        // last_stream_id 0 + error code 1 (PROTOCOL_ERROR)
        assert_eq!(&frames[4..9], &[0, 0, 0, 0, 0]);
        assert_eq!(&frames[9..13], &[0, 0, 0, 0]);
        assert_eq!(&frames[13..17], &[0, 0, 0, 1]);
        assert!(c.timeout_goaway_frames().is_empty());
    }

    /// Relay window plumbing (the http_server mirror accounting): the
    /// accessors, the lazy stream-entry creation and the spent
    /// absorption (the stream task decrements the shared mirror only —
    /// the truth takes the consumption at the next conn-task feed)
    #[test]
    fn relay_window_accounting() {
        let mut c = H2Conn::new();
        assert_eq!(c.send_window_value(), DEFAULT_WINDOW);
        assert_eq!(c.initial_window_value(), DEFAULT_WINDOW);
        assert_eq!(c.stream_window_value(1), None);
        c.ensure_stream_window(1);
        assert_eq!(c.stream_window_value(1), Some(DEFAULT_WINDOW));
        // idempotent (an existing entry is kept)
        c.absorb_relay_spent(1, 0, 100);
        c.ensure_stream_window(1);
        assert_eq!(c.stream_window_value(1), Some(DEFAULT_WINDOW - 100));
        // connection-level absorption
        c.absorb_relay_spent(1, 1000, 200);
        assert_eq!(c.send_window_value(), DEFAULT_WINDOW - 1000);
        assert_eq!(c.stream_window_value(1), Some(DEFAULT_WINDOW - 300));
        // unknown stream: conn-level still applies, stream-level skipped
        c.absorb_relay_spent(7, 5, 50);
        assert_eq!(c.send_window_value(), DEFAULT_WINDOW - 1005);
        assert_eq!(c.stream_window_value(7), None);
        // clamping: the window never overflows i32
        c.absorb_relay_spent(1, i32::MAX, 0);
        assert_eq!(
            c.send_window_value(),
            (DEFAULT_WINDOW as i64 - 1005 - i32::MAX as i64) as i32
        );
    }

    /// A stream-level WINDOW_UPDATE arriving in the same batch as the
    /// opening HEADERS must land in the stream entry: the entry exists
    /// from the open onward (not from the server-side dispatch), so the
    /// delta is applied instead of dropped as an unknown stream — a
    /// client that replenishes its receive window at stream setup (before
    /// any response data flows) relies on this. A truly unknown stream
    /// is still discarded (RFC §6.9).
    #[test]
    fn early_stream_window_update_lands_at_open() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = client_preface_and_settings();
        let _ = data.drain(..PREFACE.len());
        data.extend_from_slice(&request_frames(1, b"GET", b"/big", None));
        let mut wu = Vec::new();
        wu.extend_from_slice(&100_000u32.to_be_bytes());
        write_frame(FrameType::WindowUpdate, 0, 1, &wu, &mut data);
        let _events = c.feed(&data, &mut out);
        assert_eq!(c.stream_window_value(1), Some(DEFAULT_WINDOW + 100_000));
        // unknown stream: the update is dropped, no entry created
        let mut wu2 = Vec::new();
        wu2.extend_from_slice(&500u32.to_be_bytes());
        let mut data2 = Vec::new();
        write_frame(FrameType::WindowUpdate, 0, 7, &wu2, &mut data2);
        let _ = c.feed(&data2, &mut out);
        assert_eq!(c.stream_window_value(7), None);
    }

    #[test]
    fn settings_ack_and_ping_echo() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        write_frame(FrameType::Settings, 0, 0, &[], &mut data);
        // PING payload 8 bytes
        let mut ping = Vec::new();
        ping.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        write_frame(FrameType::Ping, 0, 0, &ping, &mut data);
        let events = c.feed(&data, &mut out);
        assert!(events.is_empty());
        // output: our SETTINGS + SETTINGS ACK + PING ACK (echo reversed)
        // (RFC 7540 §6.5: the server's first frame must be SETTINGS — feed produces it first)
        assert!(out.len() > 9);
        // first frame: our SETTINGS (flags = 0)
        let f1 = super::super::frame::parse_frame(&out).unwrap().unwrap();
        assert_eq!(f1.kind, FrameType::Settings);
        assert_eq!(f1.flags, 0);
        // second frame: SETTINGS ACK
        let off = super::super::frame::FRAME_HEADER_LEN + f1.payload.len();
        let f2 = super::super::frame::parse_frame(&out[off..])
            .unwrap()
            .unwrap();
        assert_eq!(f2.kind, FrameType::Settings);
        assert_eq!(f2.flags & flags::ACK, flags::ACK);
        // third frame: PING ACK (payload echo reversed)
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
        // the preface is stripped by the caller (cf. the integration path) — only frames are fed here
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
        // SETTINGS ACK produced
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
        // consumption replenish WINDOW_UPDATE (frame header length=4/type=8/stream=0)
        let has_wu = out
            .windows(9)
            .any(|w| w[2] == 4 && w[3] == 8 && w[4] == 0 && w[5..9] == [0, 0, 0, 0]);
        assert!(has_wu, "期待 WINDOW_UPDATE 帧: {:?}", out);
    }

    #[test]
    fn fragmented_headers_and_data() {
        // HEADERS (no END_HEADERS) + CONTINUATION + DATA fragments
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
        // headers complete but no END_STREAM/DATA → not complete (waiting)
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"GET"), (b":path", b"/y")];
        let block = hpack_encode(&hdrs);
        let mut data = Vec::new();
        write_frame(FrameType::Headers, flags::END_HEADERS, 7, &block, &mut data);
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let events = c.feed(&data, &mut out);
        assert!(events.is_empty());
        // subsequent END_STREAM DATA → complete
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
        // GOAWAY produced
        assert!(out.len() >= 9 + 8);

        // DATA before END_HEADERS
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        write_frame(FrameType::Headers, 0, 1, b"\x82", &mut data); // headers incomplete
        write_frame(FrameType::Data, flags::END_STREAM, 1, b"x", &mut data);
        let events = c.feed(&data, &mut out);
        assert!(events
            .iter()
            .any(|e| matches!(e, H2Event::ProtocolError(_))));
        // connection-level: the connection terminates (GOAWAY + close)
        assert!(c.is_closed());
        assert!(out.len() >= 9 + 8);
    }

    /// HEADERS with the PRIORITY flag: the 5-octet inline priority
    /// field is parsed and folded into the priority table before the
    /// header block reaches HPACK (cf. the Chrome/Blink inline
    /// priority; RFC 7540 §4.3 / ngx_http_v2_state_headers — without
    /// the fold the dependency octets decode into HPACK as garbage
    /// and the request dies).
    #[test]
    fn headers_inline_priority_flag_completes() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = client_preface_and_settings();
        let _ = data.drain(..PREFACE.len());
        let hdrs: Vec<(&[u8], &[u8])> = vec![
            (b":method", b"GET"),
            (b":path", b"/prio"),
            (b":scheme", b"http"),
            (b":authority", b"example.com"),
        ];
        let block = hpack_encode(&hdrs);
        let mut payload = vec![0x00, 0x00, 0x00, 0x00, 201]; // dep 0 (root), weight 201
        payload.extend_from_slice(&block);
        write_frame(
            FrameType::Headers,
            flags::END_STREAM | flags::END_HEADERS | flags::PRIORITY,
            1,
            &payload,
            &mut data,
        );
        let events = c.feed(&data, &mut out);
        assert_eq!(events.len(), 1);
        match &events[0] {
            H2Event::RequestComplete {
                stream_id,
                method,
                path,
                ..
            } => {
                assert_eq!(*stream_id, 1);
                assert_eq!(*method, Method::Get);
                assert_eq!(path, b"/prio");
            }
            other => panic!("unexpected event: {:?}", other),
        }
    }

    /// PADDING + PRIORITY on one HEADERS (the RFC 7540 §6.3 layout
    /// [pad_len][priority][fragment][padding]): the frame parser
    /// strips the padding, the connection layer folds the priority —
    /// the header block must survive both strips intact.
    #[test]
    fn headers_priority_with_padding_folded() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"GET"), (b":path", b"/pad")];
        let block = hpack_encode(&hdrs);
        let mut payload = vec![3u8]; // pad length
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 16]); // dep 0 (root), wire weight 16
        payload.extend_from_slice(&block);
        payload.extend_from_slice(&[0, 0, 0]); // padding ×3
        let mut data = Vec::new();
        write_frame(
            FrameType::Headers,
            flags::PADDING | flags::PRIORITY | flags::END_STREAM | flags::END_HEADERS,
            1,
            &payload,
            &mut data,
        );
        let events = c.feed(&data, &mut out);
        assert_eq!(events.len(), 1, "{:?}", events);
        match &events[0] {
            H2Event::RequestComplete { method, path, .. } => {
                assert_eq!(*method, Method::Get);
                assert_eq!(path, b"/pad");
            }
            other => panic!("{:?}", other),
        }
        let p = c.stream_priority(1).expect("内联优先级应入表");
        assert_eq!(p.dependency, 0);
        assert_eq!(p.weight, 17, "wire 权重 16 + 1");
    }

    /// A frame split across feed calls (read boundary) reassembles
    /// from the retained leftover instead of desynchronizing the
    /// connection (cf. the incremental frame state machine of
    /// ngx_http_v2; a dropped partial frame once turned the next read
    /// into garbage frames → GOAWAY).
    #[test]
    fn frame_split_across_feeds_reassembles() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = client_preface_and_settings();
        let _ = data.drain(..PREFACE.len());
        data.extend_from_slice(&request_frames(1, b"GET", b"/split", None));
        // cut inside the HEADERS frame header (SETTINGS is 9 bytes; +4
        // bytes of the next frame header)
        let cut = 9 + 4;
        let ev1 = c.feed(&data[..cut], &mut out);
        assert!(ev1.is_empty(), "帧未完成前不应有请求事件");
        // cut again inside the remainder (three-way split)
        let rest = &data[cut..];
        let ev2 = c.feed(&rest[..6], &mut out);
        assert!(ev2.is_empty());
        let ev3 = c.feed(&rest[6..], &mut out);
        assert_eq!(ev3.len(), 1);
        match &ev3[0] {
            H2Event::RequestComplete { method, path, .. } => {
                assert_eq!(*method, Method::Get);
                assert_eq!(path, b"/split");
            }
            other => panic!("{:?}", other),
        }
    }

    /// HPACK decode failure is connection-level: GOAWAY on the wire +
    /// connection closed — a bare event without termination leaves the
    /// client waiting for a response that never arrives (browser
    /// spinner; regression observed live when an inline priority field
    /// leaked into the header block).
    #[test]
    fn hpack_decode_error_sends_goaway_and_closes() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        // garbage block: indexed reference 127 with an empty dynamic
        // table → InvalidIndex
        write_frame(
            FrameType::Headers,
            flags::END_STREAM | flags::END_HEADERS,
            1,
            &[0xFF],
            &mut data,
        );
        let events = c.feed(&data, &mut out);
        assert!(events
            .iter()
            .any(|e| matches!(e, H2Event::ProtocolError(_))));
        assert!(c.is_closed());
        // GOAWAY frame on the wire (walk frames: our SETTINGS first)
        let mut off = 0;
        let mut saw_goaway = false;
        while off + 9 <= out.len() {
            let ln = ((out[off] as usize) << 16)
                | ((out[off + 1] as usize) << 8)
                | out[off + 2] as usize;
            if out[off + 3] == FrameType::GoAway as u8 {
                saw_goaway = true;
            }
            off += 9 + ln;
        }
        assert!(saw_goaway, "输出中应有 GOAWAY 帧");
    }

    #[test]
    fn response_frames_shape() {
        let mut c = H2Conn::new();
        let out = c.response_frames(
            1,
            200,
            &[
                ("Content-Type".into(), "text/plain".into()),
                ("Connection".into(), "close".into()), // stripped
            ],
            b"hello",
        );
        // two frames: HEADERS(END_HEADERS) + DATA(END_STREAM)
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

    /// Send-side flow control (mirrors the ngx_http_v2_send_chain
    /// window check): an over-window body is chunked by MAX_FRAME /
    /// window; response_frames pushes the whole window headroom out
    /// immediately (the credit is already granted — RFC 7540 §6.9), the
    /// remainder is resumed on WINDOW_UPDATE, and END_STREAM rides the
    /// last chunk.
    #[test]
    fn send_window_splits_large_body() {
        let mut c = H2Conn::new();
        let body = vec![b'x'; 70_000];
        let out = c.response_frames(1, 200, &[], &body);
        // HEADERS + DATA frames filling the window: 65535 = 16384×3 + 16383,
        // the last chunk without END_STREAM (remainder pending)
        let f = super::super::frame::parse_frame(&out).unwrap().unwrap();
        assert_eq!(f.kind, FrameType::Headers);
        let hl = ((out[0] as usize) << 16) | ((out[1] as usize) << 8) | out[2] as usize;
        let mut rest = &out[super::super::frame::FRAME_HEADER_LEN + hl..];
        let mut sent = 0usize;
        let mut last: Option<super::super::frame::Frame> = None;
        while let Ok(Some(fr)) = super::super::frame::parse_frame(rest) {
            assert_eq!(fr.kind, FrameType::Data);
            sent += fr.payload.len();
            last = Some(fr);
            let l = ((rest[0] as usize) << 16) | ((rest[1] as usize) << 8) | rest[2] as usize;
            rest = &rest[super::super::frame::FRAME_HEADER_LEN + l..];
        }
        assert_eq!(sent, 65_535, "窗口余量应一次推满");
        assert!(!last.unwrap().has_end_stream());
        assert!(
            c.pending_data.len() == 1 && c.pending_data[0].1.len() == 70_000 - 65_535,
            "仅余量挂起: {:?}",
            c.pending_data
                .iter()
                .map(|(_, d)| d.len())
                .collect::<Vec<_>>()
        );

        // dual-window replenish (connection + stream level — cf. the RFC §6.9 two-layer windows needing
        // separate replenishment) → resume until fully sent (last chunk END_STREAM)
        let mut data = Vec::new();
        let mut wu = Vec::new();
        wu.extend_from_slice(&16_384u32.to_be_bytes());
        write_frame(FrameType::WindowUpdate, 0, 0, &wu, &mut data);
        let mut wu = Vec::new();
        wu.extend_from_slice(&53_616u32.to_be_bytes());
        write_frame(FrameType::WindowUpdate, 0, 1, &wu, &mut data);
        let mut out2 = Vec::new();
        c.settings_sent = true; // skip the feed's first-frame SETTINGS (focus on DATA resume)
        c.feed(&data, &mut out2);
        let mut total = 65_535usize; // response_frames already pushed the full headroom
        let mut last_end = false;
        let mut buf = &out2[..];
        while let Ok(Some(fr)) = super::super::frame::parse_frame(buf) {
            assert_eq!(fr.kind, FrameType::Data);
            total += fr.payload.len();
            if fr.has_end_stream() {
                last_end = true;
            }
            let l = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
            buf = &buf[super::super::frame::FRAME_HEADER_LEN + l..];
        }
        assert_eq!(total, 70_000, "总 DATA 字节数");
        assert!(last_end, "末块应带 END_STREAM");
        assert!(c.pending_data.is_empty());
        assert!(c.send_windows.is_empty(), "流定稿应移除流窗表项");
    }

    // Regression (demo browser observation): on a reused h2 connection a
    // large second response stalled after the first 16384-octet chunk —
    // the server held the remainder pending a client WINDOW_UPDATE that
    // never came (the client is entitled to wait: the granted window
    // still allowed the server to send). The headroom must be pushed
    // immediately (RFC 7540 §6.9 credit semantics).
    #[test]
    fn reused_conn_large_response_pushes_headroom() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        c.settings_sent = true;
        // request 1: small response completes (consumes 5 window octets)
        let out1 = c.response_frames(1, 200, &[], b"small");
        assert!(!out1.is_empty());
        // request 2: 70000-byte body — immediate push = the remaining
        // window (65535 − 5 = 65530); the remainder waits for replenish
        let body = vec![b'y'; 70_000];
        let out2 = c.response_frames(3, 200, &[], &body);
        let hl = ((out2[0] as usize) << 16) | ((out2[1] as usize) << 8) | out2[2] as usize;
        let mut buf = &out2[super::super::frame::FRAME_HEADER_LEN + hl..];
        let mut sent = 0usize;
        while let Ok(Some(fr)) = super::super::frame::parse_frame(buf) {
            assert_eq!(fr.kind, FrameType::Data);
            sent += fr.payload.len();
            let l = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
            buf = &buf[super::super::frame::FRAME_HEADER_LEN + l..];
        }
        assert_eq!(sent, 65_530, "复用连接上的余量窗口也应一次推满");
        assert_eq!(
            c.pending_data.iter().map(|(_, d)| d.len()).sum::<usize>(),
            70_000 - 65_530
        );
        // replenish → the remainder completes with END_STREAM
        let inc = (70_000u32 - 65_530).to_be_bytes();
        let mut data = Vec::new();
        let mut wu = Vec::new();
        wu.extend_from_slice(&inc);
        write_frame(FrameType::WindowUpdate, 0, 0, &wu, &mut data);
        let mut wu = Vec::new();
        wu.extend_from_slice(&inc);
        write_frame(FrameType::WindowUpdate, 0, 3, &wu, &mut data);
        let mut out3 = Vec::new();
        c.feed(&data, &mut out3);
        let mut total = sent;
        let mut last_end = false;
        let mut buf = &out3[..];
        while let Ok(Some(fr)) = super::super::frame::parse_frame(buf) {
            assert_eq!(fr.kind, FrameType::Data);
            total += fr.payload.len();
            if fr.has_end_stream() {
                last_end = true;
            }
            let l = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
            buf = &buf[super::super::frame::FRAME_HEADER_LEN + l..];
        }
        assert_eq!(total, 70_000, "总 DATA 字节数");
        assert!(last_end, "末块应带 END_STREAM");
        assert!(c.pending_data.is_empty());
    }

    /// Receive-side window enforcement (mirrors the ngx_http_v2 recv
    /// window: peer overrun → CONNECTION_FLOW_CONTROL_ERROR + GOAWAY).
    #[test]
    fn recv_window_enforcement() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        // headers (before END_STREAM) + over-window DATA: 70000 > 65535
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"POST"), (b":path", b"/up")];
        let block = hpack_encode(&hdrs);
        write_frame(FrameType::Headers, flags::END_HEADERS, 1, &block, &mut data);
        let mut sent = 0usize;
        while sent < 70_000 {
            let n = 16_384.min(70_000 - sent);
            write_frame(FrameType::Data, 0, 1, &vec![b'y'; n], &mut data);
            sent += n;
        }
        let events = c.feed(&data, &mut out);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, H2Event::ProtocolError(_))),
            "超窗应报错: {:?}",
            events
        );
        assert!(c.is_closed(), "超窗后连接应关闭");
    }

    /// Stream-level receive-window replenish: consumed request DATA is
    /// acked with a per-stream WINDOW_UPDATE at batch end (alongside
    /// the connection-level one), so the peer may keep sending beyond
    /// the initial window during large uploads (mirrors the
    /// ngx_http_v2 request-body window update path; without it a peer
    /// stalls after 65535 bytes per stream). The local window is
    /// raised in step — a follow-up DATA chunk stays in-window.
    #[test]
    fn stream_recv_window_replenish() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"POST"), (b":path", b"/up")];
        let block = hpack_encode(&hdrs);
        let mut data = Vec::new();
        write_frame(FrameType::Headers, flags::END_HEADERS, 1, &block, &mut data);
        // 3 x 16KiB = 49152 — within the default 65535 windows
        for _ in 0..3 {
            write_frame(FrameType::Data, 0, 1, &vec![b'y'; 16_384], &mut data);
        }
        let events = c.feed(&data, &mut out);
        assert!(events.is_empty(), "窗内应无错误: {:?}", events);
        // expect both-level replenish WUs: sid=0 (connection) and
        // sid=1 (stream), each carrying 49152
        let mut wu0 = None;
        let mut wu1 = None;
        let mut buf = &out[..];
        while let Ok(Some(fr)) = super::super::frame::parse_frame(buf) {
            if fr.kind == FrameType::WindowUpdate && fr.payload.len() == 4 {
                let inc = u32::from_be_bytes([
                    fr.payload[0],
                    fr.payload[1],
                    fr.payload[2],
                    fr.payload[3],
                ]);
                if fr.stream_id == 0 {
                    wu0 = Some(inc);
                } else if fr.stream_id == 1 {
                    wu1 = Some(inc);
                }
            }
            let l = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
            buf = &buf[super::super::frame::FRAME_HEADER_LEN + l..];
        }
        assert_eq!(wu0, Some(49_152), "连接级补给");
        assert_eq!(wu1, Some(49_152), "流级补给");
        // local windows raised in step: a follow-up 16KiB DATA stays in-window
        let mut data2 = Vec::new();
        write_frame(FrameType::Data, 0, 1, &vec![b'y'; 16_384], &mut data2);
        let events2 = c.feed(&data2, &mut out);
        assert!(events2.is_empty(), "补给后应无错误: {:?}", events2);
    }

    /// Stream-level window: INITIAL_WINDOW_SIZE takes effect (initial
    /// stream window) + over-stream-window DATA held pending until a
    /// stream-level WINDOW_UPDATE resumes it (mirrors the ngx_http_v2
    /// stream window path).
    #[test]
    fn stream_window_limits_and_update() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        // SETTINGS: INITIAL_WINDOW_SIZE = 100 (stream-level initial)
        let mut payload = Vec::new();
        payload.extend_from_slice(&4u16.to_be_bytes());
        payload.extend_from_slice(&100u32.to_be_bytes());
        write_frame(FrameType::Settings, 0, 0, &payload, &mut data);
        c.feed(&data, &mut out);
        assert_eq!(c.initial_window, 100);

        // response body 200 > stream window 100 → first chunk 100 bytes, headroom pending
        let body = vec![b'q'; 200];
        let out = c.response_frames(1, 200, &[], &body);
        let mut f = super::super::frame::parse_frame(&out).unwrap().unwrap();
        assert_eq!(f.kind, FrameType::Headers);
        let hl = ((out[0] as usize) << 16) | ((out[1] as usize) << 8) | out[2] as usize;
        let rest = &out[super::super::frame::FRAME_HEADER_LEN + hl..];
        f = super::super::frame::parse_frame(rest).unwrap().unwrap();
        assert_eq!(f.kind, FrameType::Data);
        assert_eq!(f.payload.len(), 100, "首块应受流窗约束");
        assert!(!f.has_end_stream());
        assert_eq!(c.pending_data.len(), 1);

        // stream-level WINDOW_UPDATE(100) → resume until fully sent (last chunk END_STREAM)
        let mut wu = Vec::new();
        wu.extend_from_slice(&100u32.to_be_bytes());
        let mut data2 = Vec::new();
        write_frame(FrameType::WindowUpdate, 0, 1, &wu, &mut data2);
        let mut out2 = Vec::new();
        c.settings_sent = true;
        c.feed(&data2, &mut out2);
        let mut total = 100usize;
        let mut last_end = false;
        let mut buf = &out2[..];
        while let Ok(Some(fr)) = super::super::frame::parse_frame(buf) {
            assert_eq!(fr.kind, FrameType::Data);
            total += fr.payload.len();
            if fr.has_end_stream() {
                last_end = true;
            }
            let l = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
            buf = &buf[super::super::frame::FRAME_HEADER_LEN + l..];
        }
        assert_eq!(total, 200, "总 DATA 字节数");
        assert!(last_end, "末块应带 END_STREAM");
        assert!(c.pending_data.is_empty());
        assert!(c.send_windows.is_empty(), "流定稿应移除流窗表项");
    }

    /// Stream-level window enforcement: DATA over the stream window
    /// (connection window still sufficient) → RST_STREAM
    /// (FLOW_CONTROL_ERROR=3), connection continues (mirrors the
    /// ngx_http_v2 stream error path — RFC §6.9.1/§7).
    #[test]
    fn stream_flow_control_error_rst() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        // SETTINGS: INITIAL_WINDOW_SIZE = 50
        let mut payload = Vec::new();
        payload.extend_from_slice(&4u16.to_be_bytes());
        payload.extend_from_slice(&50u32.to_be_bytes());
        write_frame(FrameType::Settings, 0, 0, &payload, &mut data);
        c.feed(&data, &mut out);

        // HEADERS(END_HEADERS) + DATA 60 > stream window 50 (connection window 65535 sufficient)
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"POST"), (b":path", b"/up")];
        let block = hpack_encode(&hdrs);
        let mut data2 = Vec::new();
        write_frame(
            FrameType::Headers,
            flags::END_HEADERS,
            5,
            &block,
            &mut data2,
        );
        write_frame(
            FrameType::Data,
            flags::END_STREAM,
            5,
            &[b'y'; 60],
            &mut data2,
        );
        let mut out2 = Vec::new();
        let events = c.feed(&data2, &mut out2);
        assert!(
            events.contains(&H2Event::StreamReset(5)),
            "超流窗应流重置: {:?}",
            events
        );
        // RST_STREAM(code=3) frame in the output
        let mut found_rst = false;
        let mut buf = &out2[..];
        while let Ok(Some(fr)) = super::super::frame::parse_frame(buf) {
            if fr.kind == FrameType::RstStream && fr.stream_id == 5 {
                assert_eq!(
                    u32::from_be_bytes([
                        fr.payload[0],
                        fr.payload[1],
                        fr.payload[2],
                        fr.payload[3]
                    ]),
                    3,
                    "RST 错误码应为 FLOW_CONTROL_ERROR"
                );
                found_rst = true;
            }
            let l = ((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize;
            buf = &buf[super::super::frame::FRAME_HEADER_LEN + l..];
        }
        assert!(found_rst, "应有 RST_STREAM 帧");
        assert!(!c.is_closed(), "流错误不应关闭连接");
    }

    /// PRIORITY frame parsing (mirrors the ngx_http_v2_state_priority
    /// byte layout: dependency bit31 = exclusive; weight =
    /// payload[4] + 1) + validation error paths.
    #[test]
    fn priority_limit_dos_throttle() {
        // cf. ngx_http_v2 priority_limit: initial 128 (max(concurrent,
        // 100)); decremented per PRIORITY frame; exhausted → GOAWAY
        // ENHANCE_YOUR_CALM (0x0b)
        let mut c = H2Conn::new();
        assert!(c.consume_preface(PREFACE).unwrap());
        let mut out = Vec::new();
        let mut sid = 3u32;
        let mut exhausted_at = 0u32;
        for i in 1..=PRIORITY_BUDGET_INIT as u32 {
            let mut d = Vec::new();
            write_frame(FrameType::Priority, 0, sid, &[0u8; 5], &mut d);
            c.feed(&d, &mut out);
            if c.is_closed() {
                exhausted_at = i;
                break;
            }
            sid = sid.wrapping_add(2);
        }
        assert_eq!(exhausted_at, PRIORITY_BUDGET_INIT as u32, "耗尽时机异常");
        // parse the GOAWAY (type 7) error code in the output
        let mut p: &[u8] = &out;
        let mut goaway_code = None;
        while p.len() >= 9 {
            let len = ((p[0] as usize) << 16) | ((p[1] as usize) << 8) | p[2] as usize;
            let ty = p[3];
            if p.len() < 9 + len {
                break;
            }
            if ty == 7 && len >= 8 {
                goaway_code = Some(u32::from_be_bytes([p[13], p[14], p[15], p[16]]));
            }
            p = &p[9 + len..];
        }
        assert_eq!(goaway_code, Some(0x0b), "GOAWAY 错误码非 ENHANCE_YOUR_CALM");

        // stream-creation replenish (cf. line 3099 += concurrent_streams): after opening a stream
        // the budget recovers, able to take 128 more frames
        let mut c2 = H2Conn::new();
        assert!(c2.consume_preface(PREFACE).unwrap());
        // consume 127 frames (1 left)
        let mut sid = 3u32;
        for _ in 0..(PRIORITY_BUDGET_INIT as u32 - 1) {
            let mut d = Vec::new();
            write_frame(FrameType::Priority, 0, sid, &[0u8; 5], &mut d);
            c2.feed(&d, &mut Vec::new());
            sid = sid.wrapping_add(2);
        }
        assert!(!c2.is_closed());
        // open one stream (HEADERS END_STREAM) → replenish 128
        let mut d = Vec::new();
        // minimal HEADERS: HPACK literal :status 200 — use the existing test
        // helpers? Direct construction is limited — an empty payload would be an HPACK error.
        // Build with a full header frame of :method/:path/:scheme/:status/:authority:
        {
            // client request header block (the encoding side is encoder-only — hand-written literal encoding:
            // :method GET / :path / / :scheme http / :authority t /
            // :status 200 is not required — on_headers only needs a decodable block; the simplest
            // empty block the decoder can swallow: 0-length payload)
            write_frame(
                FrameType::Headers,
                crate::h2::frame::flags::END_STREAM,
                1,
                &[],
                &mut d,
            );
        }
        c2.feed(&d, &mut Vec::new());
        assert!(!c2.is_closed(), "开流误判关闭");
        // the replenish is **additive** (cf. line 3099 +=): 1 left + 128 = 129,
        // the 129th frame exhausts it
        let mut closed_at = 0u32;
        for i in 1..=(PRIORITY_BUDGET_INIT as u32 + 1) {
            let mut d = Vec::new();
            write_frame(
                FrameType::Priority,
                0,
                sid.wrapping_add(i * 2),
                &[0u8; 5],
                &mut d,
            );
            c2.feed(&d, &mut Vec::new());
            if c2.is_closed() {
                closed_at = i;
                break;
            }
        }
        assert_eq!(
            closed_at,
            (PRIORITY_BUDGET_INIT as u32 + 1),
            "回补后耗尽时机异常"
        );
    }

    #[test]
    fn priority_frame_parsing() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        // dep = 3; weight byte = 7 → 8 (RFC 7540 §5.3: 5-octet payload)
        let mut payload = Vec::new();
        payload.extend_from_slice(&3u32.to_be_bytes());
        payload.push(7);
        write_frame(FrameType::Priority, 0, 5, &payload, &mut data);
        let events = c.feed(&data, &mut out);
        assert!(events.is_empty(), "{:?}", events);
        let p = c.stream_priority(5).expect("优先级记录");
        assert_eq!(p.dependency, 3);
        assert_eq!(p.weight, 8);
        assert!(!p.exclusive);

        // exclusive: dependency bit 31
        let mut data2 = Vec::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(&0x8000_0003u32.to_be_bytes());
        payload.push(0);
        write_frame(FrameType::Priority, 0, 6, &payload, &mut data2);
        let mut out2 = Vec::new();
        c.feed(&data2, &mut out2);
        let p = c.stream_priority(6).expect("优先级记录");
        assert_eq!(p.dependency, 3);
        assert!(p.exclusive);
        assert_eq!(p.weight, 1);

        // error paths: sid == 0 / self-dependency / length ≠ 5 → protocol error + GOAWAY
        for bad in [
            // sid 0
            {
                let mut d = Vec::new();
                write_frame(FrameType::Priority, 0, 0, &payload, &mut d);
                d
            },
            // self-dependency (sid 7 dep 7)
            {
                let mut d = Vec::new();
                let mut pl = Vec::new();
                pl.extend_from_slice(&7u32.to_be_bytes());
                pl.push(0);
                write_frame(FrameType::Priority, 0, 7, &pl, &mut d);
                d
            },
            // length ≠ 5 (4 octets)
            {
                let mut d = Vec::new();
                write_frame(FrameType::Priority, 0, 8, &[0u8; 4], &mut d);
                d
            },
        ] {
            let mut c2 = H2Conn::new();
            c2.preface_seen = true;
            let mut o = Vec::new();
            let ev = c2.feed(&bad, &mut o);
            assert!(
                ev.iter().any(|e| matches!(e, H2Event::ProtocolError(_))),
                "应报协议错误: {:?}",
                ev
            );
            assert!(c2.is_closed());
        }
    }

    // RFC 7540 §4.3: a HEADERS frame with the PRIORITY flag (0x20)
    // carries the 5-octet stream-dependency field (E + 31-bit
    // dependency + 8-bit weight) before the HPACK block — browsers set
    // it on navigations. Without the strip the dependency octets
    // corrupt the HPACK block start (demo observation: Edge navigation
    // → "hpack decode error" → the request never completes). The
    // fields must also fold into the priority table (cf.
    // ngx_http_v2_state_headers: `priority || parent == NULL →
    // set_dependency`).
    #[test]
    fn headers_priority_flag_stripped_and_folded() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"GET"), (b":path", b"/p")];
        let block = hpack_encode(&hdrs);
        let mut payload = Vec::new();
        payload.extend_from_slice(&0x8000_0000u32.to_be_bytes()); // E=1, dep=0 (root)
        payload.push(200); // weight = 201
        payload.extend_from_slice(&block);
        let mut data = Vec::new();
        write_frame(
            FrameType::Headers,
            flags::END_STREAM | flags::END_HEADERS | flags::PRIORITY,
            1,
            &payload,
            &mut data,
        );
        let events = c.feed(&data, &mut out);
        assert_eq!(events.len(), 1, "{:?}", events);
        match &events[0] {
            H2Event::RequestComplete { method, path, .. } => {
                assert_eq!(*method, Method::Get);
                assert_eq!(path, b"/p");
            }
            other => panic!("{:?}", other),
        }
        let p = c.stream_priority(1).expect("内联优先级应入表");
        assert_eq!(p.dependency, 0);
        assert!(p.exclusive);
        assert_eq!(p.weight, 201);
        assert_eq!(p.rank, 1, "根之子 rank = 1");
    }

    // P-flagged HEADERS shorter than the 5-octet dependency field +
    // one block octet → SIZE_ERROR connection close (cf. nginx
    // "HEADERS frame with incorrect length" / "empty header block").
    #[test]
    fn headers_priority_flag_size_error() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut data = Vec::new();
        write_frame(
            FrameType::Headers,
            flags::END_STREAM | flags::END_HEADERS | flags::PRIORITY,
            1,
            &[0, 0, 0],
            &mut data,
        );
        let mut out = Vec::new();
        let events = c.feed(&data, &mut out);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, H2Event::ProtocolError(_))),
            "应报协议错误: {:?}",
            events
        );
        assert!(c.is_closed());
    }

    /// Priority-tree rank/rel_weight computation (mirrors the
    /// ngx_http_v2_set_dependency formula: child of root rel =
    /// (1/256)*weight; deeper = parent.rel/256 * weight; rank +1 per
    /// level) + cycle guard.
    #[test]
    fn priority_tree_rank_rel_weight() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        // A(1, dep 0, w 256) → B(3, dep 1, w 256) → C(5, dep 3, w 16)
        for (sid, dep, wbyte) in [(1u32, 0u32, 255u8), (3, 1, 255), (5, 3, 15)] {
            let mut payload = Vec::new();
            payload.extend_from_slice(&dep.to_be_bytes());
            payload.push(wbyte); // weight = wbyte + 1
            write_frame(FrameType::Priority, 0, sid, &payload, &mut data);
        }
        c.feed(&data, &mut out);

        let a = c.stream_priority(1).expect("A");
        assert_eq!(a.rank, 1, "根之子 rank = 1");
        assert!((a.rel_weight - 1.0).abs() < 1e-9, "rel_A = 256/256 = 1.0");

        let b = c.stream_priority(3).expect("B");
        assert_eq!(b.rank, 2);
        assert!((b.rel_weight - 1.0).abs() < 1e-9, "rel_B = (1.0/256)*256");

        let cc = c.stream_priority(5).expect("C");
        assert_eq!(cc.rank, 3);
        assert!(
            (cc.rel_weight - 16.0 / 256.0).abs() < 1e-9,
            "rel_C = (1.0/256)*16"
        );

        // cycle guard: 7 ↔ 9 depend on each other → the chain truncates at the cycle (no infinite loop)
        let mut data2 = Vec::new();
        for (sid, dep) in [(7u32, 9u32), (9, 7)] {
            let mut payload = Vec::new();
            payload.extend_from_slice(&dep.to_be_bytes());
            payload.push(0); // weight byte (value irrelevant here)
            write_frame(FrameType::Priority, 0, sid, &payload, &mut data2);
        }
        let mut out2 = Vec::new();
        c.feed(&data2, &mut out2);
        let p = c.stream_priority(7).expect("7");
        assert_eq!(p.rank, 2, "环链截断：[7, 9]");

        // a stream with no PRIORITY record → None (the caller uses Default: rank 1)
        assert!(c.stream_priority(999).is_none());
    }

    /// RST_STREAM drops the stream's pending DATA (mirrors the stream
    /// reset semantics).
    #[test]
    fn rst_drops_pending_data() {
        let mut c = H2Conn::new();
        // over-window body: response_frames pushes the headroom out
        // immediately, leaving the remainder pending (an in-window body
        // would be fully sent — nothing left for the RST to drop)
        let body = vec![b'z'; 70_000];
        let _ = c.response_frames(3, 200, &[], &body);
        assert_eq!(c.pending_data.len(), 1);
        let mut data = Vec::new();
        write_frame(FrameType::RstStream, 0, 3, &0u32.to_be_bytes(), &mut data);
        let mut out = Vec::new();
        c.feed(&data, &mut out);
        assert!(c.pending_data.is_empty(), "RST 后挂起 DATA 应清空");
    }

    #[test]
    fn rst_stream_closes_stream() {
        let mut c = H2Conn::new();
        c.preface_seen = true;
        let mut out = Vec::new();
        let mut data = Vec::new();
        // a stream with complete headers but no END_STREAM
        let hdrs: Vec<(&[u8], &[u8])> = vec![(b":method", b"GET"), (b":path", b"/z")];
        let block = hpack_encode(&hdrs);
        write_frame(FrameType::Headers, flags::END_HEADERS, 9, &block, &mut data);
        write_frame(FrameType::RstStream, 0, 9, &0u32.to_be_bytes(), &mut data);
        let events = c.feed(&data, &mut out);
        // RST → StreamReset event (the h2 proxy stream-abort signal source)
        assert_eq!(events, vec![H2Event::StreamReset(9)]);
        // DATA after RST ignored (no further events produced)
        let mut data2 = Vec::new();
        write_frame(FrameType::Data, flags::END_STREAM, 9, b"x", &mut data2);
        let events = c.feed(&data2, &mut out);
        assert!(events.is_empty());
    }
}
