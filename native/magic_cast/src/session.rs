//! XRSP protocol session with a Meta Quest device.
//!
//! Runs the device-facing TCP server, performs the ADB casting bring-up,
//! and forwards decoded video/audio packets as [`StreamEvent`]s.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::adb;

const MESSAGE_HANDSHAKE: u32 = 1;
const MESSAGE_STOP_STREAMING: u32 = 2;
const MESSAGE_PING: u32 = 3;
const MESSAGE_PONG: u32 = 4;
const MESSAGE_START_CASTING: u32 = 7;
const MESSAGE_STOP_CASTING: u32 = 8;
const MESSAGE_SET_PROPERTY: u32 = 10;
const MESSAGE_VIDEO_SEGMENT: u32 = 100;
const MESSAGE_RESYNC_FRAME: u32 = 101;
const MESSAGE_AUDIO_SEGMENT: u32 = 102;
const MESSAGE_INPUT_FORWARDING_STATE: u32 = 205;
const MESSAGE_LAYER_CONFIGURATION: u32 = 300;
const MESSAGE_ACTIVATE_LAYER: u32 = 301;
const MESSAGE_DESTROY_LAYER: u32 = 302;
const MESSAGE_SET_AUDIO_STATE: u32 = 503;
const MESSAGE_SET_DEVICE_EYE_FOV_CONFIG: u32 = 600;

const PROPERTY_MAX_WIDTH: &str = "debug.oculus.magic.maxWidth";
const PROPERTY_MAX_HEIGHT: &str = "debug.oculus.magic.maxHeight";

const XRSP_HEADER_BYTES: usize = 8;
const XRSP_MAX_PACKET_BYTES: usize = 0x40000;
const XRSP_FLAG_PADDING: u16 = 0x0008;
const XRSP_FLAG_INTERNAL_VERSION: u16 = 0x0010;
const XRSP_TOPIC_MAGIC: u8 = 2;

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5);
const SECOND_SOCKET_TIMEOUT: Duration = Duration::from_secs(2);
const VIDEO_STALL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONSECUTIVE_NO_VIDEO_FAILURES: usize = 3;
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Debug)]
pub struct CastConfig {
    pub device: forensic_adb::Device,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub audio: bool,
    pub adaptively_skip_frames: bool,
    pub port: u16,
}

#[derive(Debug)]
pub struct XrspPacket {
    pub flags: u16,
    pub topic: u8,
    pub sequence: u16,
    pub payload: Bytes,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AppHeader {
    pub app_id: u32,
    pub datagram_id: u32,
    pub message_id: u32,
    pub partial_index: u32,
    pub partial_count: u32,
    pub qos: u32,
}

#[derive(Debug, Eq, PartialEq)]
pub struct AppDatagram {
    pub header: AppHeader,
    pub body: Bytes,
    pub received_at: Instant,
}

#[derive(Debug)]
pub struct VideoPacket {
    pub received_at: Instant,
    pub layer_id: u32,
    pub gop_index: u32,
    pub canonical_index: u32,
    pub is_keyframe: bool,
    pub data: Bytes,
}

#[derive(Debug)]
pub struct AudioPacket {
    pub timestamp_ms: i64,
    pub received_at: Instant,
    pub data: Bytes,
}

#[derive(Debug)]
pub enum StreamEvent {
    Video(VideoPacket),
    Audio(AudioPacket),
    /// Marks an incomplete or dropped XRSP/`MGIK` datagram or app fragment.
    PacketLoss,
    /// Marks the end of a device casting session.
    ///
    /// Packets after this event belong to a new session and may restart source counters.
    Discontinuity,
}

/// Live playback stats, reported about once per second while playback is running.
#[derive(Debug, Clone, Copy)]
pub struct LiveStats {
    /// Measured input frame rate over the last reporting window.
    pub fps: f64,
    /// Frames currently held in the playback buffer.
    pub buffered_frames: u32,
    /// Age of the oldest buffered frame; how far playout lags behind capture.
    pub buffer_age_ms: f64,
    /// Mean presentation latency of the frames presented in the last window.
    pub latency_ms: f64,
}

/// Session-level events reported to the embedding application.
#[derive(Debug)]
pub enum SessionEvent {
    /// The device opened an XRSP stream connection.
    DeviceConnected,
    /// The device stream dropped and a recovery attempt is starting.
    Recovering,
    /// The HTTP player client connected to the stream.
    PlayerConnected,
    /// Paced playback started or resumed after a rebuffer.
    PlaybackStarted,
    /// The HTTP player disconnected.
    PlayerDisconnected,
    /// Live playback stats.
    Stats(LiveStats),
    /// The session ended; `Some(error)` on failure.
    Ended(Option<String>),
}

#[derive(Debug)]
struct PeerConnection {
    id: usize,
    name: String,
    socket: TcpStream,
    saw_incoming: bool,
}

#[derive(Debug)]
struct SharedState {
    app_id: u32,
    next_datagram_id: u32,
    next_sequence: u16,
    active_layer_id: Option<i32>,
    device_stopped: bool,
    peers: Vec<PeerConnection>,
    output_peer_id: Option<usize>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            app_id: 0x1D83_3066,
            next_datagram_id: 1,
            next_sequence: 0,
            active_layer_id: None,
            device_stopped: false,
            peers: Vec::new(),
            output_peer_id: None,
        }
    }
}

#[derive(Debug)]
struct SessionChannel {
    state: Mutex<SharedState>,
    ready: Condvar,
}

impl SessionChannel {
    fn new() -> Self {
        Self {
            state: Mutex::new(SharedState::new()),
            ready: Condvar::new(),
        }
    }

    fn register_peer(&self, id: usize, name: String, socket: TcpStream) {
        let mut state = self.state.lock().expect("state lock poisoned");
        if state.output_peer_id.is_none() {
            state.output_peer_id = Some(id);
            debug!(%name, "selected connection for host-to-device messages");
        }
        state.peers.push(PeerConnection {
            id,
            name,
            socket,
            saw_incoming: false,
        });
        self.ready.notify_all();
    }

    /// Marks `id` as the device-to-host socket and ensures host writes target the peer socket.
    fn mark_incoming(&self, id: usize) {
        let mut state = self.state.lock().expect("state lock poisoned");
        let Some(incoming_index) = state.peers.iter().position(|peer| peer.id == id) else {
            return;
        };
        if state.peers[incoming_index].saw_incoming {
            return;
        }
        let incoming_name = state.peers[incoming_index].name.clone();
        state.peers[incoming_index].saw_incoming = true;

        if state.output_peer_id == Some(id) {
            let replacement = state
                .peers
                .iter()
                .find(|peer| !peer.saw_incoming)
                .map(|peer| (peer.id, peer.name.clone()));
            match replacement {
                Some((other_id, other_name)) => {
                    info!(
                        incoming = %incoming_name,
                        writer = %other_name,
                        "device writes on initial socket; switching host writer to peer socket"
                    );
                    state.output_peer_id = Some(other_id);
                }
                None => {
                    debug!(
                        incoming = %incoming_name,
                        "device writes on initial socket; waiting for peer read socket"
                    );
                    state.output_peer_id = None;
                }
            }
            self.ready.notify_all();
        }
    }

    fn unregister_peer(&self, id: usize) {
        let mut state = self.state.lock().expect("state lock poisoned");
        state.peers.retain(|peer| peer.id != id);
        if state.output_peer_id == Some(id) {
            state.output_peer_id = state
                .peers
                .iter()
                .find(|peer| !peer.saw_incoming)
                .map(|peer| peer.id);
            self.ready.notify_all();
        }
    }

    fn set_app_id(&self, app_id: u32) {
        self.state.lock().expect("state lock poisoned").app_id = app_id;
    }

    fn set_active_layer(&self, layer_id: Option<i32>) {
        self.state
            .lock()
            .expect("state lock poisoned")
            .active_layer_id = layer_id;
    }

    fn clear_active_layer_if(&self, layer_id: i32) {
        let mut state = self.state.lock().expect("state lock poisoned");
        if state.active_layer_id == Some(layer_id) {
            state.active_layer_id = None;
        }
    }

    fn active_layer_id(&self) -> Option<u32> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .active_layer_id
            .and_then(|id| u32::try_from(id).ok())
    }

    fn mark_device_stopped(&self) {
        let mut state = self.state.lock().expect("state lock poisoned");
        state.device_stopped = true;
        self.ready.notify_all();
    }

    fn is_device_stopped(&self) -> bool {
        self.state
            .lock()
            .expect("state lock poisoned")
            .device_stopped
    }

    fn shutdown_peers(&self) {
        let state = self.state.lock().expect("state lock poisoned");
        for peer in &state.peers {
            let _ = peer.socket.shutdown(Shutdown::Both);
        }
        self.ready.notify_all();
    }

    fn reset(&self) {
        let mut state = self.state.lock().expect("state lock poisoned");
        for peer in &state.peers {
            let _ = peer.socket.shutdown(Shutdown::Both);
        }
        state.peers.clear();
        state.output_peer_id = None;
        state.active_layer_id = None;
        state.device_stopped = false;
        state.next_datagram_id = 1;
        state.next_sequence = 0;
        self.ready.notify_all();
    }

    fn send_message(&self, stop: &AtomicBool, body: &[u8]) -> Result<()> {
        let mut state = self.state.lock().expect("state lock poisoned");
        let deadline = Instant::now() + SECOND_SOCKET_TIMEOUT;
        while state.output_peer_id.is_none() {
            if state.peers.is_empty() || state.device_stopped || stop.load(Ordering::SeqCst) {
                return Err("no device connection available for host-to-device message".into());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("timed out waiting for device host-to-device socket".into());
            }
            let step = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            let (guard, _) = self
                .ready
                .wait_timeout(state, step)
                .expect("state lock poisoned");
            state = guard;
        }
        write_state_message(&mut state, body)
    }

    fn try_send_immediate(&self, body: &[u8]) -> Result<()> {
        let mut state = self.state.lock().expect("state lock poisoned");
        write_state_message(&mut state, body)
    }
}

#[derive(Clone)]
pub struct LiveSession {
    config: CastConfig,
    channel: Arc<SessionChannel>,
    stop: Arc<AtomicBool>,
    active_connections: Arc<AtomicUsize>,
    video_segments: Arc<AtomicUsize>,
    last_video_at: Arc<Mutex<Option<Instant>>>,
    event_tx: mpsc::Sender<StreamEvent>,
    session_tx: mpsc::Sender<SessionEvent>,
}

/// Handle for sending live casting control messages.
#[derive(Clone)]
pub struct LiveControl {
    channel: Arc<SessionChannel>,
    stop: Arc<AtomicBool>,
}

impl LiveControl {
    /// Returns the currently active device stream layer ID, if known.
    pub fn active_layer_id(&self) -> Option<u32> {
        self.channel.active_layer_id()
    }

    /// Requests a new sync frame for `layer_id`.
    pub fn request_resync_frame(&self, layer_id: u32) -> Result<()> {
        let layer_id = i32::try_from(layer_id).map_err(|_| "layer ID is too large")?;
        self.channel
            .send_message(&self.stop, &encode_resync_frame(layer_id))
    }
}

#[derive(Debug, Eq, PartialEq)]
enum RecoveryOutcome {
    Recover {
        reason: String,
        consecutive_no_video: usize,
    },
    CrashLoop {
        reason: String,
    },
}

#[derive(Debug)]
struct RecoveryTracker {
    handled_connections: usize,
    video_segments_at_attempt_start: usize,
    consecutive_no_video: usize,
    waiting_since: Instant,
}

impl RecoveryTracker {
    fn new(now: Instant, accepted: usize, video_segments: usize) -> Self {
        Self {
            handled_connections: accepted,
            video_segments_at_attempt_start: video_segments,
            consecutive_no_video: 0,
            waiting_since: now,
        }
    }

    fn begin_attempt(&mut self, now: Instant, accepted: usize, video_segments: usize) {
        self.handled_connections = accepted;
        self.video_segments_at_attempt_start = video_segments;
        self.waiting_since = now;
    }

    fn poll(
        &mut self,
        now: Instant,
        accepted: usize,
        active_connections: usize,
        video_segments: usize,
        last_video_at: Option<Instant>,
    ) -> Option<RecoveryOutcome> {
        let produced_video = video_segments > self.video_segments_at_attempt_start;
        if produced_video {
            self.consecutive_no_video = 0;
        }

        let reason = if active_connections == 0 && accepted > self.handled_connections {
            self.handled_connections = accepted;
            "device stream closed".to_string()
        } else if active_connections == 0
            && accepted == self.handled_connections
            && now.saturating_duration_since(self.waiting_since) >= CALLBACK_TIMEOUT
        {
            format!(
                "device did not open a stream connection within {:?}",
                CALLBACK_TIMEOUT
            )
        } else if active_connections > 0
            && produced_video
            && last_video_at
                .is_some_and(|last| now.saturating_duration_since(last) >= VIDEO_STALL_TIMEOUT)
        {
            // The connection is held open but video stopped flowing. Only arm the watchdog
            // once the current attempt has produced video, so bring-up grace is unaffected.
            format!("no video for {:?}", VIDEO_STALL_TIMEOUT)
        } else {
            return None;
        };

        if !produced_video {
            self.consecutive_no_video += 1;
        }
        if self.consecutive_no_video >= MAX_CONSECUTIVE_NO_VIDEO_FAILURES {
            Some(RecoveryOutcome::CrashLoop { reason })
        } else {
            Some(RecoveryOutcome::Recover {
                reason,
                consecutive_no_video: self.consecutive_no_video,
            })
        }
    }
}

#[derive(Debug)]
struct PendingPartials {
    partial_count: usize,
    partials: Vec<XrspPacket>,
}

#[derive(Debug)]
struct PendingAppFragments {
    header: AppHeader,
    bodies: Vec<Bytes>,
}

impl LiveSession {
    pub fn new(
        config: CastConfig,
        stop: Arc<AtomicBool>,
        event_tx: mpsc::Sender<StreamEvent>,
        session_tx: mpsc::Sender<SessionEvent>,
    ) -> Self {
        Self {
            config,
            channel: Arc::new(SessionChannel::new()),
            stop,
            active_connections: Arc::new(AtomicUsize::new(0)),
            video_segments: Arc::new(AtomicUsize::new(0)),
            last_video_at: Arc::new(Mutex::new(None)),
            event_tx,
            session_tx,
        }
    }

    /// Returns a handle that can send control messages while the server is running.
    pub fn control(&self) -> LiveControl {
        LiveControl {
            channel: self.channel.clone(),
            stop: self.stop.clone(),
        }
    }

    pub fn run_server(&self) -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", self.config.port))?;
        listener.set_nonblocking(true)?;
        info!(port = self.config.port, "XRSP server listening");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = self.run_accept_loop(&listener, &runtime);
        runtime.block_on(run_adb_teardown(&self.config));
        result
    }

    fn run_accept_loop(
        &self,
        listener: &TcpListener,
        runtime: &tokio::runtime::Runtime,
    ) -> Result<()> {
        runtime.block_on(run_adb_setup_with_reconnect(&self.config, &self.stop))?;

        let mut accepted = 0usize;
        let mut workers = Vec::new();
        let mut recovery = RecoveryTracker::new(
            Instant::now(),
            accepted,
            self.video_segments.load(Ordering::SeqCst),
        );

        while !self.stop.load(Ordering::SeqCst) && !self.channel.is_device_stopped() {
            let active_connections = self.active_connections.load(Ordering::SeqCst);
            let video_segments = self.video_segments.load(Ordering::SeqCst);
            let last_video_at = *self.last_video_at.lock().expect("last video lock poisoned");
            if let Some(outcome) = recovery.poll(
                Instant::now(),
                accepted,
                active_connections,
                video_segments,
                last_video_at,
            ) {
                if self.stop.load(Ordering::SeqCst) || self.channel.is_device_stopped() {
                    break;
                }
                match outcome {
                    RecoveryOutcome::Recover {
                        reason,
                        consecutive_no_video,
                    } => {
                        warn!(
                            reason,
                            consecutive_no_video, "restarting device casting after failure"
                        );
                        let _ = self.event_tx.send(StreamEvent::Discontinuity);
                        let _ = self.session_tx.send(SessionEvent::Recovering);
                        self.channel.reset();
                        reap_finished_workers(&mut workers);
                        runtime
                            .block_on(run_adb_recovery_with_reconnect(&self.config, &self.stop))?;
                        recovery.begin_attempt(
                            Instant::now(),
                            accepted,
                            self.video_segments.load(Ordering::SeqCst),
                        );
                        continue;
                    }
                    RecoveryOutcome::CrashLoop { reason } => {
                        let _ = self.event_tx.send(StreamEvent::Discontinuity);
                        return Err(format!(
                            "device casting produced no video in \
                             {MAX_CONSECUTIVE_NO_VIDEO_FAILURES} consecutive recovery attempts; \
                             giving up (last failure: {reason})"
                        )
                        .into());
                    }
                }
            }

            loop {
                match listener.accept() {
                    Ok((stream, address)) => {
                        accepted += 1;
                        let peer_id = accepted;
                        let name = format!("conn{peer_id}");
                        info!(
                            %name,
                            ip = %address.ip(),
                            port = address.port(),
                            "device connected"
                        );
                        stream.set_nonblocking(false)?;
                        stream.set_nodelay(true).ok();
                        self.active_connections.fetch_add(1, Ordering::SeqCst);
                        let _ = self.session_tx.send(SessionEvent::DeviceConnected);

                        self.channel
                            .register_peer(peer_id, name.clone(), stream.try_clone()?);

                        let worker_session = self.clone();
                        workers.push(thread::spawn(move || {
                            worker_session.connection_loop(peer_id, name, stream);
                        }));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        reap_finished_workers(&mut workers);
                        thread::sleep(Duration::from_millis(20));
                        break;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }

        if !self.channel.is_device_stopped() {
            let _ = self.channel.try_send_immediate(&encode_stop_casting());
        }
        self.channel.shutdown_peers();

        for worker in workers {
            let _ = worker.join();
        }

        Ok(())
    }

    fn connection_loop(&self, peer_id: usize, name: String, mut stream: TcpStream) {
        let mut pending_partials: Option<PendingPartials> = None;
        let mut pending_app_fragments: Option<PendingAppFragments> = None;

        loop {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }

            let packet = match read_xrsp_packet(&mut stream) {
                Ok(Some(packet)) => packet,
                Ok(None) => {
                    info!(%name, "connection closed");
                    break;
                }
                Err(error) => {
                    warn!(%name, "connection error: {error}");
                    break;
                }
            };

            self.channel.mark_incoming(peer_id);

            if packet.topic != XRSP_TOPIC_MAGIC {
                debug!(
                    %name,
                    flags = format_args!("0x{:04x}", packet.flags),
                    topic = packet.topic,
                    sequence = packet.sequence,
                    payload_bytes = packet.payload.len(),
                    "ignoring non-magic XRSP topic"
                );
                continue;
            }

            if packet.payload.starts_with(b"MGIK") && packet.payload.len() >= 8 {
                if let Some(abandoned) = pending_partials.take() {
                    warn!(
                        %name,
                        received = abandoned.partials.len(),
                        expected = abandoned.partial_count,
                        "incomplete MGIK datagram before next marker"
                    );
                    let _ = self.event_tx.send(StreamEvent::PacketLoss);
                }
                let partial_count = read_u32_le(&packet.payload, 4).unwrap_or(0) as usize;
                if (1..=1024).contains(&partial_count) {
                    pending_partials = Some(PendingPartials {
                        partial_count,
                        partials: Vec::with_capacity(partial_count),
                    });
                } else {
                    warn!(%name, partial_count, "ignoring invalid MGIK partial count");
                    let _ = self.event_tx.send(StreamEvent::PacketLoss);
                }
                continue;
            }

            if let Some(pending) = pending_partials.as_mut() {
                pending.partials.push(packet);
                if pending.partials.len() == pending.partial_count {
                    let pending = pending_partials.take().expect("pending partials exist");
                    if let Some(datagram) = datagram_from_partials(pending.partials) {
                        let (assembled, dropped) =
                            reassemble_app_fragment(datagram, &mut pending_app_fragments);
                        if dropped {
                            warn!(%name, "dropped incomplete fragmented app message");
                            let _ = self.event_tx.send(StreamEvent::PacketLoss);
                        }
                        if let Some(datagram) = assembled {
                            self.handle_datagram(&name, datagram);
                        }
                    } else {
                        warn!(%name, "ignoring partial group without an app header");
                        let _ = self.event_tx.send(StreamEvent::PacketLoss);
                    }
                }
                continue;
            }

            if let Some(header) = parse_app_header(&packet.payload) {
                let datagram = AppDatagram {
                    header,
                    body: packet.payload.slice(24..),
                    received_at: Instant::now(),
                };
                let (assembled, dropped) =
                    reassemble_app_fragment(datagram, &mut pending_app_fragments);
                if dropped {
                    warn!(%name, "dropped incomplete fragmented app message");
                    let _ = self.event_tx.send(StreamEvent::PacketLoss);
                }
                if let Some(datagram) = assembled {
                    self.handle_datagram(&name, datagram);
                }
            } else {
                debug!(
                    %name,
                    flags = format_args!("0x{:04x}", packet.flags),
                    topic = packet.topic,
                    sequence = packet.sequence,
                    payload_bytes = packet.payload.len(),
                    payload_prefix_hex = hex_head(&packet.payload),
                    "unhandled packet"
                );
            }
        }

        self.active_connections.fetch_sub(1, Ordering::SeqCst);
        self.channel.unregister_peer(peer_id);
    }

    fn handle_datagram(&self, name: &str, datagram: AppDatagram) {
        self.channel.set_app_id(datagram.header.app_id);

        let message_type = match read_u32_be(&datagram.body, 0) {
            Some(value) => value,
            None => return,
        };

        match message_type {
            MESSAGE_HANDSHAKE => {
                info!(%name, "received Handshake; sending initial casting configuration");
                self.send_initial_casting_messages();
            }
            MESSAGE_STOP_STREAMING | MESSAGE_STOP_CASTING => {
                info!(%name, message_type, "device stopped casting");
                self.channel.mark_device_stopped();
                self.stop.store(true, Ordering::SeqCst);
                self.channel.shutdown_peers();
            }
            MESSAGE_PING => {
                if let Some(timestamp) = read_i32_be(&datagram.body, 4) {
                    self.send_message(&encode_pong(timestamp));
                }
            }
            MESSAGE_LAYER_CONFIGURATION => {
                let layer_id = read_i32_be(&datagram.body, 4).unwrap_or(0);
                let width = read_i32_be(&datagram.body, 8);
                let height = read_i32_be(&datagram.body, 12);
                info!(
                    %name,
                    layer_id,
                    ?width,
                    ?height,
                    "received LayerConfiguration; activating stream layer"
                );
                self.channel.set_active_layer(Some(layer_id));
                self.send_message(&encode_resync_frame(layer_id));
                self.send_message(&encode_input_forwarding_state(0));
                if self.config.audio {
                    self.send_message(&encode_set_audio_state(1));
                }
                self.send_message(&encode_resync_frame(layer_id));
                self.send_message(&encode_activate_layer(layer_id));
                self.send_message(&encode_resync_frame(layer_id));
            }
            MESSAGE_DESTROY_LAYER => {
                if let Some(layer_id) = read_i32_be(&datagram.body, 4) {
                    info!(%name, layer_id, "received DestroyLayer");
                    self.channel.clear_active_layer_if(layer_id);
                }
            }
            MESSAGE_VIDEO_SEGMENT => {
                if datagram.body.len() < 16 {
                    return;
                }
                let payload = datagram.body.slice(16..);
                let layer_id = read_u32_be(&datagram.body, 4).unwrap_or(0);
                let gop_index = read_u32_be(&datagram.body, 8).unwrap_or(0);
                let canonical_index = read_u32_be(&datagram.body, 12).unwrap_or(0);
                let nal_types = h264_nal_types(&payload);
                let is_keyframe = nal_types.contains(&5);

                if self.video_segments.fetch_add(1, Ordering::SeqCst) == 0 {
                    info!(
                        %name,
                        bytes = payload.len(),
                        is_keyframe,
                        nal_types = join_numbers(&nal_types),
                        "first VideoSegment"
                    );
                }
                *self.last_video_at.lock().expect("last video lock poisoned") =
                    Some(datagram.received_at);
                let _ = self.event_tx.send(StreamEvent::Video(VideoPacket {
                    received_at: datagram.received_at,
                    layer_id,
                    gop_index,
                    canonical_index,
                    is_keyframe,
                    data: payload,
                }));
            }
            MESSAGE_AUDIO_SEGMENT => {
                if !self.config.audio || datagram.body.len() < 16 {
                    return;
                }
                let Some(timestamp_ms) = read_i64_be(&datagram.body, 8) else {
                    return;
                };
                let pcm = pcm_s16be_to_s16le(&datagram.body[16..]);
                let _ = self.event_tx.send(StreamEvent::Audio(AudioPacket {
                    timestamp_ms,
                    received_at: datagram.received_at,
                    data: Bytes::from(pcm),
                }));
            }
            _ => {}
        }
    }

    fn send_initial_casting_messages(&self) {
        self.send_message(&encode_set_device_eye_fov_config(0, 0, 0, 0));
        self.send_message(&encode_set_property(
            PROPERTY_MAX_WIDTH,
            &self.config.width.to_string(),
        ));
        self.send_message(&encode_set_property(
            PROPERTY_MAX_HEIGHT,
            &self.config.height.to_string(),
        ));
        self.send_message(&encode_start_casting(
            self.config.width,
            self.config.height,
            0.0,
            1,
            self.config.fps,
            0,
        ));
    }

    fn send_message(&self, body: &[u8]) {
        if let Err(error) = self.channel.send_message(&self.stop, body) {
            warn!("failed to send message to device: {error}");
        }
    }
}

fn reap_finished_workers(workers: &mut Vec<thread::JoinHandle<()>>) {
    let mut index = 0;
    while index < workers.len() {
        if workers[index].is_finished() {
            let worker = workers.swap_remove(index);
            let _ = worker.join();
        } else {
            index += 1;
        }
    }
}

pub fn datagram_from_partials(partials: Vec<XrspPacket>) -> Option<AppDatagram> {
    let first = partials.first()?;
    let header = parse_app_header(&first.payload)?;
    let received_at = Instant::now();
    let body_len = partials
        .iter()
        .skip(1)
        .map(|packet| packet.payload.len())
        .sum();
    let mut body = BytesMut::with_capacity(body_len);
    for packet in partials.into_iter().skip(1) {
        body.extend_from_slice(&packet.payload);
    }
    Some(AppDatagram {
        header,
        body: body.freeze(),
        received_at,
    })
}

/// Reassembles multi-datagram app messages, returning `(completed_message, dropped_incomplete)`.
fn reassemble_app_fragment(
    datagram: AppDatagram,
    pending: &mut Option<PendingAppFragments>,
) -> (Option<AppDatagram>, bool) {
    if datagram.header.partial_count <= 1 {
        let dropped = pending.take().is_some();
        return (Some(datagram), dropped);
    }

    if datagram.header.partial_index == 0 {
        let dropped = pending
            .replace(PendingAppFragments {
                header: datagram.header,
                bodies: vec![datagram.body],
            })
            .is_some();
        return (None, dropped);
    }

    let Some(group) = pending.as_mut() else {
        return (None, true);
    };

    let expected_index = group.bodies.len() as u32;
    let matches_group = group.header.app_id == datagram.header.app_id
        && group.header.message_id == datagram.header.message_id
        && group.header.partial_count == datagram.header.partial_count
        && datagram.header.partial_index == expected_index;
    if !matches_group {
        *pending = None;
        return (None, true);
    }

    group.bodies.push(datagram.body);
    if group.bodies.len() < group.header.partial_count as usize {
        return (None, false);
    }

    let group = pending.take().expect("pending app fragments exist");
    let byte_len = group.bodies.iter().map(Bytes::len).sum();
    let mut body = BytesMut::with_capacity(byte_len);
    for fragment in group.bodies {
        body.extend_from_slice(&fragment);
    }

    (
        Some(AppDatagram {
            header: group.header,
            body: body.freeze(),
            received_at: datagram.received_at,
        }),
        false,
    )
}

pub fn parse_app_header(payload: &[u8]) -> Option<AppHeader> {
    if payload.len() < 24 {
        return None;
    }
    let header = AppHeader {
        app_id: read_u32_be(payload, 0)?,
        datagram_id: read_u32_be(payload, 4)?,
        message_id: read_u32_be(payload, 8)?,
        partial_index: read_u32_be(payload, 12)?,
        partial_count: read_u32_be(payload, 16)?,
        qos: read_u32_be(payload, 20)?,
    };
    is_plausible_app_header(header).then_some(header)
}

fn is_plausible_app_header(header: AppHeader) -> bool {
    header.app_id != 0
        && header.partial_index < header.partial_count.max(1)
        && (1..=128).contains(&header.partial_count)
        && header.qos <= 8
        && header.datagram_id < 1_000_000
        && header.message_id < 1_000_000
}

pub fn make_xrsp_packet(payload: &[u8], sequence: u16) -> Vec<u8> {
    make_xrsp_packet_on_topic(XRSP_TOPIC_MAGIC, sequence, payload)
}

pub fn make_xrsp_packet_on_topic(topic: u8, sequence: u16, payload: &[u8]) -> Vec<u8> {
    let padding = (4 - (payload.len() & 3)) & 3;
    let total_length = XRSP_HEADER_BYTES + payload.len() + padding;
    let mut flags = XRSP_FLAG_INTERNAL_VERSION | (u16::from(topic & 0x3F) << 8);
    if padding != 0 {
        flags |= XRSP_FLAG_PADDING;
    }
    let mut packet = Vec::with_capacity(total_length);
    packet.extend_from_slice(&flags.to_le_bytes());
    packet.extend_from_slice(&((total_length / 4 - 1) as u16).to_le_bytes());
    packet.extend_from_slice(&sequence.to_le_bytes());
    packet.extend_from_slice(&0u16.to_le_bytes());
    packet.extend_from_slice(payload);
    if padding != 0 {
        packet.resize(total_length, 0);
        packet[total_length - 1] = padding as u8;
    }
    packet
}

pub fn h264_nal_types(payload: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    let mut index = 0usize;
    while let Some(start) = find_annex_b_start(payload, index) {
        let nal_offset = if payload[start..].starts_with(&[0, 0, 1]) {
            start + 3
        } else {
            start + 4
        };
        if nal_offset < payload.len() {
            types.push(payload[nal_offset] & 0x1F);
        }
        index = nal_offset.saturating_add(1);
    }
    types
}

pub fn h264_dimensions_from_avcc(config_record: &[u8]) -> Option<(u32, u32)> {
    if config_record.len() < 8 || config_record[0] != 1 {
        return None;
    }
    let sps_count = config_record[5] & 0x1F;
    if sps_count == 0 {
        return None;
    }
    let sps_len = u16::from_be_bytes([config_record[6], config_record[7]]) as usize;
    let sps = config_record.get(8..8 + sps_len)?;
    h264_dimensions_from_sps(sps)
}

pub fn pcm_s16be_to_s16le(data: &[u8]) -> Vec<u8> {
    let even_len = data.len() & !1;
    let mut output = Vec::with_capacity(even_len);
    for chunk in data[..even_len].as_chunks::<2>().0 {
        output.push(chunk[1]);
        output.push(chunk[0]);
    }
    output
}

pub fn effective_fixed_fps(fps: u32) -> u32 {
    // TODO: this is wrong above 60 (test device seems to max out at ~63)
    match fps {
        0 => 30,
        1..=60 => fps,
        _ => 60,
    }
}

fn read_xrsp_packet(stream: &mut impl Read) -> io::Result<Option<XrspPacket>> {
    let mut header = [0u8; XRSP_HEADER_BYTES];
    if !read_exact_or_closed(stream, &mut header)? {
        return Ok(None);
    }

    let flags = u16::from_le_bytes([header[0], header[1]]);
    let length_words_minus_one = u16::from_le_bytes([header[2], header[3]]);
    let sequence = u16::from_le_bytes([header[4], header[5]]);
    let total_length = (usize::from(length_words_minus_one) + 1) * 4;
    if !(XRSP_HEADER_BYTES..=XRSP_MAX_PACKET_BYTES).contains(&total_length) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad XRSP packet length: {total_length}"),
        ));
    }

    let mut payload = vec![0u8; total_length - XRSP_HEADER_BYTES];
    if !read_exact_or_closed(stream, &mut payload)? {
        return Ok(None);
    }

    if flags & XRSP_FLAG_PADDING != 0 {
        let padding = usize::from(*payload.last().unwrap_or(&0));
        if padding == 0 || padding > payload.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "bad XRSP packet padding: {padding} for body length {}",
                    payload.len()
                ),
            ));
        }
        payload.truncate(payload.len() - padding);
    }

    let topic = ((flags >> 8) & 0x3F) as u8;
    Ok(Some(XrspPacket {
        flags,
        topic,
        sequence,
        payload: Bytes::from(payload),
    }))
}

fn read_exact_or_closed(stream: &mut impl Read, output: &mut [u8]) -> io::Result<bool> {
    let mut read = 0usize;
    while read < output.len() {
        match stream.read(&mut output[read..]) {
            Ok(0) => return Ok(false),
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

fn app_payload(app_id: u32, datagram_id: u32, message_id: u32, body: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(24 + body.len());
    for value in [app_id, datagram_id, message_id, 0, 1, 2] {
        payload.extend_from_slice(&value.to_be_bytes());
    }
    payload.extend_from_slice(body);
    payload
}

fn write_state_message(state: &mut SharedState, body: &[u8]) -> Result<()> {
    let Some(output_id) = state.output_peer_id else {
        return Err("no device connection available for host-to-device message".into());
    };
    let datagram_id = state.next_datagram_id;
    state.next_datagram_id = state.next_datagram_id.wrapping_add(1);
    let sequence = state.next_sequence;
    state.next_sequence = state.next_sequence.wrapping_add(1);

    let payload = app_payload(state.app_id, datagram_id, datagram_id, body);
    let packet = make_xrsp_packet(&payload, sequence);
    let peer = state
        .peers
        .iter_mut()
        .find(|peer| peer.id == output_id)
        .ok_or("selected output connection is no longer active")?;
    peer.socket.write_all(&packet)?;
    Ok(())
}

fn put_magic_string(output: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    output.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    output.extend_from_slice(bytes);
    let padding = (4 - (bytes.len() & 3)) & 3;
    output.resize(output.len() + padding, 0);
}

fn encode_set_property(key: &str, value: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(12 + key.len() + value.len());
    body.extend_from_slice(&MESSAGE_SET_PROPERTY.to_be_bytes());
    put_magic_string(&mut body, key);
    put_magic_string(&mut body, value);
    body
}

fn encode_set_device_eye_fov_config(inward: i32, outward: i32, up: i32, down: i32) -> Vec<u8> {
    let mut body = Vec::with_capacity(20);
    body.extend_from_slice(&MESSAGE_SET_DEVICE_EYE_FOV_CONFIG.to_be_bytes());
    for value in [inward, outward, up, down] {
        body.extend_from_slice(&value.to_be_bytes());
    }
    body
}

fn encode_start_casting(
    width: u32,
    height: u32,
    fov: f32,
    eye: u32,
    fps: u32,
    stabilization: u32,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(28);
    body.extend_from_slice(&MESSAGE_START_CASTING.to_be_bytes());
    body.extend_from_slice(&width.to_be_bytes());
    body.extend_from_slice(&height.to_be_bytes());
    body.extend_from_slice(&fov.to_be_bytes());
    body.extend_from_slice(&eye.to_be_bytes());
    body.extend_from_slice(&fps.to_be_bytes());
    body.extend_from_slice(&stabilization.to_be_bytes());
    body
}

fn encode_stop_casting() -> Vec<u8> {
    MESSAGE_STOP_CASTING.to_be_bytes().to_vec()
}

fn encode_pong(timestamp: i32) -> Vec<u8> {
    encode_i32_message(MESSAGE_PONG, timestamp)
}

fn encode_resync_frame(layer_id: i32) -> Vec<u8> {
    encode_i32_message(MESSAGE_RESYNC_FRAME, layer_id)
}

fn encode_activate_layer(layer_id: i32) -> Vec<u8> {
    encode_i32_message(MESSAGE_ACTIVATE_LAYER, layer_id)
}

fn encode_input_forwarding_state(state: i32) -> Vec<u8> {
    encode_i32_message(MESSAGE_INPUT_FORWARDING_STATE, state)
}

fn encode_set_audio_state(state: i32) -> Vec<u8> {
    encode_i32_message(MESSAGE_SET_AUDIO_STATE, state)
}

fn encode_i32_message(message_type: u32, value: i32) -> Vec<u8> {
    let mut body = Vec::with_capacity(8);
    body.extend_from_slice(&message_type.to_be_bytes());
    body.extend_from_slice(&value.to_be_bytes());
    body
}

fn h264_dimensions_from_sps(sps: &[u8]) -> Option<(u32, u32)> {
    let rbsp = h264_rbsp_from_ebsp(sps.get(1..)?);
    let mut bits = BitReader::new(&rbsp);
    let profile_idc = bits.read_bits(8)? as u8;
    bits.read_bits(8)?;
    bits.read_bits(8)?;
    bits.read_ue()?;

    let mut chroma_format_idc = 1;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = bits.read_ue()?;
        if chroma_format_idc == 3 {
            bits.read_bit()?;
        }
        bits.read_ue()?;
        bits.read_ue()?;
        bits.read_bit()?;
        if bits.read_bit()? != 0 {
            return None;
        }
    }

    bits.read_ue()?;
    let pic_order_cnt_type = bits.read_ue()?;
    if pic_order_cnt_type == 0 {
        bits.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        bits.read_bit()?;
        bits.read_se()?;
        bits.read_se()?;
        let cycle_count = bits.read_ue()?;
        for _ in 0..cycle_count {
            bits.read_se()?;
        }
    }

    bits.read_ue()?;
    bits.read_bit()?;
    let width_in_mbs = bits.read_ue()? + 1;
    let height_in_map_units = bits.read_ue()? + 1;
    let frame_mbs_only_flag = bits.read_bit()?;
    if frame_mbs_only_flag == 0 {
        bits.read_bit()?;
    }
    bits.read_bit()?;

    let mut crop_left = 0;
    let mut crop_right = 0;
    let mut crop_top = 0;
    let mut crop_bottom = 0;
    if bits.read_bit()? != 0 {
        crop_left = bits.read_ue()?;
        crop_right = bits.read_ue()?;
        crop_top = bits.read_ue()?;
        crop_bottom = bits.read_ue()?;
    }

    let width = width_in_mbs * 16;
    let height = (2 - frame_mbs_only_flag) * height_in_map_units * 16;
    let crop_unit_x = if chroma_format_idc == 0 { 1 } else { 2 };
    let crop_unit_y = match chroma_format_idc {
        0 => 2 - frame_mbs_only_flag,
        1 => 2 * (2 - frame_mbs_only_flag),
        _ => 2 - frame_mbs_only_flag,
    };

    Some((
        width.saturating_sub((crop_left + crop_right) * crop_unit_x),
        height.saturating_sub((crop_top + crop_bottom) * crop_unit_y),
    ))
}

fn h264_rbsp_from_ebsp(ebsp: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(ebsp.len());
    let mut zeros = 0u8;
    for &byte in ebsp {
        if zeros >= 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(byte);
        zeros = if byte == 0 {
            zeros.saturating_add(1)
        } else {
            0
        };
    }
    rbsp
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.bit / 8)?;
        let shift = 7 - (self.bit % 8);
        self.bit += 1;
        Some(u32::from((byte >> shift) & 1))
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = (value << 1) | self.read_bit()?;
        }
        Some(value)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zero_bits = 0;
        while self.read_bit()? == 0 {
            leading_zero_bits += 1;
            if leading_zero_bits > 31 {
                return None;
            }
        }
        let suffix = if leading_zero_bits == 0 {
            0
        } else {
            self.read_bits(leading_zero_bits)?
        };
        Some((1 << leading_zero_bits) - 1 + suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let value = self.read_ue()? as i32;
        Some(if value % 2 == 0 {
            -(value / 2)
        } else {
            (value + 1) / 2
        })
    }
}

fn find_annex_b_start(payload: &[u8], from: usize) -> Option<usize> {
    let mut index = from;
    while index + 3 <= payload.len() {
        if payload[index..].starts_with(&[0, 0, 1])
            || (index + 4 <= payload.len() && payload[index..].starts_with(&[0, 0, 0, 1]))
        {
            return Some(index);
        }
        index += 1;
    }
    None
}

async fn run_adb_setup_with_reconnect(config: &CastConfig, stop: &AtomicBool) -> Result<()> {
    match run_adb_setup(config).await {
        Ok(()) => Ok(()),
        Err(error) => {
            warn!("initial ADB setup failed: {error}; reconnecting ADB");
            reconnect_adb_and_setup(config, stop).await
        }
    }
}

async fn run_adb_recovery_with_reconnect(config: &CastConfig, stop: &AtomicBool) -> Result<()> {
    match run_adb_recovery(config).await {
        Ok(()) => Ok(()),
        Err(error) => {
            warn!("casting recovery failed: {error}; reconnecting ADB");
            reconnect_adb_and_setup(config, stop).await
        }
    }
}

async fn reconnect_adb_and_setup(config: &CastConfig, stop: &AtomicBool) -> Result<()> {
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Err(error) = adb::reconnect(&config.device).await {
            debug!("ADB reconnect failed: {error}");
        }
        info!("waiting for ADB device");
        if !adb::wait_for_device(&config.device, stop).await? {
            return Ok(());
        }
        info!("ADB device available; rebuilding casting setup");

        match run_adb_setup(config).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                if adb::device_available(&config.device).await? {
                    return Err(
                        format!("ADB setup failed while device was available: {error}").into(),
                    );
                }
                info!("device disappeared during ADB setup; waiting for it again");
            }
        }
    }
}

async fn run_adb_setup(config: &CastConfig) -> Result<()> {
    let serial = adb::shell(&config.device, &["getprop", "ro.serialno"]).await?;
    let session_id = Uuid::new_v4().to_string();
    let reconnect_delay = Duration::from_millis(500);
    let init_delay = Duration::from_secs(1);
    let fps = effective_fixed_fps(config.fps).to_string();
    let min_fps = if config.adaptively_skip_frames {
        ""
    } else {
        fps.as_str()
    };

    adb::shell_best_effort(
        &config.device,
        &[
            "am",
            "startservice",
            "-a",
            "STOP_CASTING",
            "com.oculus.metacam/com.oculus.metacam.casting.CastingService",
        ],
    )
    .await?;
    tokio::time::sleep(reconnect_delay).await;
    adb::shell_best_effort(
        &config.device,
        &[
            "am",
            "broadcast",
            "-a",
            "com.oculus.magicislandcastingservice.STOP_CASTING",
        ],
    )
    .await?;
    adb::shell_best_effort(
        &config.device,
        &[
            "am",
            "broadcast",
            "-a",
            "com.oculus.magicislandcastingservice.DISABLE_PANEL_STREAMING",
        ],
    )
    .await?;
    tokio::time::sleep(reconnect_delay).await;
    adb::shell(
        &config.device,
        &["setprop", "debug.oculus.command_line_media_capture", "true"],
    )
    .await?;
    adb::shell(
        &config.device,
        &["setprop", "debug.oculus.magic.enabled", "1"],
    )
    .await?;
    adb::shell(
        &config.device,
        &["setprop", "debug.oculus.magic.serialNumber", serial.trim()],
    )
    .await?;
    adb::shell(
        &config.device,
        &["setprop", "debug.oculus.magic.maxFps", &fps],
    )
    .await?;
    adb::shell(
        &config.device,
        &["setprop", "debug.oculus.magic.minFps", min_fps],
    )
    .await?;
    if let Err(error) = adb::remove_reverse(&config.device, config.port).await {
        debug!("casting reverse removal failed: {error}");
    }
    adb::shell(
        &config.device,
        &[
            "setprop",
            "debug.oculus.magic.port",
            &config.port.to_string(),
        ],
    )
    .await?;
    adb::reverse(&config.device, config.port).await?;
    adb::shell(
        &config.device,
        &[
            "am",
            "start-foreground-service",
            "-n",
            "com.oculus.magicislandcastingservice/.CastingService",
            "--ez",
            "use_openxr",
            "true",
        ],
    )
    .await?;
    tokio::time::sleep(init_delay).await;
    adb::shell(
        &config.device,
        &[
            "am",
            "startservice",
            "-a",
            "CONNECT_MAGIC_CASTING",
            "--es",
            "session_id",
            &session_id,
            "--es",
            "SESSION_ID",
            &session_id,
            "com.oculus.metacam/com.oculus.metacam.casting.CastingService",
        ],
    )
    .await?;
    Ok(())
}

async fn run_adb_recovery(config: &CastConfig) -> Result<()> {
    adb::shell(
        &config.device,
        &[
            "am",
            "broadcast",
            "-a",
            "com.oculus.magicisland.sdk.intent.CONNECT",
        ],
    )
    .await?;
    adb::shell(
        &config.device,
        &[
            "am",
            "start-foreground-service",
            "-n",
            "com.oculus.magicislandcastingservice/.CastingService",
            "--ez",
            "use_openxr",
            "true",
        ],
    )
    .await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    adb::shell(
        &config.device,
        &[
            "am",
            "broadcast",
            "-a",
            "com.oculus.magicislandcastingservice.CONNECT",
        ],
    )
    .await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    Ok(())
}

/// Best-effort device cleanup after a session ends: stops active casting, disables panel
/// streaming, stops the foreground service to clear any stale streamer instance, and removes
/// the `adb reverse` forward set up at session start.
async fn run_adb_teardown(config: &CastConfig) {
    for args in [
        &[
            "am",
            "broadcast",
            "-a",
            "com.oculus.magicislandcastingservice.STOP_CASTING",
        ][..],
        &[
            "am",
            "broadcast",
            "-a",
            "com.oculus.magicislandcastingservice.DISABLE_PANEL_STREAMING",
        ][..],
        &[
            "am",
            "stopservice",
            "-n",
            "com.oculus.magicislandcastingservice/.CastingService",
        ][..],
    ] {
        if let Err(error) = adb::shell_best_effort(&config.device, args).await {
            debug!(?args, "casting teardown command failed: {error}");
        }
    }
    if let Err(error) = adb::remove_reverse(&config.device, config.port).await {
        debug!("casting teardown reverse removal failed: {error}");
    }
}

pub fn read_u32_be(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_be_bytes(bytes.try_into().expect("slice length checked")))
}

pub fn read_i32_be(data: &[u8], offset: usize) -> Option<i32> {
    data.get(offset..offset + 4)
        .map(|bytes| i32::from_be_bytes(bytes.try_into().expect("slice length checked")))
}

pub fn read_i64_be(data: &[u8], offset: usize) -> Option<i64> {
    data.get(offset..offset + 8)
        .map(|bytes| i64::from_be_bytes(bytes.try_into().expect("slice length checked")))
}

pub fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("slice length checked")))
}

fn hex_head(data: &[u8]) -> String {
    data.iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("")
}

fn join_numbers(numbers: &[u8]) -> String {
    numbers
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_tracker_allows_repeated_healthy_recoveries() {
        let now = Instant::now();
        let mut tracker = RecoveryTracker::new(now, 0, 0);

        for connection in 1..=5 {
            assert_eq!(tracker.poll(now, connection, 1, connection - 1, None), None);
            assert_eq!(
                tracker.poll(now, connection, 0, connection, None),
                Some(RecoveryOutcome::Recover {
                    reason: "device stream closed".to_string(),
                    consecutive_no_video: 0,
                })
            );
            tracker.begin_attempt(now, connection, connection);
        }
    }

    #[test]
    fn recovery_tracker_stops_after_three_no_video_connections() {
        let now = Instant::now();
        let mut tracker = RecoveryTracker::new(now, 0, 0);

        for connection in 1..=2 {
            assert_eq!(
                tracker.poll(now, connection, 0, 0, None),
                Some(RecoveryOutcome::Recover {
                    reason: "device stream closed".to_string(),
                    consecutive_no_video: connection,
                })
            );
            tracker.begin_attempt(now, connection, 0);
        }
        assert_eq!(
            tracker.poll(now, 3, 0, 0, None),
            Some(RecoveryOutcome::CrashLoop {
                reason: "device stream closed".to_string()
            })
        );
    }

    #[test]
    fn recovery_tracker_counts_callback_timeouts_and_resets_after_video() {
        let now = Instant::now();
        let timeout = now + CALLBACK_TIMEOUT;
        let mut tracker = RecoveryTracker::new(now, 0, 0);

        assert_eq!(
            tracker.poll(timeout, 0, 0, 0, None),
            Some(RecoveryOutcome::Recover {
                reason: format!(
                    "device did not open a stream connection within {:?}",
                    CALLBACK_TIMEOUT
                ),
                consecutive_no_video: 1,
            })
        );
        tracker.begin_attempt(timeout, 0, 0);
        assert_eq!(tracker.poll(timeout, 1, 1, 1, None), None);
        assert_eq!(tracker.consecutive_no_video, 0);
    }

    #[test]
    fn recovery_tracker_recovers_on_video_stall() {
        let now = Instant::now();
        let mut tracker = RecoveryTracker::new(now, 0, 0);

        // Video is flowing on an open connection.
        assert_eq!(tracker.poll(now, 1, 1, 10, Some(now)), None);
        // Video arrived within the stall window.
        assert_eq!(
            tracker.poll(
                now + VIDEO_STALL_TIMEOUT,
                1,
                1,
                20,
                Some(now + VIDEO_STALL_TIMEOUT)
            ),
            None
        );
        // No new video for the whole stall window while the connection stays open.
        assert_eq!(
            tracker.poll(
                now + VIDEO_STALL_TIMEOUT * 2,
                1,
                1,
                20,
                Some(now + VIDEO_STALL_TIMEOUT)
            ),
            Some(RecoveryOutcome::Recover {
                reason: format!("no video for {:?}", VIDEO_STALL_TIMEOUT),
                consecutive_no_video: 0,
            })
        );

        // A new attempt disarms the watchdog until it produces video again.
        tracker.begin_attempt(now + VIDEO_STALL_TIMEOUT * 2, 1, 20);
        assert_eq!(
            tracker.poll(
                now + VIDEO_STALL_TIMEOUT * 3,
                1,
                1,
                20,
                Some(now + VIDEO_STALL_TIMEOUT)
            ),
            None
        );
    }

    #[test]
    fn recovery_tracker_stall_watchdog_waits_for_first_video() {
        let now = Instant::now();
        let mut tracker = RecoveryTracker::new(now, 0, 0);

        // Connected but no video yet; an old timestamp must not trigger the watchdog.
        assert_eq!(
            tracker.poll(now + VIDEO_STALL_TIMEOUT * 2, 1, 1, 0, Some(now)),
            None
        );
        assert_eq!(
            tracker.poll(now + VIDEO_STALL_TIMEOUT * 2, 1, 1, 0, None),
            None
        );
    }

    #[test]
    fn resync_frame_message_contains_type_and_layer() {
        assert_eq!(encode_resync_frame(7), [0, 0, 0, 101, 0, 0, 0, 7]);
    }

    #[test]
    fn app_header_parses_big_endian() {
        let mut payload = Vec::new();
        for value in [7u32, 1, 2, 0, 1, 2] {
            payload.extend_from_slice(&value.to_be_bytes());
        }
        let header = parse_app_header(&payload).expect("header");
        assert_eq!(header.app_id, 7);
        assert_eq!(header.datagram_id, 1);
        assert_eq!(header.message_id, 2);
    }

    #[test]
    fn xrsp_packet_round_trip_header() {
        let packet = make_xrsp_packet(b"abcde", 42);
        assert_eq!(u16::from_le_bytes([packet[0], packet[1]]), 0x0218);
        assert_eq!(u16::from_le_bytes([packet[4], packet[5]]), 42);
        assert_eq!(packet.len() % 4, 0);
        assert_eq!(&packet[8..13], b"abcde");
        assert_eq!(packet.last().copied(), Some(3));

        let mut cursor = std::io::Cursor::new(&packet);
        let decoded = read_xrsp_packet(&mut cursor)
            .expect("read padded packet")
            .expect("packet present");
        assert_eq!(decoded.topic, XRSP_TOPIC_MAGIC);
        assert_eq!(decoded.sequence, 42);
        assert_eq!(&decoded.payload[..], b"abcde");
    }

    #[test]
    fn xrsp_unpadded_packet_clears_padding_flag() {
        let packet = make_xrsp_packet(b"abcd", 7);
        assert_eq!(u16::from_le_bytes([packet[0], packet[1]]), 0x0210);
        assert_eq!(packet.len(), 12);

        let mut cursor = std::io::Cursor::new(&packet);
        let decoded = read_xrsp_packet(&mut cursor)
            .expect("read aligned packet")
            .expect("packet present");
        assert_eq!(decoded.topic, XRSP_TOPIC_MAGIC);
        assert_eq!(decoded.sequence, 7);
        assert_eq!(&decoded.payload[..], b"abcd");
    }

    #[test]
    fn xrsp_rejects_invalid_padding_length() {
        let mut packet = make_xrsp_packet(b"abc", 1);
        *packet.last_mut().unwrap() = 0;
        let mut cursor = std::io::Cursor::new(&packet);
        assert!(read_xrsp_packet(&mut cursor).is_err());

        *packet.last_mut().unwrap() = 9;
        let mut cursor = std::io::Cursor::new(&packet);
        assert!(read_xrsp_packet(&mut cursor).is_err());
    }

    #[test]
    fn set_property_encodes_four_byte_aligned_strings() {
        let encoded = encode_set_property("debug.oculus.magic.maxHeight", "2208");
        assert_eq!(read_u32_be(&encoded, 0), Some(MESSAGE_SET_PROPERTY));
        // Key length = 28 (already 4-byte aligned): 4 + 28 = 32 bytes.
        assert_eq!(read_u32_be(&encoded, 4), Some(28));
        assert_eq!(&encoded[8..36], b"debug.oculus.magic.maxHeight");
        // Value length = 4: 4 + 4 = 8 bytes.
        assert_eq!(read_u32_be(&encoded, 36), Some(4));
        assert_eq!(&encoded[40..44], b"2208");
        assert_eq!(encoded.len(), 44);

        let unaligned = encode_set_property("abc", "1");
        assert_eq!(unaligned.len() % 4, 0);
        assert_eq!(read_u32_be(&unaligned, 4), Some(3));
        assert_eq!(&unaligned[8..12], b"abc\0");
        assert_eq!(read_u32_be(&unaligned, 12), Some(1));
        assert_eq!(&unaligned[16..20], b"1\0\0\0");
    }

    #[test]
    fn channel_switches_writer_when_device_transmits_on_first_socket() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind listener");
        let addr = listener.local_addr().expect("local addr");

        let _device_tx = TcpStream::connect(addr).expect("connect first socket");
        let (server_first, _) = listener.accept().expect("accept first socket");
        let mut device_rx = TcpStream::connect(addr).expect("connect second socket");
        let (server_second, _) = listener.accept().expect("accept second socket");

        let channel = SessionChannel::new();
        channel.register_peer(1, "conn1".to_string(), server_first);
        channel.register_peer(2, "conn2".to_string(), server_second);

        // Device transmits on conn1, so host messages must go out on conn2.
        channel.mark_incoming(1);
        channel
            .send_message(&AtomicBool::new(false), &encode_pong(123))
            .expect("send message on swapped socket");

        let packet = read_xrsp_packet(&mut device_rx)
            .expect("read host packet")
            .expect("packet received");
        assert_eq!(packet.topic, XRSP_TOPIC_MAGIC);
        assert_eq!(&packet.payload[24..], &encode_pong(123)[..]);
    }

    #[test]
    fn channel_waits_for_second_socket_when_first_is_incoming() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind listener");
        let addr = listener.local_addr().expect("local addr");

        let _device_tx = TcpStream::connect(addr).expect("connect first socket");
        let (server_first, _) = listener.accept().expect("accept first socket");

        let channel = Arc::new(SessionChannel::new());
        channel.register_peer(1, "conn1".to_string(), server_first);
        channel.mark_incoming(1);

        let register_channel = channel.clone();
        let connector = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            let device_rx = TcpStream::connect(addr).expect("connect second socket");
            let (server_second, _) = listener.accept().expect("accept second socket");
            register_channel.register_peer(2, "conn2".to_string(), server_second);
            device_rx
        });

        channel
            .send_message(&AtomicBool::new(false), &encode_stop_casting())
            .expect("wait for second socket and send");
        let mut device_rx = connector.join().expect("join connector");
        let packet = read_xrsp_packet(&mut device_rx)
            .expect("read host packet")
            .expect("packet received");
        assert_eq!(&packet.payload[24..], &encode_stop_casting()[..]);
    }

    #[test]
    fn handshake_layer_activation_and_device_stop_use_protocol_fields() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let mut device_rx = TcpStream::connect(addr).expect("connect reader");
        let (server_rx_peer, _) = listener.accept().expect("accept reader");
        let _device_tx = TcpStream::connect(addr).expect("connect writer");
        let (server_tx_peer, _) = listener.accept().expect("accept writer");

        let stop = Arc::new(AtomicBool::new(false));
        let (event_tx, _event_rx) = mpsc::channel();
        let (session_tx, _session_rx) = mpsc::channel();
        let session = LiveSession::new(
            CastConfig {
                device: adb::test_device(),
                fps: 60,
                width: 2064,
                height: 2208,
                audio: true,
                adaptively_skip_frames: false,
                port: 0,
            },
            stop.clone(),
            event_tx,
            session_tx,
        );
        session
            .channel
            .register_peer(1, "conn1".to_string(), server_rx_peer);
        session
            .channel
            .register_peer(2, "conn2".to_string(), server_tx_peer);
        session.channel.mark_incoming(2);

        let make_datagram = |body: Vec<u8>| AppDatagram {
            header: AppHeader {
                app_id: 0x1234_5678,
                datagram_id: 1,
                message_id: 1,
                partial_index: 0,
                partial_count: 1,
                qos: 2,
            },
            body: Bytes::from(body),
            received_at: Instant::now(),
        };

        // 1. Handshake triggers SetDeviceEyeFovConfig + maxWidth/maxHeight SetProperty + StartCasting.
        let mut handshake = MESSAGE_HANDSHAKE.to_be_bytes().to_vec();
        handshake.extend_from_slice(&1i32.to_be_bytes());
        put_magic_string(&mut handshake, "tcpclient,localhost,4445");
        session.handle_datagram("conn2", make_datagram(handshake));

        let mut startup_types = Vec::new();
        for _ in 0..4 {
            let pkt = read_xrsp_packet(&mut device_rx).unwrap().unwrap();
            startup_types.push(read_u32_be(&pkt.payload, 24).unwrap());
        }
        assert_eq!(
            startup_types,
            vec![
                MESSAGE_SET_DEVICE_EYE_FOV_CONFIG,
                MESSAGE_SET_PROPERTY,
                MESSAGE_SET_PROPERTY,
                MESSAGE_START_CASTING,
            ]
        );

        // 2. LayerConfiguration activates and syncs the advertised layer_id.
        let mut layer_cfg = MESSAGE_LAYER_CONFIGURATION.to_be_bytes().to_vec();
        layer_cfg.extend_from_slice(&7i32.to_be_bytes());
        layer_cfg.extend_from_slice(&2064i32.to_be_bytes());
        layer_cfg.extend_from_slice(&2208i32.to_be_bytes());
        session.handle_datagram("conn2", make_datagram(layer_cfg));

        let mut layer_msgs = Vec::new();
        for _ in 0..6 {
            let pkt = read_xrsp_packet(&mut device_rx).unwrap().unwrap();
            let msg_type = read_u32_be(&pkt.payload, 24).unwrap();
            let arg = read_i32_be(&pkt.payload, 28).unwrap();
            layer_msgs.push((msg_type, arg));
        }
        assert_eq!(
            layer_msgs,
            vec![
                (MESSAGE_RESYNC_FRAME, 7),
                (MESSAGE_INPUT_FORWARDING_STATE, 0),
                (MESSAGE_SET_AUDIO_STATE, 1),
                (MESSAGE_RESYNC_FRAME, 7),
                (MESSAGE_ACTIVATE_LAYER, 7),
                (MESSAGE_RESYNC_FRAME, 7),
            ]
        );

        // 3. DestroyLayer clears active layer when matching.
        session.handle_datagram(
            "conn2",
            make_datagram(encode_i32_message(MESSAGE_DESTROY_LAYER, 7)),
        );
        assert_eq!(session.channel.state.lock().unwrap().active_layer_id, None);

        // 4. Device StopCasting stops the session cleanly.
        session.handle_datagram("conn2", make_datagram(encode_stop_casting()));
        assert!(session.channel.is_device_stopped());
        assert!(stop.load(Ordering::SeqCst));
    }

    #[test]
    fn partials_reassemble_body_after_header_packet() {
        let mut header_payload = Vec::new();
        for value in [7u32, 1, 1, 0, 1, 2] {
            header_payload.extend_from_slice(&value.to_be_bytes());
        }
        let partials = vec![
            XrspPacket {
                flags: 0x0210,
                topic: XRSP_TOPIC_MAGIC,
                sequence: 0,
                payload: Bytes::from(header_payload),
            },
            XrspPacket {
                flags: 0x0210,
                topic: XRSP_TOPIC_MAGIC,
                sequence: 1,
                payload: Bytes::from_static(b"hello"),
            },
            XrspPacket {
                flags: 0x0210,
                topic: XRSP_TOPIC_MAGIC,
                sequence: 2,
                payload: Bytes::from_static(b" world"),
            },
        ];
        let datagram = datagram_from_partials(partials).expect("datagram");
        assert_eq!(&datagram.body[..], b"hello world");
    }

    #[test]
    fn app_fragments_reassemble_large_video_message() {
        let first = AppDatagram {
            header: AppHeader {
                app_id: 7,
                datagram_id: 10,
                message_id: 20,
                partial_index: 0,
                partial_count: 2,
                qos: 2,
            },
            body: Bytes::from_static(b"\x00\x00\x00\x64video-prefix"),
            received_at: Instant::now(),
        };
        let second = AppDatagram {
            header: AppHeader {
                app_id: 7,
                datagram_id: 11,
                message_id: 20,
                partial_index: 1,
                partial_count: 2,
                qos: 2,
            },
            body: Bytes::from_static(b"-continuation"),
            received_at: Instant::now(),
        };
        let mut pending = None;

        assert_eq!(reassemble_app_fragment(first, &mut pending), (None, false));
        let (datagram, dropped) = reassemble_app_fragment(second, &mut pending);
        assert!(!dropped);
        let datagram = datagram.expect("complete app datagram");

        assert_eq!(datagram.header.message_id, 20);
        assert_eq!(
            &datagram.body[..],
            b"\x00\x00\x00\x64video-prefix-continuation"
        );
    }

    #[test]
    fn app_fragments_report_incomplete_groups() {
        let make = |message_id, partial_index, partial_count| AppDatagram {
            header: AppHeader {
                app_id: 7,
                datagram_id: 1,
                message_id,
                partial_index,
                partial_count,
                qos: 2,
            },
            body: Bytes::from_static(b"part"),
            received_at: Instant::now(),
        };

        let mut pending = None;
        // Missing fragment 0.
        assert_eq!(
            reassemble_app_fragment(make(1, 1, 2), &mut pending),
            (None, true)
        );
        // Start fragment 0, then abandon it when a single-part message arrives.
        assert_eq!(
            reassemble_app_fragment(make(2, 0, 2), &mut pending),
            (None, false)
        );
        let (completed, dropped) = reassemble_app_fragment(make(3, 0, 1), &mut pending);
        assert!(dropped);
        assert!(completed.is_some());

        // Start fragment 0, then lose fragment 1 and receive fragment 0 of next message.
        assert_eq!(
            reassemble_app_fragment(make(4, 0, 2), &mut pending),
            (None, false)
        );
        assert_eq!(
            reassemble_app_fragment(make(5, 0, 2), &mut pending),
            (None, true)
        );
    }

    #[test]
    fn finds_h264_nal_types() {
        let payload = b"\x00\x00\x00\x01\x67abc\x00\x00\x01\x65def";
        assert_eq!(h264_nal_types(payload), vec![7, 5]);
    }

    #[test]
    fn swaps_pcm_s16be_to_s16le() {
        assert_eq!(
            pcm_s16be_to_s16le(&[0x12, 0x34, 0xab, 0xcd]),
            vec![0x34, 0x12, 0xcd, 0xab]
        );
        assert_eq!(pcm_s16be_to_s16le(&[0x12]), Vec::<u8>::new());
    }

    #[test]
    fn fixed_fps_policy_matches_plan() {
        assert_eq!(effective_fixed_fps(0), 30);
        assert_eq!(effective_fixed_fps(45), 45);
        assert_eq!(effective_fixed_fps(90), 60);
    }
}
