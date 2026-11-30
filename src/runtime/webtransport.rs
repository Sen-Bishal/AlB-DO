use super::renderer::{RouteStreamChunk, RouteStreamChunkKind};
use crate::manifest::schema::Tier;
use crate::types::ComponentId;
use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::trace;

pub const WEBTRANSPORT_STREAM_COUNT: usize = 4;
pub const WT_STREAM_SLOT_CONTROL: u8 = 0;
pub const WT_STREAM_SLOT_SHELL: u8 = 1;
pub const WT_STREAM_SLOT_PATCHES: u8 = 2;
pub const WT_STREAM_SLOT_PREFETCH: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FramePayload {
    Text(String),
    Binary(Vec<u8>),
}

impl FramePayload {
    pub const fn len(&self) -> usize {
        match self {
            Self::Text(s) => s.len(),
            Self::Binary(b) => b.len(),
        }
    }

    pub const fn is_empty(&self) -> bool {
        match self {
            Self::Text(s) => s.is_empty(),
            Self::Binary(b) => b.is_empty(),
        }
    }
}

impl From<String> for FramePayload {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<&str> for FramePayload {
    fn from(s: &str) -> Self {
        Self::Text(s.to_string())
    }
}

impl From<Vec<u8>> for FramePayload {
    fn from(b: Vec<u8>) -> Self {
        Self::Binary(b)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRenderedChunk {
    pub lane: usize,
    pub component_id: Option<ComponentId>,
    pub payload: FramePayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebTransportFrame {
    pub stream_id: u8,
    pub sequence: u64,
    pub component_id: Option<ComponentId>,
    pub payload: FramePayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WTRenderMode {
    Control,
    Shell,
    Patch,
    Prefetch,
}

impl WTRenderMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Shell => "shell",
            Self::Patch => "patch",
            Self::Prefetch => "prefetch",
        }
    }
}

#[derive(Debug)]
pub struct WTComponentStream {
    pub component_id: ComponentId,
    pub stream_slot: u8,
    pub render_mode: WTRenderMode,
    pub sequence: AtomicU64,
}

impl WTComponentStream {
    pub const fn new(
        component_id: ComponentId,
        stream_slot: u8,
        render_mode: WTRenderMode,
    ) -> Self {
        Self {
            component_id,
            stream_slot,
            render_mode,
            sequence: AtomicU64::new(0),
        }
    }

    pub fn next_patch_sequence(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::AcqRel)
    }

    pub fn patch_sequence(&self) -> u64 {
        self.sequence.load(Ordering::Acquire)
    }
}

impl Clone for WTComponentStream {
    fn clone(&self) -> Self {
        Self {
            component_id: self.component_id,
            stream_slot: self.stream_slot,
            render_mode: self.render_mode,
            sequence: AtomicU64::new(self.patch_sequence()),
        }
    }
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum WebTransportError {
    #[error("invalid stream id: {stream_id}")]
    InvalidStreamId { stream_id: usize },
    #[error("sequence gap in stream {stream_id}: expected sequence {expected}, received {actual}")]
    SequenceGap {
        stream_id: u8,
        expected: u64,
        actual: u64,
    },
    /// A reassemble pass found a frame whose payload kind contradicts the
    /// stream's declared kind. Surfacing this as an error (instead of a
    /// silent drop) so producers cannot accidentally route, e.g., a
    /// binary opcode frame onto a text/HTML stream and have the byte
    /// payload vanish on the receiver. Phase B will route binary opcode
    /// frames to the patches stream — any text leak there is a producer
    /// bug worth surfacing loudly.
    #[error(
        "payload kind mismatch in stream {stream_id} at sequence {sequence}: expected {expected}, found {found}"
    )]
    PayloadKindMismatch {
        stream_id: u8,
        sequence: u64,
        expected: &'static str,
        found: &'static str,
    },
}

pub struct WTStreamRouter {
    pub muxer: WebTransportMuxer,
    pub component_map: DashMap<ComponentId, WTComponentStream>,
    component_tiers: DashMap<ComponentId, Tier>,
}

impl WTStreamRouter {
    pub fn new(muxer: WebTransportMuxer) -> Self {
        Self {
            muxer,
            component_map: DashMap::new(),
            component_tiers: DashMap::new(),
        }
    }

    pub fn with_component_tiers(
        muxer: WebTransportMuxer,
        component_tiers: impl IntoIterator<Item = (ComponentId, Tier)>,
    ) -> Self {
        let router = Self::new(muxer);
        for (component_id, tier) in component_tiers {
            router.register_component_tier(component_id, tier);
        }
        router
    }

    pub fn register_component_tier(&self, component_id: ComponentId, tier: Tier) {
        self.component_tiers.insert(component_id, tier);
    }

    pub fn tier_for_component(&self, component_id: ComponentId) -> Option<Tier> {
        self.component_tiers.get(&component_id).map(|entry| *entry)
    }

    pub fn patch_sequence_for(&self, component_id: ComponentId) -> Option<u64> {
        self.component_map
            .get(&component_id)
            .map(|entry| entry.patch_sequence())
    }

    pub const fn stream_slot_for(tier: Tier, render_mode: WTRenderMode) -> u8 {
        match render_mode {
            WTRenderMode::Control => WT_STREAM_SLOT_CONTROL,
            WTRenderMode::Shell => match tier {
                Tier::A => WT_STREAM_SLOT_CONTROL,
                Tier::B | Tier::C => WT_STREAM_SLOT_SHELL,
            },
            WTRenderMode::Patch => match tier {
                Tier::A => WT_STREAM_SLOT_CONTROL,
                Tier::B | Tier::C => WT_STREAM_SLOT_PATCHES,
            },
            WTRenderMode::Prefetch => WT_STREAM_SLOT_PREFETCH,
        }
    }

    pub fn route_component_chunk(
        &self,
        component_id: ComponentId,
        render_mode: WTRenderMode,
        payload: impl Into<FramePayload>,
    ) -> LaneRenderedChunk {
        let tier = self.tier_for_component(component_id).unwrap_or(Tier::B);
        let slot = Self::stream_slot_for(tier, render_mode);
        self.upsert_component_stream(component_id, slot, render_mode);
        let patch_sequence = self.patch_sequence_for(component_id).unwrap_or(0);

        trace!(
            target: "albedo.webtransport",
            component_id = component_id.as_u64(),
            tier = ?tier,
            render_mode = render_mode.as_str(),
            stream_slot = slot,
            patch_sequence = patch_sequence,
            "webtransport stream assignment"
        );

        LaneRenderedChunk {
            lane: slot as usize,
            component_id: Some(component_id),
            payload: payload.into(),
        }
    }

    pub fn route_global_chunk(
        &self,
        render_mode: WTRenderMode,
        payload: impl Into<FramePayload>,
    ) -> LaneRenderedChunk {
        let slot = Self::stream_slot_for(Tier::B, render_mode);
        trace!(
            target: "albedo.webtransport",
            render_mode = render_mode.as_str(),
            stream_slot = slot,
            "webtransport global stream assignment"
        );
        LaneRenderedChunk {
            lane: slot as usize,
            component_id: None,
            payload: payload.into(),
        }
    }

    pub fn mux_lane_chunks(
        &self,
        chunks: &[LaneRenderedChunk],
    ) -> Result<Vec<WebTransportFrame>, WebTransportError> {
        self.muxer.mux_lane_chunks(chunks)
    }

    fn upsert_component_stream(
        &self,
        component_id: ComponentId,
        stream_slot: u8,
        render_mode: WTRenderMode,
    ) {
        if let Some(mut stream) = self.component_map.get_mut(&component_id) {
            if stream.stream_slot != stream_slot || stream.render_mode != render_mode {
                stream.stream_slot = stream_slot;
                stream.render_mode = render_mode;
                stream.sequence.store(0, Ordering::Release);
            }
            if render_mode == WTRenderMode::Patch {
                stream.next_patch_sequence();
            }
            return;
        }

        let stream = WTComponentStream::new(component_id, stream_slot, render_mode);
        if render_mode == WTRenderMode::Patch {
            stream.next_patch_sequence();
        }
        self.component_map.insert(component_id, stream);
    }
}

/// Lock-free 4-stream sequence allocator.
///
/// Each WebTransport stream (`control`, `shell`, `patches`, `prefetch`) gets
/// its own [`AtomicU64`] frame counter. `fetch_add(1, Relaxed)` replaces the
/// previous `Mutex<WebTransportMuxer>` critical section — the render thread
/// and any async producer can mint frame sequences concurrently without
/// contention on the emit path.
///
/// `Relaxed` is sufficient because sequences are monotone per stream and
/// frames are reassembled by sorting on `sequence` at the receiver
/// ([`WebTransportMuxer::reassemble_stream`]); we do not depend on ordering
/// with respect to any other memory operation.
pub struct WebTransportMuxer {
    next_sequence: [AtomicU64; WEBTRANSPORT_STREAM_COUNT],
}

impl std::fmt::Debug for WebTransportMuxer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snapshot: [u64; WEBTRANSPORT_STREAM_COUNT] = self
            .next_sequence
            .each_ref()
            .map(|slot| slot.load(Ordering::Acquire));
        formatter
            .debug_struct("WebTransportMuxer")
            .field("next_sequence", &snapshot)
            .finish()
    }
}

impl Default for WebTransportMuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl WebTransportMuxer {
    pub fn new() -> Self {
        Self {
            next_sequence: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    pub fn mux_lane_chunks(
        &self,
        chunks: &[LaneRenderedChunk],
    ) -> Result<Vec<WebTransportFrame>, WebTransportError> {
        let mut frames = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            if chunk.lane >= WEBTRANSPORT_STREAM_COUNT {
                return Err(WebTransportError::InvalidStreamId {
                    stream_id: chunk.lane,
                });
            }
            frames.push(self.make_frame(chunk.lane, chunk.component_id, chunk.payload.clone()));
        }
        Ok(frames)
    }

    /// Reserves the next sequence number for `stream_id` without building a
    /// frame. Used by the frame hot path, which writes its patch payload
    /// directly into a pooled buffer and only needs the monotone counter.
    ///
    /// Returns `None` for an out-of-range `stream_id`. A `Some` result is a
    /// lock-free `fetch_add(1, Relaxed)` — the same contract as
    /// [`Self::mux_lane_chunks`] but with no allocation.
    pub fn allocate_sequence(&self, stream_id: usize) -> Option<u64> {
        self.next_sequence
            .get(stream_id)
            .map(|slot| slot.fetch_add(1, Ordering::Relaxed))
    }

    /// Current value of the per-stream sequence counter. Diagnostic only —
    /// intentionally does not advance the counter.
    pub fn peek_sequence(&self, stream_id: usize) -> Option<u64> {
        self.next_sequence
            .get(stream_id)
            .map(|slot| slot.load(Ordering::Acquire))
    }

    pub fn mux_route_chunks(&self, chunks: &[RouteStreamChunk]) -> Vec<WebTransportFrame> {
        let mut frames = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let stream_id = self.stream_for_route_chunk(chunk.kind);
            frames.push(self.make_frame(
                stream_id,
                None,
                FramePayload::Text(chunk.content.clone()),
            ));
        }
        frames
    }

    pub fn reassemble_stream(
        stream_id: u8,
        frames: &[WebTransportFrame],
    ) -> Result<String, WebTransportError> {
        if stream_id as usize >= WEBTRANSPORT_STREAM_COUNT {
            return Err(WebTransportError::InvalidStreamId {
                stream_id: stream_id as usize,
            });
        }

        let mut selected = frames
            .iter()
            .filter(|frame| frame.stream_id == stream_id)
            .cloned()
            .collect::<Vec<_>>();
        selected.sort_unstable_by_key(|frame| frame.sequence);

        let mut output = String::new();
        for (expected, frame) in (0_u64..).zip(selected) {
            if frame.sequence != expected {
                return Err(WebTransportError::SequenceGap {
                    stream_id,
                    expected,
                    actual: frame.sequence,
                });
            }
            match &frame.payload {
                FramePayload::Text(text) => output.push_str(text.as_str()),
                FramePayload::Binary(_) => {
                    return Err(WebTransportError::PayloadKindMismatch {
                        stream_id,
                        sequence: frame.sequence,
                        expected: "text",
                        found: "binary",
                    });
                }
            }
        }
        Ok(output)
    }

    // PHASE 2 (B-emitter): this is `reassemble_binary_stream`'s
    // first real caller. The Phase-B emitter should hand binary opcode
    // frames to the patches stream (slot 2); the client decoder reads back
    // through this fn after collecting all `WebTransportFrame`s sharing a
    // `frame_id`. Concatenation order is by `sequence`, NOT receive order.
    // — Bishal-albdo@may-2026
    pub fn reassemble_binary_stream(
        stream_id: u8,
        frames: &[WebTransportFrame],
    ) -> Result<Vec<u8>, WebTransportError> {
        if stream_id as usize >= WEBTRANSPORT_STREAM_COUNT {
            return Err(WebTransportError::InvalidStreamId {
                stream_id: stream_id as usize,
            });
        }

        let mut selected = frames
            .iter()
            .filter(|frame| frame.stream_id == stream_id)
            .cloned()
            .collect::<Vec<_>>();
        selected.sort_unstable_by_key(|frame| frame.sequence);

        let mut output = Vec::new();
        for (expected, frame) in (0_u64..).zip(selected) {
            if frame.sequence != expected {
                return Err(WebTransportError::SequenceGap {
                    stream_id,
                    expected,
                    actual: frame.sequence,
                });
            }
            match &frame.payload {
                FramePayload::Binary(bytes) => output.extend_from_slice(bytes),
                FramePayload::Text(_) => {
                    return Err(WebTransportError::PayloadKindMismatch {
                        stream_id,
                        sequence: frame.sequence,
                        expected: "binary",
                        found: "text",
                    });
                }
            }
        }
        Ok(output)
    }

    fn make_frame(
        &self,
        stream_id: usize,
        component_id: Option<ComponentId>,
        payload: FramePayload,
    ) -> WebTransportFrame {
        #[allow(
            clippy::indexing_slicing,
            reason = "mux_lane_chunks validates stream_id; mux_route_chunks uses fixed stream constants"
        )]
        let sequence = self.next_sequence[stream_id].fetch_add(1, Ordering::Relaxed);

        WebTransportFrame {
            stream_id: stream_id as u8,
            sequence,
            component_id,
            payload,
        }
    }

    const fn stream_for_route_chunk(&self, kind: RouteStreamChunkKind) -> usize {
        match kind {
            RouteStreamChunkKind::ShellHtml => WT_STREAM_SLOT_SHELL as usize,
            RouteStreamChunkKind::DeferredHtml | RouteStreamChunkKind::HydrationPayload => {
                WT_STREAM_SLOT_PATCHES as usize
            }
            RouteStreamChunkKind::HeadTag => WT_STREAM_SLOT_PREFETCH as usize,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mux_lane_chunks_is_lock_free_across_producers() {
        use std::sync::Arc;
        use std::thread;

        let muxer = Arc::new(WebTransportMuxer::new());
        let producers = 4;
        let per_producer = 64;
        let mut handles = Vec::with_capacity(producers);

        for producer_idx in 0..producers {
            let muxer = Arc::clone(&muxer);
            handles.push(thread::spawn(move || {
                let mut sequences = Vec::with_capacity(per_producer);
                for item in 0..per_producer {
                    let frames = muxer
                        .mux_lane_chunks(&[LaneRenderedChunk {
                            lane: WT_STREAM_SLOT_PATCHES as usize,
                            component_id: Some(ComponentId::new(producer_idx as u64)),
                            payload: FramePayload::Text(format!("p{producer_idx}-{item}")),
                        }])
                        .unwrap();
                    sequences.push(frames[0].sequence);
                }
                sequences
            }));
        }

        let mut all: Vec<u64> = handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect();
        all.sort_unstable();
        let total = (producers * per_producer) as u64;
        assert_eq!(all.len(), total as usize);
        for (expected, actual) in (0..total).zip(all) {
            assert_eq!(expected, actual, "atomic sequence must be contention-free");
        }
    }

    #[test]
    fn test_mux_lane_chunks_assigns_monotonic_sequence_per_stream() {
        let muxer = WebTransportMuxer::new();
        let frames = muxer
            .mux_lane_chunks(&[
                LaneRenderedChunk {
                    lane: 0,
                    component_id: Some(ComponentId::new(1)),
                    payload: FramePayload::Text("a".to_string()),
                },
                LaneRenderedChunk {
                    lane: 2,
                    component_id: Some(ComponentId::new(2)),
                    payload: FramePayload::Text("b".to_string()),
                },
                LaneRenderedChunk {
                    lane: 0,
                    component_id: Some(ComponentId::new(3)),
                    payload: FramePayload::Text("c".to_string()),
                },
            ])
            .unwrap();

        assert_eq!(frames[0].stream_id, 0);
        assert_eq!(frames[0].sequence, 0);
        assert_eq!(frames[1].stream_id, 2);
        assert_eq!(frames[1].sequence, 0);
        assert_eq!(frames[2].stream_id, 0);
        assert_eq!(frames[2].sequence, 1);
    }

    #[test]
    fn test_mux_route_chunks_maps_shell_deferred_and_hydration_streams() {
        let muxer = WebTransportMuxer::new();
        let frames = muxer.mux_route_chunks(&[
            RouteStreamChunk {
                kind: RouteStreamChunkKind::ShellHtml,
                content: "<main>".to_string(),
            },
            RouteStreamChunk {
                kind: RouteStreamChunkKind::DeferredHtml,
                content: "A".to_string(),
            },
            RouteStreamChunk {
                kind: RouteStreamChunkKind::HydrationPayload,
                content: "{\"ok\":true}".to_string(),
            },
            RouteStreamChunk {
                kind: RouteStreamChunkKind::HeadTag,
                content: "<link rel=\"prefetch\" href=\"/next.js\">".to_string(),
            },
        ]);

        assert_eq!(frames[0].stream_id, 1);
        assert_eq!(frames[2].stream_id, 2);
        assert_eq!(frames[3].stream_id, 3);
        assert_eq!(frames[1].stream_id, 2);
    }

    #[test]
    fn test_reassemble_stream_detects_sequence_gaps() {
        let frames = vec![
            WebTransportFrame {
                stream_id: 1,
                sequence: 0,
                component_id: None,
                payload: FramePayload::Text("A".to_string()),
            },
            WebTransportFrame {
                stream_id: 1,
                sequence: 2,
                component_id: None,
                payload: FramePayload::Text("B".to_string()),
            },
        ];

        let err = WebTransportMuxer::reassemble_stream(1, &frames).unwrap_err();
        assert!(matches!(err, WebTransportError::SequenceGap { .. }));
    }

    #[test]
    fn test_reassemble_stream_isolated_per_stream() {
        let frames = vec![
            WebTransportFrame {
                stream_id: 0,
                sequence: 0,
                component_id: None,
                payload: FramePayload::Text("shell".to_string()),
            },
            WebTransportFrame {
                stream_id: 1,
                sequence: 1,
                component_id: None,
                payload: FramePayload::Text("gap".to_string()),
            },
        ];

        let shell = WebTransportMuxer::reassemble_stream(0, &frames).unwrap();
        assert_eq!(shell, "shell");
    }

    #[test]
    fn test_router_maps_component_tiers_to_stream_slots() {
        let router = WTStreamRouter::with_component_tiers(
            WebTransportMuxer::new(),
            [
                (ComponentId::new(10), Tier::A),
                (ComponentId::new(11), Tier::B),
                (ComponentId::new(12), Tier::C),
            ],
        );

        let a = router.route_component_chunk(ComponentId::new(10), WTRenderMode::Patch, "a");
        let b = router.route_component_chunk(ComponentId::new(11), WTRenderMode::Patch, "b");
        let c = router.route_component_chunk(ComponentId::new(12), WTRenderMode::Shell, "c");

        assert_eq!(a.lane, WT_STREAM_SLOT_CONTROL as usize);
        assert_eq!(b.lane, WT_STREAM_SLOT_PATCHES as usize);
        assert_eq!(c.lane, WT_STREAM_SLOT_SHELL as usize);
    }

    #[test]
    fn test_router_tracks_per_component_patch_sequence() {
        let router = WTStreamRouter::new(WebTransportMuxer::new());
        router.register_component_tier(ComponentId::new(21), Tier::B);
        router.register_component_tier(ComponentId::new(22), Tier::C);

        router.route_component_chunk(ComponentId::new(21), WTRenderMode::Patch, "p1");
        router.route_component_chunk(ComponentId::new(21), WTRenderMode::Patch, "p2");
        router.route_component_chunk(ComponentId::new(22), WTRenderMode::Patch, "q1");

        assert_eq!(router.patch_sequence_for(ComponentId::new(21)), Some(2));
        assert_eq!(router.patch_sequence_for(ComponentId::new(22)), Some(1));
    }

    #[test]
    fn reassemble_route_chunks_errors_on_binary_payload() {
        // A binary frame on a declared-text stream is a producer bug we
        // want to surface, not silently drop.
        let frames = vec![
            WebTransportFrame {
                stream_id: WT_STREAM_SLOT_SHELL,
                sequence: 0,
                component_id: None,
                payload: FramePayload::Text("<main>".to_string()),
            },
            WebTransportFrame {
                stream_id: WT_STREAM_SLOT_SHELL,
                sequence: 1,
                component_id: None,
                payload: FramePayload::Binary(vec![0xCA, 0xFE]),
            },
        ];

        let err = WebTransportMuxer::reassemble_stream(WT_STREAM_SLOT_SHELL, &frames).unwrap_err();
        assert!(
            matches!(
                err,
                WebTransportError::PayloadKindMismatch {
                    expected: "text",
                    found: "binary",
                    sequence: 1,
                    ..
                }
            ),
            "expected PayloadKindMismatch, got {err:?}"
        );
    }

    #[test]
    fn reassemble_binary_stream_errors_on_text_payload() {
        let frames = vec![
            WebTransportFrame {
                stream_id: WT_STREAM_SLOT_PATCHES,
                sequence: 0,
                component_id: None,
                payload: FramePayload::Binary(vec![0x01, 0x02]),
            },
            WebTransportFrame {
                stream_id: WT_STREAM_SLOT_PATCHES,
                sequence: 1,
                component_id: None,
                payload: FramePayload::Text("oops".to_string()),
            },
        ];

        let err = WebTransportMuxer::reassemble_binary_stream(WT_STREAM_SLOT_PATCHES, &frames)
            .unwrap_err();
        assert!(
            matches!(
                err,
                WebTransportError::PayloadKindMismatch {
                    expected: "binary",
                    found: "text",
                    sequence: 1,
                    ..
                }
            ),
            "expected PayloadKindMismatch, got {err:?}"
        );
    }

    #[test]
    fn reassemble_binary_stream_round_trips() {
        // Concatenation contract: bytes from multiple sequenced frames are
        // joined in `sequence` order. Phase-B / Phase-C will rely on this.
        let frames = vec![
            WebTransportFrame {
                stream_id: WT_STREAM_SLOT_PATCHES,
                sequence: 1,
                component_id: None,
                payload: FramePayload::Binary(vec![0x03, 0x04, 0x05]),
            },
            WebTransportFrame {
                stream_id: WT_STREAM_SLOT_PATCHES,
                sequence: 0,
                component_id: None,
                payload: FramePayload::Binary(vec![0x01, 0x02]),
            },
        ];

        let bytes = WebTransportMuxer::reassemble_binary_stream(WT_STREAM_SLOT_PATCHES, &frames)
            .expect("happy-path binary reassemble must succeed");
        assert_eq!(bytes, vec![0x01, 0x02, 0x03, 0x04, 0x05]);
    }

    #[test]
    fn reassemble_binary_stream_rejects_invalid_stream_id() {
        let err = WebTransportMuxer::reassemble_binary_stream(99, &[]).unwrap_err();
        assert!(matches!(err, WebTransportError::InvalidStreamId { .. }));
    }

    #[test]
    fn test_router_muxes_routed_chunks_with_muxer_sequences() {
        let router = WTStreamRouter::new(WebTransportMuxer::new());
        router.register_component_tier(ComponentId::new(31), Tier::B);

        let chunks = vec![
            router.route_component_chunk(ComponentId::new(31), WTRenderMode::Shell, "<div>"),
            router.route_component_chunk(ComponentId::new(31), WTRenderMode::Patch, "patch-1"),
            router.route_component_chunk(ComponentId::new(31), WTRenderMode::Patch, "patch-2"),
        ];

        let frames = router.mux_lane_chunks(&chunks).unwrap();
        assert_eq!(frames[0].stream_id, WT_STREAM_SLOT_SHELL);
        assert_eq!(frames[1].stream_id, WT_STREAM_SLOT_PATCHES);
        assert_eq!(frames[1].sequence, 0);
        assert_eq!(frames[2].stream_id, WT_STREAM_SLOT_PATCHES);
        assert_eq!(frames[2].sequence, 1);
    }
}
