//! Native networked Play. A host slot keeps the filtered replica and runs
//! character physics. The peer runs the actual client VM and viewport.
//! The transport is opt-in. Local Play never creates a socket or codec.
use super::*;
use crate::play_link::{Link, Listener};
use rustudio_engine::anim_replicate::{collect_client_tracks, ClientTrackSnap, SLOTS};
use rustudio_core::time::{Duration, Instant};
use rustudio_engine::runtime::RemoteMsg;
use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
#[path = "play_network_bodies.rs"]
mod bodies;
#[path = "play_network_input.rs"]
pub(super) mod input;
#[path = "play_network_prediction.rs"]
mod sync;
#[path = "play_network_streams.rs"]
mod streams;
#[path = "play_network_simulation.rs"]
mod simulation;
#[path = "play_wire.rs"]
pub(super) mod wire;
use wire::{decode, decode_within, encode, Call, CallKind, Motion, ToHost, Update};

/// Largest frame a guest may send, compressed or not; a compressed one may
/// not expand past `MAX_GUEST_FRAME_BYTES`.
const MAX_GUEST_PACKET_BYTES: usize = 1024 * 1024;
const MAX_GUEST_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Server time a chunked join may spend encoding its frames each tick.
const JOIN_TICK_BUDGET: Duration = Duration::from_millis(4);
/// Reliable queue slots a chunked join leaves free on its link.
const JOIN_MIN_FREE_SLOTS: usize = 64;

pub(crate) enum Network {
    Host(Listener, Vec<Peer>),
    Guest(Guest),
}

pub(super) enum HostMsg {
    /// Direct in-process join handoff: transfers a COW-cloned filtered replica
    /// `Document` without serializing or walking 500k instances into `Change`s.
    WelcomeDoc {
        doc: Document,
        player: Ref,
        update: Box<Update>,
    },
    Update(Box<Update>),
}

/// Coalesced lock-free wake trigger shared between `PeerLink::Local` and
/// `GuestLink::Local` so the server wakes a sleeping `LocalClientWorker`
/// thread immediately when `send_update` or `send_welcome_doc` enqueues work.
pub(crate) struct LocalWake {
    pending: AtomicBool,
    callback: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl LocalWake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: AtomicBool::new(false),
            callback: std::sync::OnceLock::new(),
        })
    }

    pub(crate) fn bind(&self, cb: impl Fn() + Send + Sync + 'static) {
        let _ = self.callback.set(Box::new(cb));
        if self.pending.load(Ordering::Acquire) {
            if let Some(f) = self.callback.get() {
                f();
            }
        }
    }

    fn notify(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            if let Some(f) = self.callback.get() {
                f();
            }
        }
    }

    pub(crate) fn clear(&self) {
        self.pending.store(false, Ordering::Release);
    }
}

pub(crate) enum PeerLink {
    Quic(Link),
    Local {
        tx: std::sync::mpsc::Sender<HostMsg>,
        rx: std::sync::mpsc::Receiver<ToHost>,
        wake: Arc<LocalWake>,
    },
}

pub(crate) enum GuestLink {
    Quic(Link),
    Local {
        tx: std::sync::mpsc::Sender<ToHost>,
        rx: std::sync::mpsc::Receiver<HostMsg>,
        wake: Arc<LocalWake>,
    },
}

/// Creates a paired in-process host/guest transport moving `HostMsg` and
/// `ToHost` directly across channels without serialization or sockets.
pub(crate) fn local_pair() -> (PeerLink, GuestLink) {
    let (h2g_tx, h2g_rx) = std::sync::mpsc::channel();
    let (g2h_tx, g2h_rx) = std::sync::mpsc::channel();
    let wake = LocalWake::new();
    (
        PeerLink::Local { tx: h2g_tx, rx: g2h_rx, wake: Arc::clone(&wake) },
        GuestLink::Local { tx: g2h_tx, rx: h2g_rx, wake },
    )
}

impl PeerLink {
    fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    fn rtt(&self) -> std::time::Duration {
        match self {
            Self::Quic(link) => link.rtt(),
            Self::Local { .. } => std::time::Duration::ZERO,
        }
    }

    fn send_welcome_doc(&self, doc: Document, player: Ref, update: Update) -> Result<(), String> {
        match self {
            Self::Local { tx, wake, .. } => {
                tx.send(HostMsg::WelcomeDoc {
                    doc,
                    player,
                    update: Box::new(update),
                })
                .map_err(|_| "Play client disconnected".to_string())?;
                wake.notify();
                Ok(())
            }
            Self::Quic(_) => Err("WelcomeDoc is only supported on local transport".into()),
        }
    }

    /// Free reliable queue slots and bytes; local links never fill.
    fn reliable_headroom(&self) -> (usize, usize) {
        match self {
            Self::Quic(link) => link.reliable_headroom(),
            Self::Local { .. } => (usize::MAX, usize::MAX),
        }
    }

    fn send_update(&self, update: Update) -> Result<(), String> {
        match self {
            Self::Quic(link) => send_update(link, update),
            Self::Local { tx, wake, .. } => {
                if update_is_empty(&update) {
                    return Ok(());
                }
                tx.send(HostMsg::Update(Box::new(update)))
                    .map_err(|_| "Play client disconnected".to_string())?;
                wake.notify();
                Ok(())
            }
        }
    }

    fn send_frame(&self, frame: Vec<u8>) -> Result<(), String> {
        match self {
            Self::Quic(link) => link.send(frame, false),
            Self::Local { .. } => Err("Encoded frames are only sent on network links".into()),
        }
    }

    fn recv(&self, joined: bool) -> Result<Option<(ToHost, usize)>, String> {
        match self {
            Self::Quic(link) => {
                let Some(data) = link.recv()? else { return Ok(None) };
                if !joined || data.len() > MAX_GUEST_PACKET_BYTES {
                    return Err("invalid client packet".into());
                }
                let bytes = data.len();
                let msg = decode_within::<ToHost>(&data, MAX_GUEST_FRAME_BYTES)?;
                Ok(Some((msg, bytes)))
            }
            Self::Local { rx, .. } => match rx.try_recv() {
                Ok(msg) => {
                    if !joined {
                        return Err("invalid client packet".into());
                    }
                    Ok(Some((msg, 0)))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("Play client disconnected".into())
                }
            },
        }
    }
}

impl GuestLink {
    pub(crate) fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    pub(crate) fn wake_handle(&self) -> Option<Arc<LocalWake>> {
        match self {
            Self::Local { wake, .. } => Some(Arc::clone(wake)),
            Self::Quic(_) => None,
        }
    }

    pub(super) fn send(&self, msg: ToHost, unreliable: bool) -> Result<(), String> {
        match self {
            Self::Quic(link) => link.send(encode(&msg)?, unreliable),
            Self::Local { tx, .. } => tx
                .send(msg)
                .map_err(|_| "Play host disconnected".to_string()),
        }
    }

    fn recv(&self) -> Result<Option<HostMsg>, String> {
        match self {
            Self::Quic(link) => match link.recv()? {
                Some(buf) => Ok(Some(HostMsg::Update(Box::new(decode::<Update>(&buf)?)))),
                None => Ok(None),
            },
            Self::Local { rx, .. } => match rx.try_recv() {
                Ok(msg) => Ok(Some(msg)),
                Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("Play host disconnected".into())
                }
            },
        }
    }
}

pub(crate) struct Peer {
    simulation: simulation::Host,
    next_ping: f64,
    id: u64,
    bodies: bodies::Host,
    link: PeerLink,
    publisher: wire::Publisher,
    targets: sync::Targets,
    sent_fields: HashMap<Ref, usize>,
    joined: bool,
    invokes: HashSet<u64>,
    streams: Vec<(u64, Arc<AtomicBool>)>,
    /// A large place's join snapshot on its way over the network.
    join_stream: Option<ChunkedJoin>,
    /// Most snapshot frames a chunked join sends in one tick.
    join_frames_per_tick: usize,
    /// ControlState schemas taken while a chunked join was on its way: they
    /// go with the first update after it.
    deferred_schemas: input::Schemas,
}

/// A large place's join snapshot crossing in several frames. The snapshot
/// is a frozen copy-on-write copy of the replica taken when the join began;
/// the publisher was seeded from it then, so whatever the replica does
/// meanwhile stays in its journal and follows the last frame as ordinary
/// changes, as do the calls, scripts and signals held back until then.
struct ChunkedJoin {
    snapshot: Document,
    /// The snapshot's instances still to send, parents before children.
    pending: std::collections::VecDeque<Ref>,
    title: String,
    player: Ref,
    sent_header: bool,
    /// An encoded frame waiting for room on the link, and whether more follow.
    frame: Option<(Vec<u8>, bool)>,
}

impl ChunkedJoin {
    fn new(snapshot: Document, player: Ref) -> Self {
        let pending = snapshot.dom.descendants().map(|i| i.referent()).collect();
        let title = snapshot.title.clone();
        Self { snapshot, pending, title, player, sent_header: false, frame: None }
    }

    /// Sends the next frames within this tick's budget and the link's room.
    /// Returns true once the last frame is on its way.
    fn pump(&mut self, publisher: &mut wire::Publisher, link: &PeerLink, max_frames: usize) -> Result<bool, String> {
        let started = Instant::now();
        let mut sent = 0;
        loop {
            if self.frame.is_none() {
                let changes = publisher.snapshot_chunk(
                    &self.snapshot,
                    &mut self.pending,
                    wire::JOIN_CHUNK_INSTANCES,
                    wire::JOIN_CHUNK_MAX_PLAIN_BYTES,
                );
                let more = !self.pending.is_empty();
                let mut update = Update::empty();
                if !self.sent_header {
                    self.sent_header = true;
                    update.welcome = Some((self.title.clone(), self.player));
                }
                update.welcome_more = more;
                update.changes = changes;
                self.frame = Some((encode(&update)?, more));
            }
            let (slots, bytes) = link.reliable_headroom();
            let fits = self.frame.as_ref().is_some_and(|(frame, _)| frame.len() <= bytes);
            if slots < JOIN_MIN_FREE_SLOTS || !fits {
                return Ok(false);
            }
            let (frame, more) = self.frame.take().expect("encoded join frame");
            link.send_frame(frame)?;
            sent += 1;
            if !more {
                return Ok(true);
            }
            if sent >= max_frames || started.elapsed() >= JOIN_TICK_BUDGET {
                return Ok(false);
            }
        }
    }
}

impl Peer {
    pub(crate) fn new_local(id: u64, link: PeerLink) -> Self {
        Self::new(id, link)
    }

    fn new(id: u64, link: PeerLink) -> Self {
        Self {
            next_ping: 0.0,
            simulation: Default::default(),
            id,
            bodies: Default::default(),
            link,
            publisher: Default::default(),
            targets: Default::default(),
            sent_fields: HashMap::new(),
            joined: false,
            invokes: HashSet::new(),
            streams: Vec::new(),
            join_stream: None,
            join_frames_per_tick: usize::MAX,
            deferred_schemas: Vec::new(),
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

pub(crate) struct Guest {
    simulation: simulation::Guest,
    link: GuestLink,
    bodies: bodies::Guest,
    terrain: wire::TerrainMirror,
    tracks: Option<(Ref, Vec<ClientTrackSnap>)>,
    camera_subject: Option<Ref>,
    targets: sync::Targets,
    streams: streams::Requests,
    memory_check_at: f64,
    low_memory: bool,
    client_tag: Option<String>,
    /// A chunked join snapshot arriving (the joining player and the DOM so far).
    bootstrap: Option<(Ref, wire::BootstrapAcc)>,
    /// The mirror's collider world was built. The guest neither simulates
    /// the server's world nor its character, so the world is only needed
    /// once a delegated body or a client-owned part needs neighbouring
    /// colliders (`ensure_physics`).
    physics_ready: bool,
    /// Last steady-state `CharacterState` sent to host (diff-gating).
    last_char_state: Option<wire::CharacterState>,
    /// Last `ClientLinkSync` sent to host (diff-gating).
    last_link_sync: Option<rustudio_physics::physics::ClientLinkSync>,
    /// Replicated wire `Ref`s currently hidden outside Workspace on client.
    link_hidden: rustc_hash::FxHashMap<Ref, Ref>,
    /// Replicated wire `Ref`s currently `CanCollide=false` on client while colliding on mirror.
    link_nocollide: rustc_hash::FxHashSet<Ref>,
    /// Whether `Reader::ClientPhysics` marks have been initialized on the client doc.
    link_scanned: bool,
    /// Last replicated `Tool` observed parented under `LocalPlayer.Character`
    /// on this guest (drives client `Equipped` / `Unequipped` signals).
    guest_equipped_tool: Option<Ref>,
    /// Signed-in avatar forwarded for local Play Solo client threads.
    local_avatar: Option<rustudio_engine::avatar::AvatarLook>,
}

impl Guest {
    pub(crate) fn new_local(
        link: GuestLink,
        client_tag: String,
        avatar: Option<rustudio_engine::avatar::AvatarLook>,
    ) -> Self {
        let mut g = Self::new(link, Some(client_tag));
        g.local_avatar = avatar;
        g
    }

    fn new(link: GuestLink, client_tag: Option<String>) -> Self {
        Self {
            simulation: Default::default(),
            link,
            bodies: Default::default(),
            terrain: Default::default(),
            tracks: None,
            targets: Default::default(),
            camera_subject: None,
            memory_check_at: 0.0,
            low_memory: false,
            streams: streams::Requests::default(),
            client_tag,
            bootstrap: None,
            physics_ready: false,
            last_char_state: None,
            last_link_sync: None,
            link_hidden: Default::default(),
            link_nocollide: Default::default(),
            link_scanned: false,
            guest_equipped_tool: None,
            local_avatar: None,
        }
    }

    /// Builds the mirror's collider world the first time it is needed (a
    /// delegated body, or a client-owned part that queries its neighbours).
    /// The mirror is in front (`server_front`).
    fn ensure_physics(&mut self, game: &mut Game) {
        if self.physics_ready {
            return;
        }
        let Some(s) = game.play.as_mut() else { return };
        let needed = self.bodies.needs_world()
            || s.other_doc
                .as_mut()
                .is_some_and(|cd| s.client_sim.needs_world(&game.doc, cd, &s.map.c2s, &[]));
        if !needed {
            return;
        }
        let _scope = rustudio_core::bench::scope("guest_physics_build");
        s.physics = PlayPhysics(Some(Box::new(Physics::new(&mut game.doc))));
        self.physics_ready = true;
    }
}

impl Network {
    pub fn host(addr: SocketAddr, invite_file: &std::path::Path) -> Result<Self, String> {
        use std::io::Write;
        let listener = Listener::bind(addr)?;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(invite_file)
            .map_err(|e| format!("Create a new Play invite file: {e}"))?;
        writeln!(file, "{}", listener.invite()).map_err(|e| e.to_string())?;
        eprintln!("Play server listening on {}", listener.addr());
        Ok(Self::Host(listener, Vec::new()))
    }

    pub fn connect(addr: SocketAddr, invite: &str) -> Result<Self, String> {
        let link = Link::connect(addr, invite.trim())?;
        Ok(Self::Guest(Guest::new(GuestLink::Quic(link), None)))
    }

    pub fn tick(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        ctx: &egui::Context,
        dt: f32,
        shift: bool,
    ) -> Result<(), String> {
        match self {
            Network::Host(listener, peers) => {
                if game.play.is_none() {
                    game.start_play_multi(0, host, false, None);
                    if game.play.is_none() {
                        return Err("Unable to start Play server".into());
                    }
                }
                // Slot numbers shift on disconnect. Resolve by session ID,
                // never by a user ID or player supplied by a client.
                if let Some(link) = listener.accept() {
                    if let Some(slot) = game.add_play_slot(host, true) {
                        let id = game.play.as_ref().unwrap().client_ids[slot];
                        peers.push(Peer::new(id, PeerLink::Quic(link)));
                    }
                }
                for publish in [false, true] {
                    if publish {
                        game.play_tick(ctx, dt, host, true, shift);
                    }
                    if !peers.is_empty() && (publish || game.has_pending_play_physics()) {
                        game.wait_for_play_physics();
                    }
                    peers.retain_mut(|peer| {
                        let Some(slot) = game
                            .play
                            .as_ref()
                            .and_then(|p| p.client_ids.iter().position(|&id| id == peer.id))
                        else {
                            if let Some(s) = game.play.as_mut() {
                                peer.bodies.release(s);
                            }
                            return false;
                        };
                        game.server_front();
                        game.swap_client(slot);
                        let result = if publish {
                            let schemas = input::schemas(game, &mut peer.sent_fields);
                            let ack = peer.targets.capture(game);
                            peer.publish(game.play.as_mut().unwrap(), schemas, ack)
                        } else {
                            let mut actions = Vec::new();
                            let r = {
                                let server_doc = &game.doc;
                                peer.receive(game.play.as_mut().unwrap(), server_doc, &mut actions)
                            };
                            if r.is_ok() && !actions.is_empty() {
                                game.apply_peer_actions(actions);
                            }
                            r
                        };
                        game.shown_front();
                        if let Err(e) = result {
                            game.info(format!("Play peer {} left ({e})", peer.id));
                            if let Some(s) = game.play.as_mut() {
                                peer.bodies.release(s);
                                if s.client_count <= 1 {
                                    s.physics.clear_remote_client_link();
                                }
                            }
                            game.remove_play_client(slot, host);
                            return false;
                        }
                        true
                    });
                }
                Ok(())
            }
            Network::Guest(guest) => guest.tick(game, host, ctx, dt, shift),
        }
    }
}

fn update_is_empty(update: &Update) -> bool {
    update.welcome.is_none()
        && !update.persistent_loaded
        && update.rtt.is_none()
        && update.simulation.is_none()
        && update.lifecycle.is_empty()
        && update.bodies.is_empty()
        && update.ack.is_none()
        && update.changes.is_empty()
        && update.calls.is_empty()
        && update.scripts.is_empty()
        && update.streamed.is_empty()
        && update.schemas.is_empty()
}

fn send_update(link: &Link, mut update: Update) -> Result<(), String> {
    // Unreliable signals bypass the ordered stream. The initial snapshot
    // always travels reliably, before peers can address its instances.
        if update.welcome.is_none() {
            for call in update.calls.extract_if(.., |c| matches!(c.kind, CallKind::Unreliable)) {
                let mut frame = Update::empty();
                frame.calls.push(call);
                link.send(encode(&frame)?, true)?;
            }
        if update_is_empty(&update) {
            return Ok(());
        }
    }
    link.send(encode(&update)?, false)
}

/// Receives inbound guest packets on the host for all in-process local peers.
pub(crate) fn receive_local_peers(game: &mut Game, peers: &mut Vec<Peer>, host: &mut dyn GameHost) {
    if peers.is_empty() {
        return;
    }
    if game.has_pending_play_physics() {
        game.wait_for_play_physics();
    }
    peers.retain_mut(|peer| {
        let Some(slot) = game
            .play
            .as_ref()
            .and_then(|p| p.client_ids.iter().position(|&id| id == peer.id))
        else {
            if let Some(s) = game.play.as_mut() {
                peer.bodies.release(s);
            }
            return false;
        };
        game.server_front();
        game.swap_client(slot);
        let mut actions = Vec::new();
        let result = {
            let server_doc = &game.doc;
            peer.receive(game.play.as_mut().unwrap(), server_doc, &mut actions)
        };
        if result.is_ok() && !actions.is_empty() {
            game.apply_peer_actions(actions);
        }
        game.shown_front();
        if let Err(e) = result {
            game.info(format!("Play peer {} left ({e})", peer.id));
            if let Some(s) = game.play.as_mut() {
                peer.bodies.release(s);
                if s.client_count <= 1 {
                    s.physics.clear_remote_client_link();
                }
            }
            game.remove_play_client(slot, host);
            return false;
        }
        true
    });
}

/// Publishes replicated deltas from the host to all in-process local peers.
pub(crate) fn publish_local_peers(game: &mut Game, peers: &mut Vec<Peer>, host: &mut dyn GameHost) {
    if peers.is_empty() {
        return;
    }
    if game.has_pending_play_physics() {
        game.wait_for_play_physics();
    }
    peers.retain_mut(|peer| {
        let Some(slot) = game
            .play
            .as_ref()
            .and_then(|p| p.client_ids.iter().position(|&id| id == peer.id))
        else {
            if let Some(s) = game.play.as_mut() {
                peer.bodies.release(s);
            }
            return false;
        };
        game.server_front();
        game.swap_client(slot);
        let schemas = input::schemas(game, &mut peer.sent_fields);
        let ack = peer.targets.capture(game);
        let result = peer.publish(game.play.as_mut().unwrap(), schemas, ack);
        game.shown_front();
        if let Err(e) = result {
            game.info(format!("Play peer {} left ({e})", peer.id));
            if let Some(s) = game.play.as_mut() {
                peer.bodies.release(s);
            }
            game.remove_play_client(slot, host);
            return false;
        }
        true
    });
}

/// These engine requests use the event queue but have no RemoteEvent
/// instance. The host identifies the player from its authenticated slot.
fn gui_request(class: &str, args: &[rustudio_engine::runtime::Xfer]) -> bool {
    use rustudio_engine::runtime::{domains::gui_input, Xfer};
    if !gui_input::is_engine_msg(args) {
        return false;
    }
    match (class, args) {
        ("ProximityPrompt", [_, Xfer::Str(event)]) => matches!(
            event.as_ref(),
            b"Triggered" | b"TriggerEnded" | b"PromptButtonHoldBegan" | b"PromptButtonHoldEnded"
        ),
        ("Dialog", [_, Xfer::Str(event), Xfer::Bool(_)]) => event.as_ref() == b"SetDialogInUse",
        _ => false,
    }
}

impl Peer {
    fn publish(
        &mut self,
        s: &mut PlaySession,
        schemas: input::Schemas,
        ack: Option<sync::Ack>,
    ) -> Result<(), String> {
        let Some(&player) = s.map.s2c.get(&s.player) else {
            return Ok(());
        };
        if s.join_pending.is_some() {
            return Ok(());
        }
        if !self.joined && !self.link.is_local() {
            let doc = s.other_doc.as_mut().ok_or("missing player replica")?;
            if self.join_stream.is_none() && doc.dom.len() > wire::JOIN_CHUNK_INSTANCES {
                let proxy = s
                    .client
                    .as_mut()
                    .and_then(|c| c.world.as_mut())
                    .and_then(|w| w.play_peer.as_mut())
                    .ok_or("missing player link")?;
                doc.dom.share_properties();
                let snapshot = Document::from_play_dom(doc.dom.clone(), doc.title.clone());
                self.publisher.seed(doc);
                proxy.attributes.clear();
                proxy.authored_poses.clear();
                // (as on a single-frame join: what left before the snapshot is not in it)
                let _ = s.map.take_departures();
                self.join_stream = Some(ChunkedJoin::new(snapshot, player));
            }
            if let Some(join) = self.join_stream.as_mut() {
                self.deferred_schemas.extend(schemas);
                if join.pump(&mut self.publisher, &self.link, self.join_frames_per_tick)? {
                    self.join_stream = None;
                    self.joined = true;
                }
                return Ok(());
            }
        }
        let schemas = if self.deferred_schemas.is_empty() {
            schemas
        } else {
            let mut all = std::mem::take(&mut self.deferred_schemas);
            all.extend(schemas);
            all
        };
        // Only the host samples the connection. Both VMs read the same
        // RTT, including any configured asymmetric test delay exactly once.
        let rtt = if s.time >= self.next_ping {
            self.next_ping = s.time + mech::PLAYER_PING_INTERVAL_S;
            let server = s.server.as_mut().and_then(|side| side.world.as_mut())
                .ok_or("missing server")?;
            let seconds = (server.network_ping + self.link.rtt().as_secs_f64()) as f32;
            (server.player_pings.insert(s.player, seconds) != Some(seconds)).then_some(seconds)
        } else {
            None
        };
        let simulation = self.simulation.capture(s);
        let doc = s.other_doc.as_mut().ok_or("missing player replica")?;
        let w = s
            .client
            .as_mut()
            .and_then(|c| c.world.as_mut())
            .ok_or("missing player world")?;
        let proxy = w.play_peer.as_mut().ok_or("missing player link")?;
        let local_welcome_doc = if !self.joined && self.link.is_local() {
            doc.dom.share_properties();
            let cloned = Document::from_play_dom(doc.dom.clone(), doc.title.clone());
            self.publisher.seed(doc);
            proxy.attributes.clear();
            proxy.authored_poses.clear();
            Some(cloned)
        } else {
            None
        };
        let mut changes = if local_welcome_doc.is_some() {
            Vec::new()
        } else {
            s.map.retain_published(|id| self.publisher.published(id));
            let c = self.publisher.collect(
                doc,
                std::mem::take(&mut proxy.attributes),
                &proxy.authored_poses,
                |id| s.map.parked_generation(id),
            );
            proxy.authored_poses.clear();
            c
        };
        wire::insert_events(&mut changes, std::mem::take(&mut proxy.sound_events));
        let departures = s.map.take_departures();
        if self.joined {
            changes.extend(departures.into_iter().map(wire::Change::Departure));
        }
        let welcome = (!self.joined && local_welcome_doc.is_none()).then(|| (doc.title.clone(), player));
        self.joined = true;
        let calls = proxy
            .calls
            .drain(..)
            .filter_map(|m| Call::from_vm(m, &s.map.s2c))
            .collect::<Vec<_>>();
        for c in &calls {
            if let CallKind::Invoke(id) = c.kind {
                self.invokes.insert(id);
            }
        }
        let streamed = self
            .streams
            .extract_if(.., |(_, done)| done.load(Ordering::Acquire))
            .map(|(id, _)| id)
            .collect();
        let scripts = std::mem::take(&mut proxy.scripts);
        let lifecycle = std::mem::take(&mut proxy.lifecycle);
        let persistent_loaded = std::mem::take(&mut proxy.persistent_loaded);
        let bodies = self.bodies.publish(s, &mut changes);
        let update = Update {
            simulation,
            lifecycle,
            bodies,
            ack,
            welcome,
            rtt,
            persistent_loaded,
            changes,
            scripts,
            calls,
            streamed,
            schemas,
            welcome_more: false,
        };
        if let Some(welcome_doc) = local_welcome_doc {
            self.link.send_welcome_doc(welcome_doc, player, update)
        } else {
            self.link.send_update(update)
        }
    }

    fn receive(
        &mut self,
        s: &mut PlaySession,
        server_doc: &Document,
        out_actions: &mut Vec<wire::GuestAction>,
    ) -> Result<(), String> {
        let mut bytes = 0;
        let limit = if self.link.is_local() { 64 } else { 32 };
        for _ in 0..limit {
            let Some((packet, nbytes)) = self.link.recv(self.joined)? else { break };
            bytes += nbytes;
            let char_server_owned = s.character_server_owned(server_doc);
            let w = s
                .client
                .as_mut()
                .and_then(|c| c.world.as_mut())
                .ok_or("missing player world")?;
            let doc = s.other_doc.as_ref().ok_or("missing client replica")?;
            match packet {
                ToHost::Collected(ids) => s.map.release_parked(&ids),
                ToHost::TouchInterest(ids) => {
                    // A guest can request overlap tests for visible objects.
                    // Contact pairs and begin/end decisions only come from the solver.
                    for id in ids {
                        if s.map.c2s.contains_key(&id) && doc.dom.get_by_ref(id).is_some_and(|i| {
                            i.class == "Humanoid" || doc::is_a(&i.class, "BasePart")
                        }) {
                            w.note_touch_interest(id, "Touched");
                        }
                    }
                }
                ToHost::MemoryPressure(low) => s.map.set_guest_pressure(low),
                ToHost::Tracks(animator, tracks) => {
                    if s.authority.server {
                        continue;
                    }
                    if !valid_tracks(&tracks) {
                        return Err("invalid animation slot update".into());
                    }
                    w.play_peer.as_mut().ok_or("missing peer")?.tracks = Some((animator, tracks));
                }
                ToHost::Simulated(states) => self.bodies.receive(s, states)?,
                ToHost::Predict(ids) => self.targets.subscribe(ids, s)?,
                ToHost::Input(frame) => {
                    if s.authority.server {
                        input::queue(w.play_peer.as_mut().ok_or("missing peer")?, frame);
                    }
                }
                ToHost::Bodies(commands) => {
                    if s.authority.server {
                        continue;
                    }
                    let server = s
                        .server
                        .as_ref()
                        .and_then(|c| c.world.as_ref())
                        .ok_or("missing server")?;
                    for (id, motion) in commands {
                        let Some(&part) = s.map.c2s.get(&id) else { continue };
                        if self.bodies.holds(part)
                            || s.player.is_none()
                            || !s.physics.loose_members(part).is_some_and(|parts| {
                                parts.iter().any(|r| server.network_owners.owner(*r) == s.player)
                            })
                        {
                            continue;
                        }
                        match motion {
                            Motion::Pose(x)
                                if x.pos.is_finite()
                                    && x.rot.is_finite()
                                    && (x.rot.determinant() - 1.).abs() < 0.01
                                    && (x.rot.transpose() * x.rot).abs_diff_eq(glam::Mat3::IDENTITY, 0.01) =>
                            {
                                s.physics.set_loose_root_pose(part, &x.orthonormalized());
                            }
                            Motion::Linear(v) if v.is_finite() => s.physics.set_velocity(part, v),
                            Motion::Angular(v, add) if v.is_finite() => s.physics.set_spin(part, v, add),
                            _ => return Err("invalid body motion".into()),
                        }
                    }
                }
                ToHost::Movement(dir, jump) => {
                    if s.authority.server {
                        continue;
                    }
                    let dir = Vec3::from_array(dir);
                    if !dir.is_finite() {
                        return Err("invalid movement".into());
                    }
                    w.play_peer.as_mut().ok_or("missing peer")?.direction = dir.clamp_length_max(1.0);
                    s.game.jump |= jump;
                }
                ToHost::CharacterControl(ctrl) => {
                    if s.authority.server {
                        continue;
                    }
                    let server_owned = char_server_owned;
                    let peer = w.play_peer.as_mut().ok_or("missing peer")?;
                    peer.has_control = true;
                    peer.gameplay_paused = ctrl.state.gameplay_paused;
                    if let Some(hum) = &ctrl.state.humanoid {
                        let dir = Vec3::from_array(hum.move_direction);
                        if !dir.is_finite() {
                            return Err("invalid character move direction".into());
                        }
                        peer.direction = dir.clamp_length_max(1.0);
                    } else {
                        peer.direction = Vec3::ZERO;
                    }
                    if server_owned {
                        // Server-owned character: keep only replicated owner props
                        // (MoveDirection / Jump / Sit / GameplayPaused), ignore
                        // physics overrides, movers, pose/velocity writes, and yaw.
                        if let Some(hum) = ctrl.state.humanoid {
                            peer.humanoid = Some(rustudio_engine::runtime::PeerHumanoidState {
                                walk_speed: None,
                                jump_power: None,
                                jump_height: None,
                                use_jump_power: None,
                                hip_height: None,
                                max_slope_angle: None,
                                auto_rotate: true,
                                platform_stand: false,
                                sit: hum.sit,
                                evaluate_state_machine: true,
                                health: None,
                            });
                        }
                        peer.workspace_gravity = None;
                        peer.camera_yaw = None;
                        peer.root_anchored = None;
                        peer.collision_group = None;
                        peer.root_pose = None;
                        peer.linear_velocity = None;
                        peer.angular_velocity = None;
                        peer.movers.clear();
                        peer.vehicle_input = ctrl.state.vehicle_input.filter(|(_, tf, sf)| tf.is_finite() && sf.is_finite());
                        continue;
                    }
                    peer.workspace_gravity = ctrl.state.workspace_gravity.filter(|g| g.is_finite());
                    peer.camera_yaw = ctrl.state.camera_yaw.filter(|y| y.is_finite());
                    peer.root_anchored = ctrl.state.root_anchored;
                    peer.in_workspace = ctrl.state.in_workspace;
                    peer.collision_group = ctrl.state.collision_group;
                    peer.movers = ctrl.state.movers;
                    peer.vehicle_input = ctrl.state.vehicle_input.filter(|(_, tf, sf)| tf.is_finite() && sf.is_finite());
                    if let Some(hum) = ctrl.state.humanoid {
                        s.game.states_off = hum.states_off.into_iter().take(32).collect();
                        peer.humanoid = Some(rustudio_engine::runtime::PeerHumanoidState {
                            walk_speed: hum.walk_speed.filter(|v| v.is_finite()),
                            jump_power: hum.jump_power.filter(|v| v.is_finite()),
                            jump_height: hum.jump_height.filter(|v| v.is_finite()),
                            use_jump_power: hum.use_jump_power,
                            hip_height: hum.hip_height.filter(|v| v.is_finite()),
                            max_slope_angle: hum.max_slope_angle.filter(|v| v.is_finite()),
                            auto_rotate: hum.auto_rotate,
                            platform_stand: hum.platform_stand,
                            sit: hum.sit,
                            evaluate_state_machine: hum.evaluate_state_machine,
                            health: hum.health.filter(|v| v.is_finite()),
                        });
                    } else {
                        peer.humanoid = None;
                    }
                    let imp = ctrl.impulse;
                    s.game.jump |= imp.jump;
                    if let Some(st) = imp.forced_state {
                        s.game.forced_state = Some(st);
                    }
                    if let Some(mt) = imp.move_target {
                        let v = Vec3::from_array(mt);
                        if v.is_finite() {
                            s.game.move_target = Some(v);
                        }
                    }
                    if let Some(seat_w) = imp.sit_on {
                        if let Some(&seat_s) = s.map.c2s.get(&seat_w) {
                            s.game.sit_on = Some(seat_s);
                        }
                    }
                    if let Some(xf) = imp.root_pose {
                        if xf.pos.is_finite()
                            && xf.rot.is_finite()
                            && (xf.rot.determinant() - 1.0).abs() < 0.01
                            && (xf.rot.transpose() * xf.rot).abs_diff_eq(glam::Mat3::IDENTITY, 0.01)
                        {
                            peer.root_pose = Some(xf.orthonormalized());
                        }
                    }
                    if let Some(lv) = imp.linear_velocity {
                        let v = Vec3::from_array(lv);
                        if v.is_finite() {
                            peer.linear_velocity = Some(v);
                        }
                    }
                    if let Some(av) = imp.angular_velocity {
                        let v = Vec3::from_array(av);
                        if v.is_finite() {
                            peer.angular_velocity = Some(v);
                        }
                    }
                }
                ToHost::ClientLinkSync(sync) => {
                    if s.authority.server || char_server_owned {
                        continue;
                    }
                    let peer = w.play_peer.as_mut().ok_or("missing peer")?;
                    peer.client_link = Some(*sync);
                    peer.client_link_dirty = true;
                }
                ToHost::Action(actions) => {
                    out_actions.extend(actions.into_iter().take(64));
                }
                ToHost::CancelStream(id) => {
                    // IDs are scoped to this peer. A late cancellation can
                    // race a completion already travelling in the other direction.
                    if let Some((_, done)) = self.streams.iter().find(|(pending, _)| *pending == id) {
                        done.store(true, Ordering::Release);
                    }
                }
                ToHost::Stream(id, pos) => {
                    let position = Vec3::from_array(pos);
                    if !position.is_finite() || self.streams.len() >= streams::WINDOW {
                        return Err("invalid stream request".into());
                    }
                    let complete = Arc::new(AtomicBool::new(false));
                    self.streams.push((id, complete.clone()));
                    let server = s
                        .server
                        .as_mut()
                        .and_then(|c| c.world.as_mut())
                        .ok_or("missing server")?;
                    server.stream_requests.push(replicate::StreamRequest {
                        player: s.player,
                        position,
                        complete,
                    });
                }
                ToHost::Calls(calls) => {
                    for call in calls {
                        let class = doc.dom.get_by_ref(call.inst).map(|i| i.class.as_str()).unwrap_or("");
                        let kind = match call.kind {
                            CallKind::Event if class == "RemoteEvent" || gui_request(class, &call.args) => {
                                RemoteKind::Event
                            }
                            CallKind::Unreliable if class == "UnreliableRemoteEvent" => {
                                if !rustudio_engine::runtime::remote_xfer::check_unreliable_send(
                                    w, None, &call.args,
                                ) {
                                    continue;
                                }
                                RemoteKind::UnreliableEvent
                            }
                            CallKind::Invoke(id) if class == "RemoteFunction" => RemoteKind::Invoke(id),
                            CallKind::Reply(id, ok) if self.invokes.remove(&id) => RemoteKind::Reply(id, ok),
                            CallKind::Tool(on) if class == "Tool" => {
                                RemoteKind::ToolEvent(if on { "Activated" } else { "Deactivated" })
                            }
                            CallKind::Grip if class == "Tool" => RemoteKind::ToolGrip,
                            // An instance may have left the interest set in flight.
                            _ => continue,
                        };
                        w.outbox.push(RemoteMsg {
                            inst: call.inst,
                            target: None,
                            kind,
                            args: call.args,
                        });
                    }
                }
            }
            if bytes >= 1024 * 1024 {
                break;
            }
        }
        Ok(())
    }
}

fn valid_tracks(tracks: &[ClientTrackSnap]) -> bool {
    tracks.len() <= SLOTS && tracks.iter().enumerate().all(|(i, t)| {
        t.track.is_some() && !tracks[..i].iter().any(|prior| prior.track == t.track)
            && !t.id.is_empty() && t.id.len() <= 4096
            && t.time.is_finite() && t.speed.is_finite()
            && t.fade.is_finite() && t.target.is_finite()
            && matches!(t.priority, 0..=6 | 1000)
            && t.play_gen <= 0x00ff_ffff
    })
}

impl Guest {
    fn send_tracks(&mut self, game: &mut Game) -> Result<(), String> {
        let pair = game.play.as_ref().and_then(|s| {
            let doc = s.other_doc.as_ref()?;
            let local = *s.map.s2c.get(&s.player)?;
            let Variant::Ref(model) = doc.prop(local, "Character")? else { return None };
            let hum = doc.find_child(model, "Humanoid")?;
            let animator = doc.find_child(hum, "Animator")?;
            let wire = s.map.c2s.get(&animator).or_else(|| s.map.c2s.get(&hum)).copied()?;
            Some((animator, wire))
        });
        let Some((animator, wire)) = pair else {
            self.tracks = None;
            return Ok(());
        };
        let Some(tracks) = game.with_side(Side::Client, |rt, _, _| collect_client_tracks(&rt.lua, animator)) else {
            return Ok(());
        };
        // As in the in-process slot protocol, use the clock only on play
        // and restart. Each observer advances its own Animator in between.
        let same = self.tracks.as_ref().is_some_and(|(prev, old)| {
            *prev == wire && old.len() == tracks.len() && old.iter().zip(&tracks).all(|(a, b)| {
                a.track == b.track && a.id == b.id && a.play_gen == b.play_gen
                    && a.plays == b.plays && a.graph == b.graph
                    && a.speed == b.speed && a.target == b.target && a.fade == b.fade
                    && a.playing == b.playing && a.looped == b.looped && a.priority == b.priority
            })
        });
        if !same && valid_tracks(&tracks) {
            if !tracks.is_empty() || self.tracks.as_ref().is_some_and(|(r, t)| *r == wire && !t.is_empty()) {
                self.link.send(ToHost::Tracks(wire, tracks.clone()), false)?;
            }
            self.tracks = Some((wire, tracks));
        }
        Ok(())
    }

    fn join(
        game: &mut Game,
        mut mirror: Document,
        player: Ref,
        host: Option<&mut dyn GameHost>,
        local_avatar: Option<rustudio_engine::avatar::AvatarLook>,
    ) -> Result<(), String> {
        if !mirror.class_of(player).is_some_and(|c| c == "Player") {
            return Err("Missing joining player".into());
        }
        let scripts_running = rustudio_core::assets::ScriptsRunning::new();
        let (mut client, mut map) = replicate::initial_streamed_client_cow(&mut mirror, player);
        let local = *map.s2c.get(&player).ok_or("Missing local player")?;
        let players = client
            .find_child(client.dom.root_ref(), "Players")
            .ok_or("Missing Players")?;
        client.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(local));
        map.joined = true;
        rustudio_engine::runtime::domains::services::populate_starting_tree(&mut client, Side::Client);
        let core = init_client_core_scripts(&mut client);
        // (Fixed until the first character: mech::CAMERA_TYPE_FIXED)
        if let Some(cam) = Game::doc_camera(&client) {
            client.set_prop_live(
                cam,
                ustr("CameraType"),
                Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_FIXED)),
            );
        }
        let mut side = new_side(RunMode::Play, Side::Client, true, SignalMode::of(&client))?;
        let authority = rustudio_core::authority::effective(&mirror);
        let w = side.world.as_mut().unwrap();
        w.realtime = game.fixed_dt.is_none();
        w.groups = rustudio_core::collision_groups::shared_from_place(&mirror);
        w.avatar = local_avatar;
        w.authority = authority;
        w.guest_touch_interest = Some(Vec::new());
        if !authority.server {
            w.guest_writes = Some(Default::default());
        }
        w.sim.fixed = authority.fixed_simulation;
        // An empty collider world until one is needed (`Guest::ensure_physics`).
        let physics = Physics::new(&mut Document::placeholder());
        if mirror.path.is_none() {
            mirror.path.clone_from(&game.doc.path);
        }
        let saved = std::mem::replace(&mut game.doc, mirror);
        let mut session = PlaySession::new(RunMode::Play, saved, game.cam.clone(), Vec::new());
        session._scripts_running = Some(scripts_running);
        session.client = Some(side);
        session.other_doc = Some(client);
        session.player = player;
        session.map = map;
        session.physics = PlayPhysics(Some(Box::new(physics)));
        session.authority = authority;
        session.showing = Side::Client;
        game.play = Some(session);
        game.with_side(Side::Client, |rt, _, map| {
            rt.bind_globals()
                .and_then(|_| rustudio_engine::runtime::domains::services::wrap_post_bind(&rt.lua))
                .map_err(|e| rustudio_engine::runtime::describe_error(&e))?;
            replicate::note_server_humanoids(rt, &map.c2s.keys().copied().collect::<Vec<_>>());
            Ok::<_, String>(())
        })
        .ok_or("missing Play client")??;
        if let Some(host) = host {
            game.with_side(Side::Client, |rt, _, _| host.load_plugins(rt));
            if game.keep_game_settings {
                let saved = rustudio_core::game_settings::load();
                if let Some(s) = game.play.as_mut() {
                    s.game.menu.lua.extend(saved.client_lua());
                }
            }
        }
        game.sync_view_size();
        if let Some(core) = core {
            match core {
                Ok((installed, note)) => {
                    game.info(note);
                    match game.with_side(Side::Client, |rt, _, _| rt.start_core_scripts(installed)) {
                        Some(Ok(())) => game.play.as_mut().unwrap().game.core_scripts_active = true,
                        Some(Err(e)) => game.error(format!("CoreScripts: {e}")),
                        None => {}
                    }
                }
                Err(e) => game.error(e),
            }
        }
        Ok(())
    }

    fn deliver_msg(&mut self, game: &mut Game, host: &mut dyn GameHost, msg: HostMsg) -> Result<(), String> {
        match msg {
            HostMsg::WelcomeDoc {
                mut doc,
                player,
                mut update,
            } => {
                if game.play.is_some() {
                    return Err("Duplicate Play join".into());
                }
                for id in &update.streamed {
                    self.streams.finish(*id);
                }
                wire::materialize_local_terrain(&mut doc, &mut self.terrain);
                let local_host = self.link.is_local().then_some(host);
                let avatar = self.link.is_local().then(|| self.local_avatar.clone()).flatten();
                Self::join(game, doc, player, local_host, avatar)?;
                if let (Some(tag), Some(s)) = (self.client_tag.as_ref(), game.play.as_mut()) {
                    s.client_tag.clone_from(tag);
                }
                let delta = if update.changes.is_empty() {
                    wire::Delta::default()
                } else {
                    wire::apply(&mut game.doc, std::mem::take(&mut update.changes), &mut self.terrain)?
                };
                self.finish_deliver(game, *update, true, delta)
            }
            HostMsg::Update(frame) => {
                for id in &frame.streamed {
                    self.streams.finish(*id);
                }
                self.deliver(game, host, *frame)
            }
        }
    }

    fn deliver(&mut self, game: &mut Game, host: &mut dyn GameHost, mut frame: Update) -> Result<(), String> {
        if let Some((player, acc)) = self.bootstrap.as_mut() {
            // The rest of a chunked join snapshot: nothing else travels
            // with it, and the guest joins on its last frame.
            if frame.welcome.is_some() || !frame.bootstrap_only() {
                return Err("Invalid Play join data".into());
            }
            acc.push(std::mem::take(&mut frame.changes))?;
            if frame.welcome_more {
                return Ok(());
            }
            let player = *player;
            let (_, acc) = self.bootstrap.take().expect("chunked join");
            let mirror = acc.finish()?;
            let local_host = self.link.is_local().then_some(host);
            let avatar = self.link.is_local().then(|| self.local_avatar.clone()).flatten();
            Self::join(game, mirror, player, local_host, avatar)?;
            if let (Some(tag), Some(s)) = (self.client_tag.as_ref(), game.play.as_mut()) {
                s.client_tag.clone_from(tag);
            }
            return self.finish_deliver(game, frame, true, wire::Delta::default());
        }
        if frame.welcome_more && frame.welcome.is_none() {
            return Err("Invalid Play join data".into());
        }
        let joining = frame.welcome.is_some();
        let delta = if let Some((title, player)) = frame.welcome.take() {
            if game.play.is_some() {
                return Err("Duplicate Play join".into());
            }
            if frame.welcome_more {
                if !frame.bootstrap_only() {
                    return Err("Invalid Play join data".into());
                }
                let mut acc = wire::BootstrapAcc::new(title);
                acc.push(std::mem::take(&mut frame.changes))?;
                self.bootstrap = Some((player, acc));
                return Ok(());
            }
            let mirror = wire::bootstrap(title, std::mem::take(&mut frame.changes))?;
            let local_host = self.link.is_local().then_some(host);
            let avatar = self.link.is_local().then(|| self.local_avatar.clone()).flatten();
            Self::join(game, mirror, player, local_host, avatar)?;
            if let (Some(tag), Some(s)) = (self.client_tag.as_ref(), game.play.as_mut()) {
                s.client_tag.clone_from(tag);
            }
            wire::Delta::default()
        } else {
            if game.play.is_none() {
                return Ok(());
            } // early unreliable datagram
            wire::apply(&mut game.doc, std::mem::take(&mut frame.changes), &mut self.terrain)?
        };
        self.finish_deliver(game, frame, joining, delta)
    }

    fn finish_deliver(
        &mut self,
        game: &mut Game,
        mut frame: Update,
        joining: bool,
        delta: wire::Delta,
    ) -> Result<(), String> {
        self.bodies.deliver_with_mirror(game.play.as_mut().unwrap(), &game.doc, frame.bodies);
        let player = game.play.as_ref().unwrap().player;
        let mut sound_events: Vec<(Ref, rustudio_engine::runtime::ext::SoundCmd)> = Vec::new();
        let mut sound_candidates: Vec<Ref> = Vec::new();
        for op in &delta.ops {
            match op {
                RepOp::Event(r, "Played") => {
                    sound_events.push((*r, rustudio_engine::runtime::ext::SoundCmd::Play));
                }
                RepOp::Event(r, "Resumed") => {
                    sound_events.push((*r, rustudio_engine::runtime::ext::SoundCmd::Resume));
                }
                RepOp::Event(r, "Paused") => {
                    sound_events.push((*r, rustudio_engine::runtime::ext::SoundCmd::Pause));
                }
                RepOp::Event(r, "Stopped") => {
                    sound_events.push((*r, rustudio_engine::runtime::ext::SoundCmd::Stop));
                }
                RepOp::Prop(r, prop) if prop.as_str() == "Playing" => {
                    sound_candidates.push(*r);
                }
                RepOp::Parent(r) | RepOp::ParentTo(r, ..) => {
                    if game.doc.exists(*r) {
                        for i in game.doc.dom.descendants_of(*r) {
                            if i.class == "Sound" {
                                sound_candidates.push(i.referent());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        game.with_side(Side::Client, |rt, mirror, map| {
            if let Some(rtt) = frame.rtt.filter(|v| v.is_finite() && *v >= 0.0) {
                if let Some(mut w) = rt.world_mut() {
                    w.network_ping = f64::from(rtt);
                }
            }
            // Removing listeners must still be able to inspect the departing
            // instances. Added listeners need the new references and camera.
            let notify = |map: &RepMap, removing: bool| {
                for &(owner, signal, arg) in &frame.lifecycle {
                    if signal.removing() != removing {
                        continue;
                    }
                    if let (Some(&target), Some(&value)) = (map.s2c.get(&owner), map.s2c.get(&arg)) {
                        rt.fire(target, signal.name(), vec![rt.inst(value)]);
                        rt.dispatch();
                    }
                }
            };
            notify(map, true);
            // Unlink parked IDs before applying a deletion of their
            // previous parent in the same publication.
            if !delta.parked.is_empty() {
                map.guest_park(rt, &delta.park_roots, &delta.parked);
            }
            if !delta.ops.is_empty() {
                replicate::apply(mirror.unwrap(), rt, map, delta.ops);
                rt.settle_tool_arrivals();
            }
            for event in delta.departures {
                map.guest_departure(rt, mirror.unwrap(), event);
            }
            for (r, key) in delta.cleared {
                if let Some(&c) = map.s2c.get(&r) {
                    rt.clear_replicated_prop(c, &key);
                }
            }
            // Cameras are client-local. Match the normal first-spawn setup
            // and leave subsequent edits to CameraModule or the place.
            let subject = rt.world_mut().and_then(|w| {
                let doc = w.d();
                let cam = Game::doc_camera(doc)?;
                let local = *map.s2c.get(&player)?;
                let Variant::Ref(model) = doc.prop(local, "Character")? else {
                    return None;
                };
                Some((cam, doc.find_child(model, "Humanoid")?))
            });
            if let Some((cam, hum)) = subject {
                if self.camera_subject != Some(hum) {
                    // (the first character's Humanoid, then a new one for
                    // Attach, Track, Follow and Custom only, as play.rs's
                    // in-process client: REE loopback camera_respawn)
                    let first = self.camera_subject.is_none();
                    let follows = rt.world_mut().is_some_and(|w| {
                        matches!(rustudio_render::scene::enum_u32(w.d().prop(cam, "CameraType")), Some(1 | 3 | 4 | 5))
                    });
                    if first || follows {
                        rt.set(cam, "CameraSubject", rt.inst(hum));
                    }
                    if first {
                        rt.apply_prop(
                            cam,
                            "CameraType",
                            Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_CUSTOM)),
                        );
                    }
                    self.camera_subject = Some(hum);
                }
            }
            input::import(rt, map, frame.schemas);
            notify(map, false);
            let remap = |r: Ref| map.s2c.get(&r).copied();
            for r in frame.scripts {
                if let Some(script) = remap(r) {
                    rt.start_collected(script);
                }
            }
            if joining {
                rt.finish_client_loading();
            }
            // ReplicatedFirst can connect in the same ordered update
            // that completes initial streaming. Its listener must see
            // the mapped persistent descendants, including on welcome.
            if frame.persistent_loaded {
                if let Some(ws) = rt.world_mut().and_then(|w| w.d().workspace()) {
                    rt.fire(ws, "PersistentLoaded", Vec::new());
                }
            }
            for call in &mut frame.calls {
                replicate::wire_xfer(&mut call.args);
                if let CallKind::Reply(id, ok) = call.kind {
                    rt.finish_invoke(id, ok, &call.args, &remap);
                    continue;
                }
                let Some(r) = remap(call.inst) else { continue };
                match call.kind {
                    CallKind::Event | CallKind::Unreliable => {
                        rt.deliver_event(r, "OnClientEvent", None, &call.args, &remap)
                    }
                    CallKind::Invoke(id) => rt.serve_client_invoke(r, id, &call.args, &remap),
                    _ => {}
                }
            }
            rt.dispatch();
        });
        if !sound_events.is_empty() || !sound_candidates.is_empty() {
            game.sync_guest_replicated_sounds(&sound_events, &sound_candidates);
        }
        if joining {
            game.start_guest_autoplay_sounds();
        }
        if let Some(sim) = frame.simulation {
            let own = self.camera_subject.and_then(|h| game.play.as_ref()?.map.c2s.get(&h).copied());
            self.simulation.receive(*sim, own);
        }
        if let Some(ack) = frame.ack {
            ack.reconcile(game);
        }
        Ok(())
    }

    fn tick(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        ctx: &egui::Context,
        dt: f32,
        shift: bool,
    ) -> Result<(), String> {
        let keyboard = PlayKeyboard::read(ctx, game.gui.focus.is_some(), true, shift);
        self.tick_with_keyboard(game, host, &keyboard, dt, true).map(|_| ())
    }

    /// Advances one guest frame using an already-captured `PlayKeyboard`.
    /// Returns `Ok(true)` once joined and stepped, `Ok(false)` while still
    /// waiting for the host's initial welcome.
    pub(crate) fn tick_with_keyboard(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        keyboard: &PlayKeyboard,
        dt: f32,
        is_focused: bool,
    ) -> Result<bool, String> {
        game.server_front();
        let res = self.tick_with_keyboard_inner(game, host, keyboard, dt, is_focused);
        // Always undo `server_front()` even on disconnect errors so a
        // subsequent `stop_play_now()` never runs with swapped documents.
        game.shown_front();
        res
    }

    fn tick_with_keyboard_inner(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        keyboard: &PlayKeyboard,
        dt: f32,
        is_focused: bool,
    ) -> Result<bool, String> {
        let recv_limit = if matches!(self.link, GuestLink::Local { .. }) { 64 } else { 32 };
        for _ in 0..recv_limit {
            let Some(msg) = self.link.recv()? else { break };
            self.deliver_msg(game, host, msg)?;
        }
        if game.play.is_none() {
            return Ok(false);
        }
        let mut guest_actions: Vec<wire::GuestAction> = Vec::new();
        game.sync_guest_equipped_events(&mut self.guest_equipped_tool);
        game.guest_game_inputs(&mut guest_actions);
        let Some(s) = game.play.as_mut() else { return Ok(false) };
        let menu_lua = std::mem::take(&mut s.game.menu.lua);
        for code in menu_lua {
            if let Some(e) = game.run_luau_as_active_client(&code, rustudio_engine::runtime::security::CORE) {
                game.warn(format!("Settings: {e}"));
            }
        }
        // Mirror `receive_point` in play.rs: resume legacy `wait()` / `delay()` /
        // `spawn()` threads on the client right after receiving updates and
        // before PreAnimation / PreSimulation / Heartbeat.
        game.with_side(Side::Client, |rt, _, _| {
            rt.resume_legacy(dt as f64);
            rt.dispatch();
        });
        if rustudio_core::profiler::active() {
            use rustudio_core::profiler::{counter_unit, Cat, Unit};
            if let Some(heap) = game
                .play
                .as_ref()
                .and_then(|s| s.client.as_ref())
                .map(|c| c.runtime.lua.used_memory())
            {
                counter_unit("Luau heap (client)", Cat::Script, Unit::Bytes, heap as f64);
            }
        }
        self.ensure_physics(game);
        let Some(s) = game.play.as_mut() else { return Ok(false) };
        self.simulation.publish_motion(game.doc.id);
        self.bodies.prepare(s, &mut game.doc);
        s.time += dt as f64;
        // The guest mirror is already filtered. Only the host owns an
        // interest map. Send transitions reliably, including recovery.
        if s.authority.streaming {
            if let Some(low) = replicate::sample_stream_pressure(s.time, &mut self.memory_check_at) {
                if low != self.low_memory {
                    self.link.send(ToHost::MemoryPressure(low), false)?;
                    self.low_memory = low;
                    if low {
                        self.streams.abandon();
                    }
                }
            }
        }
        let mut keys = game.capture_play_keys(keyboard);
        let held = |k: &str| i32::from(keys.keys.contains(k)) as f32;
        let forward = (game.cam.forward() * Vec3::new(1., 0., 1.)).normalize_or_zero();
        let direction = (forward * (held("W") - held("S")) + forward.cross(Vec3::Y) * (held("D") - held("A")))
            .clamp_length_max(1.);
        let jump = keys.began.iter().any(|(key, consumed)| key == "Space" && !consumed);
        let sim_frames = input::step(game, dt, |frame| self.link.send(ToHost::Input(frame), false))?;
        if sim_frames.is_none() {
            // Classic guests have no host simulation phase of their own.
            // Run the same PreAnimation, Animator and PreSimulation work as
            // the local client before Heartbeat and RenderStepped.
            game.lua_pre_physics(RunMode::Play, dt, 0);
            game.lua_pre_physics(RunMode::Play, dt, 1);
        }
        if sim_frames.is_some_and(|n| n > 0) {
            self.targets.update(game.play.as_ref().unwrap(), &self.link)?;
        }
        let mut phase = ServerPhase {
            mode: RunMode::Play,
            dt,
            realtime: game.fixed_dt.is_none(),
            part_touches: vec![],
            client_only: Default::default(),
            velocities: Default::default(),
            state_names: Default::default(),
            npc_events: vec![],
            hum_events: vec![],
            server_out: Default::default(),
            sim_frames,
        };
        self.simulation.prepare(&mut phase);
        game.finish_one_client(
            host,
            &phase,
            dt,
            0,
            is_focused,
            &mut keys,
            &phase.velocities,
            &phase.state_names,
        );
        self.simulation.recycle(phase);
        let now = game.play.as_ref().map_or(0.0, |s| s.time);
        game.game_tick_end_client(now, false);
        if let Some(s) = game.play.as_mut() {
            for (_, tool, by_parent) in std::mem::take(&mut s.server_equips) {
                guest_actions.push(wire::GuestAction::EquipTool { tool, by_parent });
            }
            for (button, click, args) in std::mem::take(&mut s.pending_guest_gui_buttons) {
                guest_actions.push(wire::GuestAction::GuiButton { button, click, args });
            }
        }
        if !guest_actions.is_empty() {
            self.link.send(ToHost::Action(guest_actions), false)?;
        }
        if sim_frames.is_none() {
            self.send_tracks(game)?;
        }
        game.collect_garbage(dt, host);
        game.with_side(Side::Client, |rt, _, _| {
            rustudio_engine::runtime::domains::gui_input::restyle(&rt.lua);
        });
        let (char_model, char_hum, char_root) = {
            let s = game.play.as_ref().unwrap();
            let doc = s.other_doc.as_ref().unwrap();
            let model = s
                .map
                .s2c
                .get(&s.player)
                .and_then(|&local| match doc.prop(local, "Character") {
                    Some(Variant::Ref(m)) if m.is_some() && doc.exists(m) => Some(m),
                    _ => None,
                });
            let hum = model.and_then(|m| doc.find_child(m, "Humanoid"));
            let root = model.and_then(|m| {
                doc.find_named(m, "HumanoidRootPart")
                    .or_else(|| match doc.prop(m, "PrimaryPart") {
                        Some(Variant::Ref(r)) if r.is_some() && doc.exists(r) => Some(r),
                        _ => None,
                    })
            });
            (model, hum, root)
        };
        let mut char_root_pose: Option<Xform> = None;
        let mut char_lin_vel: Option<[f32; 3]> = None;
        let mut char_ang_vel: Option<[f32; 3]> = None;
        {
            let s = game.play.as_mut().unwrap();
            self.bodies.send(s, &self.link)?;
            for batch in s.map.guest_collected().chunks(4096) {
                self.link.send(ToHost::Collected(batch.to_vec()), false)?;
            }
            let doc_ref = s.other_doc.as_ref().unwrap();
            let doc_id = doc_ref.id;
            let is_char_part = |r: Ref| char_model.is_some_and(|m| doc_ref.is_ancestor(m, r));
            let w = s
                .client
                .as_mut()
                .and_then(|c| c.world.as_mut())
                .ok_or("missing Play client")?;
            if let Some(pending) = &mut w.guest_touch_interest {
                if !pending.is_empty() {
                    let mut ids = pending.drain(..).filter_map(|r| s.map.c2s.get(&r).copied());
                    loop {
                        let batch: Vec<_> = ids.by_ref().take(4096).collect();
                        if batch.is_empty() { break; }
                        self.link.send(ToHost::TouchInterest(batch), false)?;
                    }
                }
            }
            if !w.velocity_requests.is_empty() {
                if let Some((_, v)) = w.velocity_requests.iter().rev().find(|(r, _)| is_char_part(*r)) {
                    if v.is_finite() {
                        char_lin_vel = Some(v.to_array());
                    }
                }
                w.velocity_requests.retain(|(r, _)| !is_char_part(*r));
            }
            let spins = rustudio_physics::physics::live::take_spin_sets_of(doc_id, |r| is_char_part(r));
            if let Some((_, av)) = spins.last() {
                if av.is_finite() {
                    char_ang_vel = Some(av.to_array());
                }
            }
            if let Some(writes) = &mut w.guest_writes {
                if let Some(cr) = char_root {
                    if let Some(xf) = writes.poses.remove(&cr) {
                        char_root_pose = Some(xf);
                    }
                }
                let mut other_lin = Vec::new();
                for (r, v) in writes.linear.drain(..) {
                    if is_char_part(r) {
                        if v.is_finite() {
                            char_lin_vel = Some(v.to_array());
                        }
                    } else {
                        other_lin.push((r, v));
                    }
                }
                let mut other_ang = Vec::new();
                for (r, v, add) in writes.angular.drain(..) {
                    if is_char_part(r) {
                        if !add && v.is_finite() {
                            char_ang_vel = Some(v.to_array());
                        }
                    } else {
                        other_ang.push((r, v, add));
                    }
                }
                let motions = writes
                    .poses
                    .drain()
                    .map(|(r, x)| (r, Motion::Pose(x)))
                    .chain(other_lin.into_iter().map(|(r, v)| (r, Motion::Linear(v))))
                    .chain(other_ang.into_iter().map(|(r, v, add)| (r, Motion::Angular(v, add))))
                    .filter_map(|(r, v)| Some((*s.map.c2s.get(&r)?, v)))
                    .collect::<Vec<_>>();
                if !motions.is_empty() {
                    self.link.send(ToHost::Bodies(motions), false)?;
                }
            }
            let mut calls = w
                .outbox
                .drain(..)
                .filter_map(|m| Call::from_vm(m, &s.map.c2s))
                .collect::<Vec<_>>();
            for call in calls.extract_if(.., |c| matches!(c.kind, CallKind::Unreliable)) {
                self.link.send(ToHost::Calls(vec![call]), true)?;
            }
            if !calls.is_empty() {
                self.link.send(ToHost::Calls(calls), false)?;
            }
            if !w.stream_requests.is_empty() {
                let local = s.map.s2c.get(&s.player).copied().filter(|_| !self.low_memory);
                self.streams.queue(&mut w.stream_requests, local);
            }
            for id in self.streams.cancellations() {
                self.link.send(ToHost::CancelStream(id), false)?;
            }
            while let Some(message) = self.streams.take() {
                self.link.send(message, false)?;
            }
        }
        // Camera & diff-gated CharacterControl + ClientLinkSync.
        let camera_yaw = {
            let cam_rel = game.play.as_ref().is_some_and(|s| s.camera_relative);
            if let Some(cam) = game.play.as_ref().and_then(|s| s.other_doc.as_ref()).and_then(Game::camera_from_doc) {
                game.cam = cam;
            }
            cam_rel
                .then(|| game.client_camera_heading().unwrap_or_else(|| game.cam.forward()))
                .filter(|l| l.x.abs() + l.z.abs() >= 1e-4)
                .map(rustudio_physics::humanoid::yaw_of_look)
        };
        let mirror_gravity = game
            .doc
            .workspace()
            .and_then(|ws| rustudio_render::scene::f32_of(game.doc.prop(ws, "Gravity")))
            .filter(|g| g.is_finite())
            .unwrap_or(mech::GRAVITY);
        let server_authority = game.play.as_ref().is_some_and(|s| s.authority.server);
        if !server_authority {
            let (state, impulse) = {
                let s = game.play.as_mut().unwrap();
                let doc = s.other_doc.as_ref().unwrap();
                let local_player = s.map.s2c.get(&s.player).copied();
                let has_player_module = local_player
                    .and_then(|lp| doc.find_child(lp, "PlayerScripts"))
                    .and_then(|ps| doc.find_named(ps, "PlayerModule"))
                    .is_some();
                let workspace_gravity = doc
                    .workspace()
                    .and_then(|ws| rustudio_render::scene::f32_of(doc.prop(ws, "Gravity")))
                    .filter(|&g| g.is_finite() && (g - mirror_gravity).abs() > 1e-4);
                let gameplay_paused = local_player
                    .is_some_and(|lp| matches!(doc.prop(lp, "GameplayPaused"), Some(Variant::Bool(true))));
                let mut prop_jump = false;
                let mut vehicle_input = None;
                let humanoid = char_hum.map(|h| {
                    let f32p = |k: &str| rustudio_render::scene::f32_of(doc.prop(h, k)).filter(|v| v.is_finite());
                    let boolp = |k: &str| match doc.prop(h, k) {
                        Some(Variant::Bool(b)) => Some(b),
                        _ => None,
                    };
                    prop_jump = boolp("Jump").unwrap_or(false);
                    let mut move_dir = match doc.prop(h, "MoveDirection") {
                        Some(Variant::Vector3(v)) if v.x.is_finite() && v.y.is_finite() && v.z.is_finite() => {
                            Vec3::new(v.x, v.y, v.z).clamp_length_max(1.0)
                        }
                        _ => Vec3::ZERO,
                    };
                    if move_dir == Vec3::ZERO && !has_player_module && direction != Vec3::ZERO {
                        move_dir = direction;
                    }
                    if let Some(Variant::Ref(cseat)) = doc.prop(h, "SeatPart") {
                        if doc.class_of(cseat).as_deref() == Some("VehicleSeat") {
                            if let Some(&wire_seat) = s.map.c2s.get(&cseat) {
                                let sf32 = |k: &str| match doc.prop(cseat, k) {
                                    Some(Variant::Float32(v)) if v.is_finite() => v,
                                    Some(Variant::Int32(n)) => n as f32,
                                    _ => 0.0,
                                };
                                vehicle_input = Some((wire_seat, sf32("ThrottleFloat"), sf32("SteerFloat")));
                            }
                        }
                    }
                    let mut states_off: Vec<String> = s.game.states_off.iter().cloned().collect();
                    states_off.sort();
                    wire::HumanoidState {
                        walk_speed: f32p("WalkSpeed"),
                        jump_power: f32p("JumpPower"),
                        jump_height: f32p("JumpHeight"),
                        use_jump_power: boolp("UseJumpPower"),
                        hip_height: f32p("HipHeight"),
                        max_slope_angle: f32p("MaxSlopeAngle"),
                        auto_rotate: boolp("AutoRotate").unwrap_or(true),
                        platform_stand: boolp("PlatformStand").unwrap_or(false),
                        sit: boolp("Sit").unwrap_or(false),
                        evaluate_state_machine: boolp("EvaluateStateMachine").unwrap_or(true),
                        health: f32p("Health"),
                        move_direction: move_dir.to_array(),
                        states_off,
                    }
                });
                let root_anchored = char_root.map(|cr| {
                    matches!(doc.prop(cr, "Anchored"), Some(Variant::Bool(true)))
                        || rustudio_engine::runtime::domains::world::part::with_graph(doc, |g| g.grounded(doc, cr))
                });
                let in_workspace = char_model
                    .is_some_and(|m| doc.workspace().is_some_and(|ws| doc.is_ancestor(ws, m)));
                let collision_group = char_root.and_then(|cr| match doc.prop(cr, "CollisionGroup") {
                    Some(Variant::String(g)) if !g.is_empty() && g != rustudio_core::collision_groups::DEFAULT => Some(g),
                    _ => None,
                });
                let movers = char_model
                    .map(|m| rustudio_physics::physics::extract_client_movers(doc, &s.map.c2s, m))
                    .unwrap_or_default();
                let req_jump = std::mem::take(&mut s.game.jump);
                let any_jump = req_jump || prop_jump || (!has_player_module && jump);
                let impulse = wire::CharacterImpulse {
                    jump: any_jump,
                    forced_state: s.game.forced_state.take(),
                    move_target: s.game.move_target.take().filter(|v| v.is_finite()).map(|v| v.to_array()),
                    sit_on: s.game.sit_on.take().and_then(|r| s.map.c2s.get(&r).copied()),
                    root_pose: char_root_pose,
                    linear_velocity: char_lin_vel,
                    angular_velocity: char_ang_vel,
                };
                let state = wire::CharacterState {
                    workspace_gravity,
                    gameplay_paused,
                    camera_yaw,
                    humanoid,
                    root_anchored,
                    in_workspace,
                    collision_group,
                    movers,
                    vehicle_input,
                };
                (state, impulse)
            };
            if self.last_char_state.as_ref() != Some(&state) || !impulse.is_empty() {
                self.link.send(
                    ToHost::CharacterControl(Box::new(wire::CharacterControl {
                        state: state.clone(),
                        impulse,
                    })),
                    false,
                )?;
                self.last_char_state = Some(state);
            }
            // Diff-gated ClientLinkSync (Studio solver path only).
            if studio_path() && !rustudio_physics::physics::client_link::off() {
                let sync = self.collect_client_link_sync(game, char_root);
                let empty = sync.hidden.is_empty() && sync.statics.is_empty() && sync.proxies.is_empty();
                if (!empty || self.last_link_sync.is_some()) && self.last_link_sync.as_ref() != Some(&sync) {
                    self.link.send(ToHost::ClientLinkSync(Box::new(sync.clone())), false)?;
                    self.last_link_sync = if empty { None } else { Some(sync) };
                }
            }
        }
        Ok(true)
    }

    /// Incrementally collects replicated parts hidden or set `CanCollide=false`
    /// on the client and nearby client-local colliders from `ClientSim` for
    /// `ToHost::ClientLinkSync`.
    fn collect_client_link_sync(
        &mut self,
        game: &mut Game,
        char_root: Option<Ref>,
    ) -> rustudio_physics::physics::ClientLinkSync {
        let mirror = &game.doc;
        let Some(s) = game.play.as_mut() else {
            return Default::default();
        };
        let Some(cd) = s.other_doc.as_mut() else {
            return Default::default();
        };
        let can_collide = ustr("CanCollide");
        let mut trees: Vec<Ref> = Vec::new();
        let mut collide: Vec<Ref> = Vec::new();
        let mut all = false;
        if !self.link_scanned {
            self.link_scanned = true;
            cd.discard_marks_for(rustudio_core::doc::Reader::ClientPhysics);
        } else if !cd.visit_marks_for(rustudio_core::doc::Reader::ClientPhysics, |m| match *m {
            rustudio_core::doc::Mark::Tree(c) => trees.push(c),
            rustudio_core::doc::Mark::Prop(c, name) if name == can_collide => collide.push(c),
            _ => {}
        }) {
            all = true;
        }
        let ws = cd.workspace();
        let is_part = |d: &Document, r: Ref| d.class_of(r).is_some_and(|c| doc::is_a(&c, "BasePart") && c != "Terrain");
        let inside = |c: Ref| ws.is_some_and(|w| cd.dom.get_by_ref(c).is_some() && cd.is_ancestor(w, c));
        if all {
            self.link_hidden.clear();
            self.link_nocollide.clear();
            let off = |d: &Document, r: Ref| matches!(d.prop(r, "CanCollide"), Some(Variant::Bool(false)));
            for (&c, &w) in &s.map.c2s {
                if !is_part(mirror, w) {
                    continue;
                }
                if !inside(c) {
                    self.link_hidden.insert(w, c);
                } else if off(cd, c) && !off(mirror, w) {
                    self.link_nocollide.insert(w);
                }
            }
        } else {
            if !self.link_hidden.is_empty() {
                self.link_hidden.retain(|w, c| mirror.exists(*w) && !inside(*c));
            }
            for c in trees {
                let Some(&w) = s.map.c2s.get(&c) else { continue };
                if inside(c) {
                    continue;
                }
                for d in mirror.subtree(w) {
                    if is_part(mirror, d) {
                        self.link_hidden.insert(d, c);
                    }
                }
            }
            let off = |d: &Document, r: Ref| matches!(d.prop(r, "CanCollide"), Some(Variant::Bool(false)));
            for c in collide {
                if let Some(&w) = s.map.c2s.get(&c) {
                    if is_part(mirror, w) && off(cd, c) && !off(mirror, w) {
                        self.link_nocollide.insert(w);
                    } else {
                        self.link_nocollide.remove(&w);
                    }
                }
            }
            self.link_nocollide.retain(|w| mirror.exists(*w));
        }
        let mut hidden: Vec<Ref> = self
            .link_hidden
            .keys()
            .copied()
            .chain(self.link_nocollide.iter().copied())
            .collect();
        hidden.sort_unstable_by_key(|r| rbx_dom_weak::ref_order(*r));
        hidden.dedup();
        let (char_pos, char_speed) = char_root
            .and_then(|cr| {
                let pos = rustudio_render::scene::xform_of(cd, cr)?.pos;
                let speed = s
                    .client
                    .as_ref()
                    .and_then(|c| c.world.as_ref())
                    .and_then(|w| w.velocities.get(&cr))
                    .map_or(0.0, |v| v.length());
                Some((pos, speed))
            })
            .map_or((None, 0.0), |(p, sp)| (Some(p), sp));
        let (statics, proxies) = s.client_sim.extract_remote_link(&s.map.c2s, char_pos, char_speed);
        rustudio_physics::physics::ClientLinkSync { hidden, statics, proxies }
    }
}

#[cfg(test)]
mod join_tests {
    use super::*;
    use rbx_dom_weak::types::{CFrame, Vector3};

    /// A guest's client shares the mirror's instances, and the guest builds
    /// its mirror's collider world only once a client-owned part needs it.
    #[test]
    fn guest_join_shares_the_mirror_and_builds_colliders_only_when_needed() {
        let mut mirror = Document::new_place();
        mirror.ensure_services();
        let root = mirror.dom.root_ref();
        let ws = mirror.workspace().unwrap();
        let players = mirror.find_child(root, "Players").unwrap();
        let player = mirror.dom.insert(players, InstanceBuilder::new("Player").with_name("Player1"));
        let floors: Vec<Ref> = (0..16)
            .map(|i| {
                mirror.dom.insert(
                    ws,
                    InstanceBuilder::new("Part")
                        .with_property("Anchored", true)
                        .with_property("Size", Vector3::new(8.0, 1.0, 8.0))
                        .with_property(
                            "CFrame",
                            CFrame::new(Vector3::new(i as f32 * 8.0, 0.0, 0.0), CFrame::identity().orientation),
                        ),
                )
            })
            .collect();
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        Guest::join(&mut game, mirror, player, None, None).unwrap();
        game.shown_front();
        let (_peer, link) = local_pair();
        let mut guest = Guest::new_local(link, "Player1".into(), None);

        game.server_front();
        guest.ensure_physics(&mut game);
        {
            let s = game.play.as_ref().unwrap();
            assert!(!guest.physics_ready);
            assert_eq!(s.physics.part_count(), 0, "no collider world before one is needed");
            let client = s.other_doc.as_ref().unwrap();
            assert_ne!(client.id, game.doc.id);
            for &f in &floors {
                assert_eq!(s.map.s2c.get(&f), Some(&f));
                let a = &game.doc.dom.get_by_ref(f).unwrap().properties;
                let b = &client.dom.get_by_ref(f).unwrap().properties;
                assert!(a.ptr_eq(b), "the client copied a part's properties");
            }
        }
        game.shown_front();

        assert_eq!(
            game.run_luau(Side::Client, "local p = Instance.new('Part') p.Anchored = false p.Parent = workspace"),
            None
        );
        game.server_front();
        guest.ensure_physics(&mut game);
        assert!(guest.physics_ready);
        assert!(game.play.as_ref().unwrap().physics.part_count() >= floors.len());
        game.shown_front();
    }

    /// A place larger than one join frame joins over several frames, and
    /// what the server does while they are on their way reaches the guest
    /// after its last one.
    #[test]
    fn chunked_remote_join_catches_up_on_changes_made_during_it() {
        let dt = 1.0 / 60.0;
        let mut host = Game::new(None);
        host.fixed_dt = Some(dt);
        let ws = host.doc.workspace().unwrap();
        host.doc
            .dom
            .get_by_ref_mut(ws)
            .unwrap()
            .properties
            .insert(ustr("StreamingEnabled"), Variant::Bool(false));
        let count = wire::JOIN_CHUNK_INSTANCES * 2;
        let folder = host.doc.dom.insert(ws, InstanceBuilder::new("Folder").with_name("Bulk"));
        for i in 0..count {
            host.doc.dom.insert(
                folder,
                InstanceBuilder::new("Part")
                    .with_name(format!("P{i}"))
                    .with_property("Anchored", true)
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(i as f32 * 4.0, -50.0, 0.0), CFrame::identity().orientation),
                    ),
            );
        }
        for name in ["Doomed", "Before"] {
            host.doc.dom.insert(ws, InstanceBuilder::new("Part").with_name(name).with_property("Anchored", true));
        }

        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let (addr, invite) = (listener.addr(), listener.invite());
        let mut server = Network::Host(listener, Vec::new());
        let Network::Guest(mut guest) = Network::connect(addr, &invite).unwrap() else { unreachable!() };
        let mut guest_game = Game::new(None);
        guest_game.fixed_dt = Some(dt);
        let ctx = egui::Context::default();
        let keyboard = PlayKeyboard::unfocused();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut chunk_ticks = 0;
        let mut mutated = false;
        loop {
            server.tick(&mut host, &mut (), &ctx, dt, false).unwrap();
            let streaming = {
                let Network::Host(_, peers) = &mut server else { unreachable!() };
                peers.first_mut().is_some_and(|p| {
                    p.join_frames_per_tick = 1;
                    p.join_stream.is_some()
                })
            };
            if streaming {
                chunk_ticks += 1;
                if !mutated {
                    mutated = true;
                    assert_eq!(
                        host.run_luau(
                            Side::Server,
                            r#"
                            workspace.Doomed:Destroy()
                            workspace.Before.Name = "After"
                            local p = Instance.new("Part")
                            p.Name = "LateArrival"
                            p.Anchored = true
                            p.Parent = workspace
                            "#,
                        ),
                        None
                    );
                }
            }
            let joined = guest.tick_with_keyboard(&mut guest_game, &mut (), &keyboard, dt, false).unwrap();
            if mutated && joined {
                let d = &guest_game.doc;
                let ws = d.workspace().unwrap();
                let bulk = d.find_named(ws, "Bulk");
                if d.find_named(ws, "LateArrival").is_some()
                    && d.find_named(ws, "After").is_some()
                    && d.find_named(ws, "Doomed").is_none()
                    && d.find_named(ws, "Before").is_none()
                    && bulk.is_some_and(|b| d.dom.get_by_ref(b).unwrap().children().len() == count)
                {
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline, "guest never caught up after a chunked join");
            std::thread::yield_now();
        }
        assert!(chunk_ticks >= 2, "the join crossed in several frames ({chunk_ticks})");
        let Network::Host(_, peers) = &server else { unreachable!() };
        assert!(peers.first().is_some_and(|p| p.joined && p.join_stream.is_none()));
    }
}

#[cfg(test)]
mod pressure_tests {
    use super::*;
    use rbx_dom_weak::types::{CFrame, Matrix3, Vector3};
    use std::time::{Duration, Instant};

    #[test]
    fn large_frames_go_compressed_and_guest_frames_cannot_expand_past_their_limit() {
        let ids: Vec<u64> = (0..2_000_000u64).map(|i| i % 97 * 1_000_003).collect();
        let packet = encode(&ids).unwrap();
        let plain = rmp_serde::to_vec(&ids).unwrap();
        assert!(packet.len() * 10 < plain.len(), "{} vs {}", packet.len(), plain.len());
        assert_eq!(decode::<Vec<u64>>(&packet).unwrap(), ids);
        assert!(packet.len() <= MAX_GUEST_PACKET_BYTES && plain.len() > MAX_GUEST_PACKET_BYTES);
        let small = encode(&vec![1u64, 2, 3]).unwrap();
        assert_eq!(small, rmp_serde::to_vec(&vec![1u64, 2, 3]).unwrap());
        let bomb = encode(&vec![7u8; MAX_GUEST_FRAME_BYTES]).unwrap();
        assert!(bomb.len() <= MAX_GUEST_PACKET_BYTES);
        assert!(decode_within::<Vec<u8>>(&bomb, MAX_GUEST_FRAME_BYTES).is_err());
        assert_eq!(decode::<Vec<u8>>(&bomb).unwrap().len(), MAX_GUEST_FRAME_BYTES);
    }

    #[test]
    fn guest_pressure_accepts_only_a_boolean() {
        #[derive(serde::Serialize)]
        enum Packet<T> {
            MemoryPressure(T),
        }
        let valid = encode(&Packet::MemoryPressure(true)).unwrap();
        assert!(matches!(decode::<ToHost>(&valid), Ok(ToHost::MemoryPressure(true))));
        let number = encode(&Packet::MemoryPressure(1)).unwrap();
        let targeted = encode(&Packet::MemoryPressure((Ref::new(), true))).unwrap();
        assert!(decode::<ToHost>(&number).is_err());
        assert!(decode::<ToHost>(&targeted).is_err());
    }

    #[test]
    fn guest_pressure_restricts_only_its_own_view_until_recovery_or_disconnect() {
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        let ws = game.doc.workspace().unwrap();
        let props = &mut game.doc.dom.get_by_ref_mut(ws).unwrap().properties;
        props.insert(ustr("StreamingEnabled"), Variant::Bool(true));
        props.insert(ustr("StreamingMinRadius"), Variant::Int32(64));
        props.insert(ustr("StreamingTargetRadius"), Variant::Int32(512));
        for (name, x) in [("Near", 0.0), ("Outer", 320.0)] {
            game.doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name(name)
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(32.0, 1.0, 32.0))
                    .with_property("CFrame", CFrame::new(Vector3::new(x, 0.0, 0.0), Matrix3::identity())),
            );
        }

        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let (addr, invite) = (listener.addr(), listener.invite());
        let mut server = Network::Host(listener, Vec::new());
        let ctx = egui::Context::default();
        let mut wait_views = |outer: &[bool]| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                server.tick(&mut game, &mut (), &ctx, 1.0 / 60.0, false).unwrap();
                let s = game.play.as_ref().unwrap();
                let Network::Host(_, peers) = &server else { unreachable!() };
                if peers.len() == outer.len() && peers.iter().all(|p| p.joined)
                    && outer.iter().enumerate().all(|(idx, &expected)| {
                        let Some(doc) = s.client_doc(idx, &game.doc) else { return false };
                        let ws = doc.workspace().unwrap();
                        doc.find_named(ws, "Near").is_some() && doc.find_named(ws, "Outer").is_some() == expected
                    })
                {
                    return;
                }
                assert!(Instant::now() < deadline, "waiting for guest views {outer:?}");
                std::thread::yield_now();
            }
        };
        let first = Link::connect(addr, &invite).unwrap();
        wait_views(&[true]);
        let _second = Link::connect(addr, &invite).unwrap();
        wait_views(&[true, true]);
        let hint = |low| encode(&ToHost::MemoryPressure(low)).unwrap();
        first.send(hint(true), false).unwrap();
        wait_views(&[false, true]);
        first.send(hint(false), false).unwrap();
        wait_views(&[true, true]);
        first.send(hint(true), false).unwrap();
        wait_views(&[false, true]);
        drop(first);
        wait_views(&[true]);
        let _replacement = Link::connect(addr, &invite).unwrap();
        wait_views(&[true, true]);
    }
}

#[cfg(test)]
mod animation_tests {
    use super::*;

    #[test]
    fn track_packets_preserve_controls_and_reject_invalid_slots() {
        let animator = Ref::new();
        let track = ClientTrackSnap {
            graph: Default::default(),
            track: Ref::new(),
            id: "rbxassetid://1234".into(),
            playing: true,
            speed: -1.0,
            target: 0.5,
            fade: 0.2,
            time: 1.75,
            looped: true,
            priority: 1000,
            play_gen: 7,
            plays: 3,
        };
        let data = encode(&ToHost::Tracks(animator, vec![track.clone()])).unwrap();
        let ToHost::Tracks(target, tracks) = decode(&data).unwrap() else { panic!("wrong message") };
        assert_eq!(target, animator);
        assert_eq!(tracks, [track.clone()]);
        assert!(valid_tracks(&tracks));
        assert!(valid_tracks(&[]));
        assert!(!valid_tracks(&[track.clone(), track.clone()]));
        let mut slots = (0..SLOTS).map(|_| ClientTrackSnap {
            track: Ref::new(), ..track.clone()
        }).collect::<Vec<_>>();
        assert!(valid_tracks(&slots));
        slots.push(track.clone());
        assert!(!valid_tracks(&slots));
        assert!(!valid_tracks(&[ClientTrackSnap { speed: f32::NAN, ..track.clone() }]));
        assert!(!valid_tracks(&[ClientTrackSnap { time: f64::INFINITY, ..track }]));
    }
}

#[cfg(test)]
mod parallel_solo_parity_tests {
    use super::*;
    use rbx_dom_weak::types::{CFrame, Vector3};

    struct LocalSoloPair {
        host: Game,
        peers: Vec<Peer>,
        guest_game: Game,
        guest: Guest,
    }

    impl LocalSoloPair {
        fn new(setup_place: impl FnOnce(&mut Document)) -> Self {
            let mut host = Game::new(None);
            host.fixed_dt = Some(1.0 / 60.0);
            host.keep_game_settings = false;
            host.doc.ensure_services();
            let ws = host.doc.workspace().unwrap();
            host.doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("Baseplate")
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(256.0, 2.0, 256.0))
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(0.0, -1.0, 0.0), CFrame::identity().orientation),
                    ),
            );
            setup_place(&mut host.doc);
            host.start_play_solo_hosted(RunMode::Play, &mut (), false, None);
            let (peer_link, guest_link) = local_pair();
            let slot = host.add_play_slot(&mut (), true).expect("solo hosted slot");
            // As `spawn_play_worker_common` does: the server worker shows the Server.
            host.server_front();
            if let Some(s) = host.play.as_mut() {
                s.showing = Side::Server;
            }
            host.sync_audio_mutes();
            host.shown_front();
            let id = host.play.as_ref().unwrap().client_ids[slot];
            let peers = vec![Peer::new_local(id, peer_link)];
            let mut guest_game = Game::new(None);
            guest_game.fixed_dt = Some(1.0 / 60.0);
            guest_game.keep_game_settings = false;
            let guest = Guest::new_local(guest_link, "Client".to_string(), None);
            Self { host, peers, guest_game, guest }
        }

        fn step(&mut self, kb: &PlayKeyboard) {
            let dt = 1.0 / 60.0;
            receive_local_peers(&mut self.host, &mut self.peers, &mut ());
            self.host.step_play(dt, &mut (), &PlayKeyboard::unfocused(), false);
            publish_local_peers(&mut self.host, &mut self.peers, &mut ());
            let _ = self
                .guest
                .tick_with_keyboard(&mut self.guest_game, &mut (), kb, dt, true)
                .expect("guest tick");
        }

        fn wait_character(&mut self) {
            let kb = PlayKeyboard::unfocused();
            for _ in 0..120 {
                self.step(&kb);
                let host_ready = self.host.play_has_character();
                let guest_ready = self.guest_game.play.as_ref().is_some_and(|s| {
                    let cd = &self.guest_game.doc;
                    let Some(&lp) = s.map.s2c.get(&s.player) else { return false };
                    let Some(Variant::Ref(m)) = cd.prop(lp, "Character") else { return false };
                    m.is_some() && cd.find_named(m, "HumanoidRootPart").is_some()
                });
                if host_ready && guest_ready {
                    // Let character settle on the floor.
                    for _ in 0..20 {
                        self.step(&kb);
                    }
                    return;
                }
            }
            panic!("character never spawned on both host and guest");
        }

        fn eval(game: &mut Game, side: Side, expr: &str) -> String {
            let code = format!("error('RES[' .. tostring({expr}) .. ']', 0)");
            let err = game.run_luau(side, &code).unwrap_or_default();
            err.split("RES[")
                .nth(1)
                .and_then(|s| s.rsplit_once(']').map(|(inner, _)| inner.to_string()))
                .unwrap_or(err)
        }

        fn host_vec(&mut self, expr: &str) -> Vec3 {
            let code = format!(
                "(function() local v = {expr}; return string.format('%f,%f,%f', v.X, v.Y, v.Z) end)()"
            );
            let out = Self::eval(&mut self.host, Side::Server, &code);
            let v: Vec<f32> = out.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            assert_eq!(v.len(), 3, "server vector {expr}: {out}");
            Vec3::new(v[0], v[1], v[2])
        }

        fn host_root_pos(&mut self) -> Vec3 {
            self.host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.Position")
        }

        fn host_root_look(&mut self) -> Vec3 {
            self.host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.CFrame.LookVector")
        }
    }

    #[test]
    fn parallel_solo_workspace_gravity_and_vector_force_mover() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // 1. Client lowers Workspace.Gravity and triggers Humanoid.Jump:
        //    character jumps much higher than under server's 196.2 gravity.
        let y0 = pair.host_root_pos().y;
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                workspace.Gravity = 12
                local hum = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                hum.UseJumpPower = true
                hum.JumpPower = 50
                hum.Jump = true
                "#,
            ),
            None
        );
        let mut max_y = y0;
        for _ in 0..75 {
            pair.step(&kb);
            max_y = max_y.max(pair.host_root_pos().y);
        }
        // Under 196.2 gravity, JumpPower 50 peaks at ~6.4 studs; under gravity 12 it climbs >25 studs!
        assert!(
            max_y - y0 > 18.0,
            "client Workspace.Gravity override should increase jump apex (y0={y0:.2}, max_y={max_y:.2})"
        );

        // 2. Client restores normal gravity and adds an upward VectorForce mover on HumanoidRootPart:
        //    the character lifts upward against gravity.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                workspace.Gravity = 196.2
                local root = game.Players.LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
                local att = Instance.new("Attachment")
                att.Parent = root
                local vf = Instance.new("VectorForce")
                vf.Attachment0 = att
                vf.RelativeTo = Enum.ActuatorRelativeTo.World
                vf.ApplyAtCenterOfMass = true
                vf.Force = Vector3.new(0, root.AssemblyMass * 450, 0)
                vf.Parent = root
                "#,
            ),
            None
        );
        for _ in 0..10 {
            pair.step(&kb);
        }
        let y_before = pair.host_root_pos().y;
        for _ in 0..45 {
            pair.step(&kb);
        }
        let y_after = pair.host_root_pos().y;
        assert!(
            y_after > y_before + 5.0,
            "client-created VectorForce should lift character (before={y_before:.2}, after={y_after:.2})"
        );
    }

    #[test]
    fn parallel_solo_walkspeed_jumpheight_and_shift_lock_yaw() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // 1. Client sets WalkSpeed=48 and walks +X with Humanoid:MoveTo.
        let x0 = pair.host_root_pos().x;
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local hum = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                hum.WalkSpeed = 48
                hum:MoveTo(hum.RootPart.Position + Vector3.new(60, 0, 0))
                "#,
            ),
            None
        );
        for _ in 0..35 {
            pair.step(&kb);
        }
        let dx = pair.host_root_pos().x - x0;
        // At default WalkSpeed=16, 35 ticks (~0.58s) covers < 9.5 studs; at WalkSpeed=48 it covers > 16 studs.
        assert!(dx > 16.0, "client WalkSpeed=48 should travel >16 studs in 0.58s, got {dx:.2}");

        // 2. Client sets JumpHeight=20 (UseJumpPower=false) and jumps.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local hum = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                hum:MoveTo(hum.RootPart.Position)
                hum.UseJumpPower = false
                hum.JumpHeight = 20
                hum.Jump = true
                "#,
            ),
            None
        );
        let y0 = pair.host_root_pos().y;
        let mut max_y = y0;
        for _ in 0..60 {
            pair.step(&kb);
            max_y = max_y.max(pair.host_root_pos().y);
        }
        assert!(
            max_y - y0 > 13.0,
            "client JumpHeight=20 should reach >13 studs (got {:.2})",
            max_y - y0
        );

        // 3. Shift-lock / CameraRelative turns the character's root yaw toward the client camera look (+X).
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local ugs = UserSettings():GetService("UserGameSettings")
                ugs.RotationType = Enum.RotationType.CameraRelative
                local cam = workspace.CurrentCamera
                cam.CameraType = Enum.CameraType.Scriptable
                cam.CFrame = CFrame.lookAt(Vector3.new(0, 10, 0), Vector3.new(20, 10, 0))
                cam.Focus = CFrame.new(20, 10, 0)
                "#,
            ),
            None
        );
        for _ in 0..10 {
            pair.step(&kb);
        }
        let facing = pair.host_root_look();
        assert!(
            facing.x > 0.85,
            "shift-lock CameraRelative should turn root to face +X, got facing={facing:?}"
        );
    }

    #[test]
    fn parallel_solo_client_link_local_floor_supports_character() {
        if !studio_path() || rustudio_physics::physics::client_link::off() {
            return;
        }
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Teleport the character high up over open air (x=500, beyond Baseplate),
        // and create a client-ONLY anchored floor at (500, 40, 0).
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local floor = Instance.new("Part")
                floor.Name = "ClientOnlyFloor"
                floor.Anchored = true
                floor.CanCollide = true
                floor.Size = Vector3.new(32, 2, 32)
                floor.CFrame = CFrame.new(500, 40, 0)
                floor.Parent = workspace
                local root = game.Players.LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
                root.CFrame = CFrame.new(500, 46, 0)
                "#,
            ),
            None
        );
        for _ in 0..90 {
            pair.step(&kb);
        }
        let pos = pair.host_root_pos();
        assert!(
            (pos.x - 500.0).abs() < 4.0 && pos.y >= 41.0 && pos.y <= 48.0,
            "character should stand on client-local floor via ClientLinkSync, got pos={pos:?}"
        );
    }

    #[test]
    fn parallel_solo_click_detector_and_tool_equip_activate() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().unwrap();
            let btn = doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("ClickPart")
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(4.0, 4.0, 4.0))
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(0.0, 3.0, -8.0), CFrame::identity().orientation),
                    ),
            );
            doc.dom.insert(
                btn,
                InstanceBuilder::new("ClickDetector")
                    .with_name("ClickDetector")
                    .with_property("MaxActivationDistance", 100.0f32),
            );
            let sp = doc.find_child(doc.dom.root_ref(), "StarterPack").unwrap();
            doc.dom.insert(
                sp,
                InstanceBuilder::new("Tool")
                    .with_name("TestSword")
                    .with_property("RequiresHandle", false),
            );
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Hook ClickDetector.MouseClick and Tool.Equipped / Activated on Server.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                _G.clicked = 0
                _G.equipped = 0
                _G.activated = 0
                workspace.ClickPart.ClickDetector.MouseClick:Connect(function() _G.clicked += 1 end)
                local p = game.Players:GetPlayers()[1]
                local tool = p.Backpack:FindFirstChild("TestSword")
                tool.Equipped:Connect(function() _G.equipped += 1 end)
                tool.Activated:Connect(function() _G.activated += 1 end)
                "#,
            ),
            None
        );

        // 1. Guest clicks ClickPart.
        let cpart = {
            let cd = &pair.guest_game.doc;
            let ws = cd.workspace().unwrap();
            cd.find_named(ws, "ClickPart").expect("ClickPart on guest")
        };
        {
            let s = pair.guest_game.play.as_mut().unwrap();
            s.game.input.pointer = Some(crate::play::game::Pointer {
                side: Side::Client,
                origin: Vec3::new(0.0, 3.0, 0.0),
                dir: Vec3::new(0.0, 0.0, -1.0),
                xy: [100.0, 100.0],
                view: [1280.0, 720.0],
                hit: Some((cpart, Vec3::new(0.0, 3.0, -6.0))),
                click: Some((cpart, Vec3::new(0.0, 3.0, -6.0))),
            });
            s.game.input.clicks.push((cpart, Vec3::new(0.0, 3.0, -6.0), 1));
        }
        for _ in 0..4 {
            pair.step(&kb);
        }

        // 2. Guest hotbar shows TestSword, equips slot 0, then activates with LMB.
        let bar = pair.guest_game.play_hotbar();
        assert!(
            bar.iter().any(|(name, _, _)| name == "TestSword"),
            "guest play_hotbar should list TestSword, got {bar:?}"
        );
        pair.guest_game.play.as_mut().unwrap().game.input.slots.push(0);
        for _ in 0..6 {
            pair.step(&kb);
        }
        pair.guest_game.play.as_mut().unwrap().game.input.buttons.push((1, true));
        for _ in 0..4 {
            pair.step(&kb);
        }
        let err = pair
            .host
            .run_luau(
                Side::Server,
                "error(string.format('R[%d,%d,%d]', _G.clicked, _G.equipped, _G.activated), 0)",
            )
            .unwrap_or_default();
        assert!(
            err.contains("R[1,1,1]"),
            "expected ClickDetector=1, Tool.Equipped=1, Tool.Activated=1 on host, got {err}"
        );
    }

    #[test]
    fn parallel_solo_vehicle_seat_driving() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().unwrap();
            doc.dom.insert(
                ws,
                InstanceBuilder::new("VehicleSeat")
                    .with_name("DriveSeat")
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(2.0, 1.0, 2.0))
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(10.0, 2.0, 0.0), CFrame::identity().orientation),
                    ),
            );
        });
        pair.wait_character();
        let kb_idle = PlayKeyboard::unfocused();

        // Seat the player in DriveSeat on server.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game.Players:GetPlayers()[1]
                local hum = p.Character:FindFirstChildOfClass("Humanoid")
                workspace.DriveSeat:Sit(hum)
                "#,
            ),
            None
        );
        for _ in 0..10 {
            pair.step(&kb_idle);
        }

        // Guest holds W + D while seated.
        pair.guest_game.phys.ingest_events(&[
            egui::Event::Key {
                key: egui::Key::W,
                physical_key: Some(egui::Key::W),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key: egui::Key::D,
                physical_key: Some(egui::Key::D),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let kb_drive = PlayKeyboard::focused();
        for _ in 0..10 {
            pair.step(&kb_drive);
        }
        let err = pair
            .host
            .run_luau(
                Side::Server,
                "error(string.format('V[%.2f,%.2f]', workspace.DriveSeat.ThrottleFloat, workspace.DriveSeat.SteerFloat), 0)",
            )
            .unwrap_or_default();
        let guest_seat = LocalSoloPair::eval(
            &mut pair.guest_game,
            Side::Client,
            "(function() local h = game.Players.LocalPlayer.Character:FindFirstChildOfClass('Humanoid'); \
             return tostring(h.SeatPart) .. ' ' .. tostring(workspace.DriveSeat.ThrottleFloat) end)()",
        );
        let host_seat = LocalSoloPair::eval(
            &mut pair.host,
            Side::Server,
            "tostring(game.Players:GetPlayers()[1].Character:FindFirstChildOfClass('Humanoid').SeatPart)",
        );
        assert!(
            err.contains("V[1.00,1.00]"),
            "VehicleSeat ThrottleFloat/SteerFloat should reach host, got {err} (guest: {guest_seat}, host seat: {host_seat})"
        );
    }

    #[test]
    fn parallel_solo_escape_menu_reset_leave_placement_and_server_cam() {
        // 1. ResetCharacter via Guest -> Host sets Humanoid.Health = 0.
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        pair.guest_game.play.as_mut().unwrap().game.reset_request = true;
        for _ in 0..6 {
            pair.step(&kb);
        }
        let dead = pair
            .host
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .is_some_and(|c| c.dead);
        assert!(dead, "Escape menu ResetCharacter on Guest must kill character on Host");

        // 2. Live parallel Play Solo (fixed_dt = None) enables parallel_clients,
        //    reports DockedBesideViewport, preserves server_cam across Server<->Client
        //    switches, and honors Escape menu Leave.
        let mut game = Game::new(None);
        game.keep_game_settings = false;
        game.fixed_dt = None;
        game.play_shows_client = false;
        let saved_server_pos = Vec3::new(12.0, 34.0, 56.0);
        game.cam.pos = saved_server_pos;
        game.start_play_threaded(RunMode::Play, &mut (), false, None);
        assert!(game.is_parallel_play(), "Play Solo with fixed_dt=None must run in parallel mode");
        assert_eq!(
            game.play_client_default_placement(),
            PlayClientDefaultPlacement::DockedBesideViewport
        );
        // Wait for the LocalClientWorker to join.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            game.threaded_step(PlayKeyboard::unfocused(), 1.0 / 60.0, &mut ());
            if game.parallel_client_joined() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "parallel Play Solo client never joined");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Switch Server -> Client -> Server and verify server_cam is preserved.
        game.cam.pos = saved_server_pos;
        game.show_play_target(Side::Client, 0, &mut ());
        game.cam.pos = Vec3::new(-99.0, -88.0, -77.0);
        game.show_play_target(Side::Server, 0, &mut ());
        assert!(
            (game.cam.pos - saved_server_pos).length() < 1e-3,
            "server_cam must be preserved across single-window Server <-> Client switches (got {:?})",
            game.cam.pos
        );
        // Escape menu Leave stops parallel Play cleanly.
        game.show_play_target(Side::Client, 0, &mut ());
        game.play.as_mut().unwrap().game.leave_request = true;
        let leave_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while game.play.is_some() {
            game.threaded_step(PlayKeyboard::unfocused(), 1.0 / 60.0, &mut ());
            assert!(std::time::Instant::now() < leave_deadline, "Escape menu Leave did not stop parallel Play");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // 3. Server & Clients reports UserPreference placement.
        let mut multi = Game::new(None);
        multi.fixed_dt = Some(1.0 / 60.0);
        multi.keep_game_settings = false;
        multi.start_play_multi(2, &mut (), false, None);
        assert_eq!(
            multi.play_client_default_placement(),
            PlayClientDefaultPlacement::UserPreference
        );
        multi.stop_play(&mut ());
    }

    #[test]
    fn guest_disconnect_restores_shown_front_and_stops_cleanly() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let client_doc_id = pair.guest_game.doc.id;
        // Drop the host peer link so the next guest tick hits Err("Play host disconnected").
        pair.peers.clear();
        let err = pair
            .guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &PlayKeyboard::unfocused(), 1.0 / 60.0, true);
        assert!(err.is_err(), "expected disconnect error after host peer dropped");
        assert_eq!(
            pair.guest_game.doc.id, client_doc_id,
            "disconnect error must still restore client doc via shown_front()"
        );
        pair.guest_game.stop_play_now(&mut ());
        assert!(pair.guest_game.play.is_none());
    }

    #[test]
    fn parallel_solo_client_sensor_does_not_leak_to_server_touched() {
        if !studio_path() || rustudio_physics::physics::client_link::off() {
            return;
        }
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().unwrap();
            let sss = doc.find_child(doc.dom.root_ref(), "ServerScriptService").unwrap();
            doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("KillBall")
                    .with_property("Anchored", false)
                    .with_property("CanCollide", true)
                    .with_property("Size", rbx_dom_weak::types::Vector3::new(4.0, 4.0, 4.0))
                    .with_property(
                        "CFrame",
                        rbx_dom_weak::types::CFrame::new(
                            rbx_dom_weak::types::Vector3::new(0.0, 14.0, 0.0),
                            rbx_dom_weak::types::CFrame::identity().orientation,
                        ),
                    ),
            );
            doc.dom.insert(
                sss,
                InstanceBuilder::new("Script")
                    .with_name("KillballScript")
                    .with_property(
                        "Source",
                        r#"
                        local ball = workspace:WaitForChild("KillBall")
                        ball:SetAttribute("Hits", 0)
                        ball.Touched:Connect(function(hit)
                            if not hit.Parent then return end
                            if hit.Name == "ClientOnlySensor" then
                                ball:SetAttribute("Hits", (ball:GetAttribute("Hits") or 0) + 1)
                            end
                        end)
                        "#,
                    ),
            );
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Guest creates a client-local solid floor (activates ClientSim + ClientLinkSync)
        // plus a client-only CanCollide=false sensor right where KillBall falls, over open air
        // at x=500 so standing on ClientOnlyFloor proves ClientLinkSync arrived on Host.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local floor = Instance.new("Part")
                floor.Name = "ClientOnlyFloor"
                floor.Anchored = true
                floor.CanCollide = true
                floor.Size = Vector3.new(32, 2, 32)
                floor.CFrame = CFrame.new(500, 40, 0)
                floor.Parent = workspace

                local sensor = Instance.new("Part")
                sensor.Name = "ClientOnlySensor"
                sensor.Anchored = true
                sensor.CanCollide = false
                sensor.Size = Vector3.new(24, 12, 12)
                sensor.CFrame = CFrame.new(500, 46, 0)
                sensor.Parent = workspace

                local root = game.Players.LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
                if root then
                    root.CFrame = CFrame.new(500, 46, 0)
                end
                "#,
            ),
            None
        );
        // Step so ClientLinkSync delivers both ClientOnlyFloor and ClientOnlySensor to Host.
        for _ in 0..15 {
            pair.step(&kb);
        }
        // Drop KillBall straight through ClientOnlySensor (at x=488..512, y=40..52) on the Host.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local ball = workspace.KillBall
                ball.CFrame = CFrame.new(508, 54, 0)
                ball.AssemblyLinearVelocity = Vector3.zero
                "#,
            ),
            None
        );
        for _ in 0..35 {
            pair.step(&kb);
        }
        let pos = pair.host_root_pos();
        assert!(
            (pos.x - 500.0).abs() < 4.0 && pos.y >= 41.0 && pos.y <= 48.0,
            "character should stand on ClientOnlyFloor via ClientLinkSync, got pos={pos:?}"
        );
        let errs: Vec<&str> = pair
            .host
            .log
            .iter()
            .filter(|e| e.level == rustudio_core::log::Level::Error && e.text.contains("no longer exists"))
            .map(|e| e.text.as_str())
            .collect();
        assert!(errs.is_empty(), "host server Touched must not error on guest client-only sensor: {errs:?}");
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                assert(workspace.KillBall.Position.Y < 46, "KillBall should have fallen through sensor band")
                assert(workspace.KillBall:GetAttribute("Hits") == 0)
                "#,
            ),
            None
        );
    }

    #[test]
    fn parallel_solo_guest_plays_autoplay_and_server_triggered_sounds() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ss = doc
                .find_child(doc.dom.root_ref(), "SoundService")
                .expect("SoundService");
            doc.dom.insert(
                ss,
                InstanceBuilder::new("Sound")
                    .with_name("AutoplayMusic")
                    .with_property("Playing", Variant::Bool(true))
                    .with_property("Looped", Variant::Bool(true))
                    .with_property(
                        "SoundId",
                        rbx_dom_weak::types::ContentId::from("rbxasset://sounds/autoplay-probe.wav"),
                    ),
            );
            doc.dom.insert(
                ss,
                InstanceBuilder::new("Sound")
                    .with_name("ServerSfx")
                    .with_property("Playing", Variant::Bool(false))
                    .with_property("Looped", Variant::Bool(true))
                    .with_property(
                        "SoundId",
                        rbx_dom_weak::types::ContentId::from("rbxasset://sounds/autoplay-probe.wav"),
                    ),
            );
        });
        let kb = PlayKeyboard::unfocused();
        for _ in 0..8 {
            pair.step(&kb);
        }
        // 1. Saved Playing=true Sound autoplays on the Guest.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService"):WaitForChild("AutoplayMusic")
                assert(s.Playing == true, "AutoplayMusic.Playing should be true on Guest")
                assert(s.IsPlaying == true, "AutoplayMusic.IsPlaying should be true on Guest")
                "#,
            ),
            None
        );
        // 2. Server-triggered Play() and Stop() replicate to Guest audio tracks.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"game:GetService("SoundService").ServerSfx:Play()"#,
            ),
            None
        );
        for _ in 0..5 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").ServerSfx
                assert(s.Playing == true and s.IsPlaying == true, "ServerSfx should be playing on Guest")
                "#,
            ),
            None
        );
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"game:GetService("SoundService").ServerSfx:Stop()"#,
            ),
            None
        );
        for _ in 0..5 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").ServerSfx
                assert(s.Playing == false and s.IsPlaying == false, "ServerSfx should stop on Guest")
                "#,
            ),
            None
        );
        // 3. Server-triggered Resume() starts playback on Guest too.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"game:GetService("SoundService").ServerSfx:Resume()"#,
            ),
            None
        );
        for _ in 0..5 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").ServerSfx
                assert(s.Playing == true and s.IsPlaying == true, "ServerSfx:Resume() should play on Guest")
                "#,
            ),
            None
        );
    }

    const REGISTER_TEST_CLIP_LUA: &str = r#"(function()
        local kfs = Instance.new("KeyframeSequence")
        kfs.Loop = true
        for _, t in ipairs({0, 1}) do
            local kf = Instance.new("Keyframe")
            kf.Time = t
            local root = Instance.new("Pose")
            root.Name = "HumanoidRootPart"
            root.Weight = 1
            local lt = Instance.new("Pose")
            lt.Name = "LowerTorso"
            lt.Weight = 1
            lt.CFrame = CFrame.Angles(0, 0, math.rad(60))
            lt.Parent = root
            local ut = Instance.new("Pose")
            ut.Name = "UpperTorso"
            ut.Weight = 1
            ut.CFrame = CFrame.Angles(0, 0, math.rad(60))
            ut.Parent = lt
            local rua = Instance.new("Pose")
            rua.Name = "RightUpperArm"
            rua.Weight = 1
            rua.CFrame = CFrame.Angles(0, 0, math.rad(60))
            rua.Parent = ut
            local torso = Instance.new("Pose")
            torso.Name = "Torso"
            torso.Weight = 1
            torso.CFrame = CFrame.Angles(0, 0, math.rad(60))
            torso.Parent = root
            local rarm = Instance.new("Pose")
            rarm.Name = "Right Arm"
            rarm.Weight = 1
            rarm.CFrame = CFrame.Angles(0, 0, math.rad(60))
            rarm.Parent = torso
            root.Parent = kf
            kf.Parent = kfs
        end
        return game:GetService("KeyframeSequenceProvider"):RegisterKeyframeSequence(kfs)
    end)()"#;

    fn max_motor_angle(game: &mut Game, side: Side, char_expr: &str) -> f32 {
        LocalSoloPair::eval(
            game,
            side,
            &format!(
                r#"(function()
                    local best = 0
                    for _, d in ipairs(({char_expr}):GetDescendants()) do
                        if d:IsA("Motor6D") or d:IsA("AnimationConstraint") then
                            local _, angle = d.Transform:ToAxisAngle()
                            if angle > best then best = angle end
                        end
                    end
                    return best
                end)()"#
            ),
        )
        .parse()
        .expect("numeric max motor angle")
    }

    fn limb_local_pos(game: &mut Game, side: Side, char_expr: &str) -> Vec3 {
        let out = LocalSoloPair::eval(
            game,
            side,
            &format!(
                r#"(function()
                    local ch = {char_expr}
                    local root = ch:FindFirstChild("HumanoidRootPart")
                    local limb = ch:FindFirstChild("RightUpperArm") or ch:FindFirstChild("Right Arm")
                    local p = root.CFrame:PointToObjectSpace(limb.Position)
                    return string.format("%f,%f,%f", p.X, p.Y, p.Z)
                end)()"#
            ),
        );
        let v: Vec<f32> = out.split(',').filter_map(|p| p.trim().parse().ok()).collect();
        assert_eq!(v.len(), 3, "limb local pos ({char_expr}): {out}");
        Vec3::new(v[0], v[1], v[2])
    }

    fn playing_track_count(game: &mut Game, side: Side, char_expr: &str, anim_id: &str) -> usize {
        LocalSoloPair::eval(
            game,
            side,
            &format!(
                r#"(function()
                    local animator = ({char_expr}).Humanoid:FindFirstChildOfClass("Animator")
                    local n = 0
                    for _, t in ipairs(animator:GetPlayingAnimationTracks()) do
                        if t.Animation and t.Animation.AnimationId == {anim_id:?} then
                            n += 1
                        end
                    end
                    return n
                end)()"#
            ),
        )
        .parse()
        .expect("numeric playing track count")
    }

    #[test]
    fn parallel_solo_client_animation_poses_server_character() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Register identical clips on Host Server and Guest Client (local temp ids).
        let id_srv = LocalSoloPair::eval(&mut pair.host, Side::Server, REGISTER_TEST_CLIP_LUA);
        let id_cli = LocalSoloPair::eval(&mut pair.guest_game, Side::Client, REGISTER_TEST_CLIP_LUA);
        assert_eq!(id_srv, id_cli);
        assert!(!id_srv.is_empty());

        let srv_char = "game.Players:GetPlayers()[1].Character";
        let rest_limb = limb_local_pos(&mut pair.host, Side::Server, srv_char);

        // Guest plays the animation on its own character Animator.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                &format!(
                    r#"
                    local lp = game.Players.LocalPlayer
                    local anim = Instance.new("Animation")
                    anim.AnimationId = {id_cli:?}
                    local animator = lp.Character.Humanoid:FindFirstChildOfClass("Animator")
                    local track = animator:LoadAnimation(anim)
                    track.Priority = Enum.AnimationPriority.Action4
                    track:Play(0, 1, 1)
                    _G.testTrack = track
                    "#
                ),
            ),
            None
        );

        for _ in 0..8 {
            pair.step(&kb);
        }

        assert_eq!(
            playing_track_count(&mut pair.host, Side::Server, srv_char, &id_srv),
            1,
            "server Animator should mirror client-played track"
        );
        let srv_angle = max_motor_angle(&mut pair.host, Side::Server, srv_char);
        assert!(
            srv_angle > 0.5,
            "server Motor6D.Transform should be rotated by client track, got {srv_angle}"
        );
        let posed_limb = limb_local_pos(&mut pair.host, Side::Server, srv_char);
        let limb_shift = (posed_limb - rest_limb).length();
        assert!(
            limb_shift > 0.5,
            "server limb Part.CFrame must move from rest pose (rest={rest_limb:?}, posed={posed_limb:?}, shift={limb_shift:.3})"
        );

        // Stopping the track on Guest stops it on Server and returns the limb toward rest pose.
        assert_eq!(pair.guest_game.run_luau(Side::Client, "_G.testTrack:Stop(0.05)"), None);
        for _ in 0..12 {
            pair.step(&kb);
        }
        assert_eq!(
            playing_track_count(&mut pair.host, Side::Server, srv_char, &id_srv),
            0,
            "server Animator should stop mirrored track when client stops it"
        );
        let after_stop_limb = limb_local_pos(&mut pair.host, Side::Server, srv_char);
        assert!(
            (after_stop_limb - rest_limb).length() < 0.25,
            "server limb Part.CFrame should return near rest pose after Stop (rest={rest_limb:?}, after={after_stop_limb:?})"
        );
    }

    #[test]
    fn parallel_multi_guest_animation_poses_server_and_other_guest_without_echo() {
        let mut host = Game::new(None);
        host.fixed_dt = Some(1.0 / 60.0);
        host.keep_game_settings = false;
        host.doc.ensure_services();
        let ws = host.doc.workspace().unwrap();
        host.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Baseplate")
                .with_property("Anchored", true)
                .with_property("Size", Vector3::new(256.0, 2.0, 256.0))
                .with_property(
                    "CFrame",
                    CFrame::new(Vector3::new(0.0, -1.0, 0.0), CFrame::identity().orientation),
                ),
        );
        host.start_play_multi_hosted(2, &mut (), false, None);
        let mut peers = Vec::new();
        let mut guests: Vec<(Game, Guest)> = Vec::new();
        for i in 0..2 {
            let (peer_link, guest_link) = local_pair();
            let slot = host.add_play_slot(&mut (), true).expect("multi hosted slot");
            let id = host.play.as_ref().unwrap().client_ids[slot];
            peers.push(Peer::new_local(id, peer_link));
            let mut g_game = Game::new(None);
            g_game.fixed_dt = Some(1.0 / 60.0);
            g_game.keep_game_settings = false;
            let guest = Guest::new_local(guest_link, format!("Player{}", i + 1), None);
            guests.push((g_game, guest));
        }
        host.server_front();
        if let Some(s) = host.play.as_mut() {
            s.showing = Side::Server;
        }
        host.sync_audio_mutes();
        host.shown_front();

        let kb = PlayKeyboard::unfocused();
        let step_all = |host: &mut Game, peers: &mut Vec<Peer>, guests: &mut [(Game, Guest)]| {
            let dt = 1.0 / 60.0;
            receive_local_peers(host, peers, &mut ());
            host.step_play(dt, &mut (), &kb, false);
            publish_local_peers(host, peers, &mut ());
            for (g_game, guest) in guests.iter_mut() {
                let _ = guest
                    .tick_with_keyboard(g_game, &mut (), &kb, dt, true)
                    .expect("guest tick");
            }
        };

        // Wait until both Player1 and Player2 characters exist on Server and both Guests.
        let mut ready = false;
        for _ in 0..160 {
            step_all(&mut host, &mut peers, &mut guests);
            let srv_ok = LocalSoloPair::eval(
                &mut host,
                Side::Server,
                "tostring(workspace:FindFirstChild('Player1') ~= nil and workspace:FindFirstChild('Player2') ~= nil)",
            ) == "true";
            let g0_ok = guests[0].0.play.is_some()
                && LocalSoloPair::eval(
                    &mut guests[0].0,
                    Side::Client,
                    "tostring(workspace:FindFirstChild('Player1') ~= nil and workspace:FindFirstChild('Player2') ~= nil)",
                ) == "true";
            let g1_ok = guests[1].0.play.is_some()
                && LocalSoloPair::eval(
                    &mut guests[1].0,
                    Side::Client,
                    "tostring(workspace:FindFirstChild('Player1') ~= nil and workspace:FindFirstChild('Player2') ~= nil)",
                ) == "true";
            if srv_ok && g0_ok && g1_ok {
                ready = true;
                break;
            }
        }
        assert!(ready, "both multi-guest characters must spawn on server and guests");
        for _ in 0..20 {
            step_all(&mut host, &mut peers, &mut guests);
        }

        let id_srv = LocalSoloPair::eval(&mut host, Side::Server, REGISTER_TEST_CLIP_LUA);
        let id_g0 = LocalSoloPair::eval(&mut guests[0].0, Side::Client, REGISTER_TEST_CLIP_LUA);
        let id_g1 = LocalSoloPair::eval(&mut guests[1].0, Side::Client, REGISTER_TEST_CLIP_LUA);
        assert_eq!(id_srv, id_g0);
        assert_eq!(id_srv, id_g1);

        let rest_srv = limb_local_pos(&mut host, Side::Server, "workspace.Player1");
        let rest_g1 = limb_local_pos(&mut guests[1].0, Side::Client, "workspace.Player1");

        // Guest 0 (Player1) plays the animation on its own character.
        assert_eq!(
            guests[0].0.run_luau(
                Side::Client,
                &format!(
                    r#"
                    local anim = Instance.new("Animation")
                    anim.AnimationId = {id_g0:?}
                    local animator = game.Players.LocalPlayer.Character.Humanoid:FindFirstChildOfClass("Animator")
                    local track = animator:LoadAnimation(anim)
                    track.Priority = Enum.AnimationPriority.Action4
                    track:Play(0, 1, 1)
                    _G.p1Track = track
                    "#
                ),
            ),
            None
        );

        for _ in 0..10 {
            step_all(&mut host, &mut peers, &mut guests);
        }

        // Server poses Player1 (both Transform and limb Part.CFrame).
        assert_eq!(playing_track_count(&mut host, Side::Server, "workspace.Player1", &id_srv), 1);
        assert!(max_motor_angle(&mut host, Side::Server, "workspace.Player1") > 0.5);
        let posed_srv = limb_local_pos(&mut host, Side::Server, "workspace.Player1");
        assert!(
            (posed_srv - rest_srv).length() > 0.5,
            "server Player1 limb CFrame should animate (rest={rest_srv:?}, posed={posed_srv:?})"
        );

        // Guest 1 (Player2) mirrors Player1's animation and poses Player1's limbs.
        assert_eq!(playing_track_count(&mut guests[1].0, Side::Client, "workspace.Player1", &id_g1), 1);
        assert!(max_motor_angle(&mut guests[1].0, Side::Client, "workspace.Player1") > 0.5);
        let posed_g1 = limb_local_pos(&mut guests[1].0, Side::Client, "workspace.Player1");
        assert!(
            (posed_g1 - rest_g1).length() > 0.5,
            "Guest 2 should pose Player1 limbs from replicated track (rest={rest_g1:?}, posed={posed_g1:?})"
        );

        // Guest 0 (originator) does not get an echoed duplicate track.
        assert_eq!(
            playing_track_count(&mut guests[0].0, Side::Client, "game.Players.LocalPlayer.Character", &id_g0),
            1,
            "originating guest must not receive echoed duplicate track"
        );

        // Stopping on Guest 0 stops on Server and Guest 1.
        assert_eq!(guests[0].0.run_luau(Side::Client, "_G.p1Track:Stop(0)"), None);
        for _ in 0..10 {
            step_all(&mut host, &mut peers, &mut guests);
        }
        assert_eq!(playing_track_count(&mut host, Side::Server, "workspace.Player1", &id_srv), 0);
        assert_eq!(playing_track_count(&mut guests[1].0, Side::Client, "workspace.Player1", &id_g1), 0);
    }

    #[test]
    fn parallel_solo_server_played_animation_poses_server_and_client() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        let id_srv = LocalSoloPair::eval(&mut pair.host, Side::Server, REGISTER_TEST_CLIP_LUA);
        let id_cli = LocalSoloPair::eval(&mut pair.guest_game, Side::Client, REGISTER_TEST_CLIP_LUA);
        assert_eq!(id_srv, id_cli);

        let srv_char = "game.Players:GetPlayers()[1].Character";
        let cli_char = "game.Players.LocalPlayer.Character";
        let rest_srv = limb_local_pos(&mut pair.host, Side::Server, srv_char);
        let rest_cli = limb_local_pos(&mut pair.guest_game, Side::Client, cli_char);

        // Server script plays an animation directly on the player's character Animator.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                &format!(
                    r#"
                    local anim = Instance.new("Animation")
                    anim.AnimationId = {id_srv:?}
                    local animator = game.Players:GetPlayers()[1].Character.Humanoid:FindFirstChildOfClass("Animator")
                    local track = animator:LoadAnimation(anim)
                    track.Priority = Enum.AnimationPriority.Action4
                    track:Play(0, 1, 1)
                    _G.srvTrack = track
                    "#
                ),
            ),
            None
        );

        for _ in 0..8 {
            pair.step(&kb);
        }

        // Server immediately poses the player's character from its own Animator.
        assert_eq!(playing_track_count(&mut pair.host, Side::Server, srv_char, &id_srv), 1);
        assert!(max_motor_angle(&mut pair.host, Side::Server, srv_char) > 0.5);
        let posed_srv = limb_local_pos(&mut pair.host, Side::Server, srv_char);
        assert!(
            (posed_srv - rest_srv).length() > 0.5,
            "server-played animation must pose server limb CFrame (rest={rest_srv:?}, posed={posed_srv:?})"
        );

        // Guest receives the server-started animation and poses the character too.
        assert_eq!(playing_track_count(&mut pair.guest_game, Side::Client, cli_char, &id_cli), 1);
        assert!(max_motor_angle(&mut pair.guest_game, Side::Client, cli_char) > 0.5);
        let posed_cli = limb_local_pos(&mut pair.guest_game, Side::Client, cli_char);
        assert!(
            (posed_cli - rest_cli).length() > 0.5,
            "server-played animation must pose client limb CFrame (rest={rest_cli:?}, posed={posed_cli:?})"
        );
    }
}
