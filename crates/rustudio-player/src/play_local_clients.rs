//! Dedicated per-client worker threads for in-process multi-client Play.
//!
//! Each `LocalClientWorker` creates and permanently owns its own `Game`,
//! `!Send` `mlua::Lua` client VM, `Guest` (`GuestLink::Local`), and
//! `SnapshotSource` on an OS thread (`rustudio-client-N`), communicating with
//! the server (`PlayWorker`) via zero-copy in-process `mpsc` channels and with
//! the main UI thread via non-blocking command/mailbox channels.

use std::collections::HashMap;
use std::io;
use std::sync::{
    mpsc::{self, Receiver, Sender, SyncSender},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use rustudio_core::time::{Duration, Instant};

use egui::Rect;
use rbx_dom_weak::types::Ref;
use rustudio_core::log::LogLine;
use rustudio_engine::{
    gui::{GuiBox, GuiEvent},
    runtime::Side,
};
use rustudio_render::snapshot::{RenderSnapshot, SnapshotSource};

use crate::{
    game::{Game, GameHost, InputFlip},
    keys::PhysicalKeys,
    play::{
        game::{Flash, PlayInput},
        network::{Guest, GuestLink},
        PlayKeyboard,
    },
};

use super::{apply_doc_edits, EditorEdit, PlayView, WorkerHost};

/// Target step interval for focused / viewed / full-quality client threads (~120 Hz).
const ACTIVE_CLIENT_STEP: Duration = Duration::from_millis(8);
/// Minimum spacing between event-driven wake steps so back-to-back host publishes
/// never busy-spin the client thread while still keeping wake latency < 1 ms.
const MIN_WAKE_STEP: Duration = Duration::from_millis(1);
/// Target step interval for unfocused background multi-window client threads (~30 Hz).
const BG_CLIENT_STEP: Duration = Duration::from_millis(33);
/// Poll interval while waiting for the server's initial `WelcomeDoc`.
const JOIN_POLL: Duration = Duration::from_millis(1);

pub(super) struct ClientInitCfg {
    pub viewport_rect: Rect,
    pub native_safe_insets: [f32; 4],
    pub device: Option<crate::device_view::DeviceView>,
    pub input_flip: InputFlip,
    pub controller_on: bool,
    pub keep_game_settings: bool,
    pub multi_window: bool,
    pub default_full_quality: bool,
    pub needs_snapshot: bool,
    pub is_focused: bool,
    pub audible: bool,
    pub avatar: Option<rustudio_engine::avatar::AvatarLook>,
    pub account: crate::account::Account,
    pub place_path: Option<std::path::PathBuf>,
}

pub(super) struct ClientInputFrame {
    pub keyboard: PlayKeyboard,
    pub phys: PhysicalKeys,
    pub viewport: Rect,
    pub native_safe_insets: [f32; 4],
    pub device: Option<crate::device_view::DeviceView>,
    pub input_flip: InputFlip,
    pub controller_on: bool,
    pub frame_no: u64,
    pub profile_lua: bool,
    pub events: PlayInput,
    pub gui_events: Vec<GuiEvent>,
    pub gui_layout: Option<HashMap<Ref, GuiBox>>,
    pub mouse_delta: glam::Vec2,
    pub mouse_moved: bool,
    pub mouse_move_processed: bool,
    pub mouse_buttons: Vec<(u8, bool, bool)>,
    pub touch_input: Vec<(crate::touch::TouchEvent, bool)>,
    pub wheel: Vec<f32>,
    pub wheel_processed: bool,
    pub menu_open: bool,
    pub menu_events: Vec<bool>,
    pub settings: Vec<String>,
    pub reset: bool,
    pub leave: bool,
    pub key_taps: Vec<(egui::Key, bool)>,
    pub active: bool,
    pub edits: Vec<EditorEdit>,
    pub is_focused: bool,
    pub needs_snapshot: bool,
    pub full_quality: bool,
    pub audible: bool,
}

pub(super) enum ClientCmd {
    Input(Box<ClientInputFrame>),
    SetMode {
        needs_snapshot: bool,
        is_focused: bool,
        full_quality: bool,
        audible: bool,
        profile_lua: bool,
    },
    /// Coalesced event-driven wake from `PeerLink::Local` when a new `HostMsg` arrives.
    Wake,
    Edits(Vec<EditorEdit>),
    EvalLuau {
        code: String,
        identity: u8,
        reply: SyncSender<Option<String>>,
    },
    ResetSnapshot {
        reply: SyncSender<Option<ClientPublishedFrame>>,
    },
    TakeLuaProfile {
        reply: SyncSender<Vec<(String, f64, u64)>>,
    },
    TakeApiProfile {
        reply: SyncSender<Vec<(String, f64, u64)>>,
    },
    Shutdown,
}

pub(super) struct ClientPublishedFrame {
    pub client_id: u64,
    pub name: String,
    pub snapshot: Option<RenderSnapshot>,
    pub view: PlayView,
    pub mouse_behavior: u32,
    pub mouse_icon: bool,
    pub camera_scriptable: bool,
    pub cursor_image: Option<String>,
    pub clickable: bool,
    pub kicked: Option<String>,
    pub core_scripts_active: bool,
    pub chat_on: bool,
    pub topbar_inset: Option<rustudio_engine::ltypes::LRect>,
    pub flashes: Vec<Flash>,
    pub has_character: bool,
    pub leave_requested: bool,
}

/// Maximum queued delta snapshots waiting for the UI thread; once full, the
/// client thread keeps simulating at full rate and defers the next snapshot
/// capture until the UI thread drains (so deltas are never dropped out of order).
const MAX_QUEUED_CLIENT_SNAPSHOTS: usize = 4;

#[derive(Default)]
pub(super) struct ClientMailbox {
    /// Ordered client frames awaiting application on the UI thread (deltas must
    /// be applied in order; a `Replace` snapshot supersedes any queued deltas).
    pub frames: Vec<ClientPublishedFrame>,
    pub log: Vec<LogLine>,
    pub scopes: Vec<(&'static str, f64, u64)>,
    pub terrain_lod: Vec<rustudio_core::terrain::LodMesh>,
    pub joined: bool,
    pub disconnected: Option<String>,
}

pub(super) struct LocalClientWorker {
    pub client_id: u64,
    pub name: String,
    cmd_tx: Option<Sender<ClientCmd>>,
    pub mailbox: Arc<Mutex<ClientMailbox>>,
    thread: Option<JoinHandle<()>>,
}

struct PendingClientInput {
    keyboard: PlayKeyboard,
    carried_taps: (bool, bool),
    is_focused: bool,
    needs_snapshot: bool,
    full_quality: bool,
    audible: bool,
    multi_window: bool,
    queued_edits: Vec<EditorEdit>,
}

impl PendingClientInput {
    fn new(cfg: &ClientInitCfg) -> Self {
        Self {
            keyboard: PlayKeyboard::unfocused(),
            carried_taps: (false, false),
            is_focused: cfg.is_focused,
            needs_snapshot: cfg.needs_snapshot,
            full_quality: cfg.default_full_quality,
            audible: cfg.audible,
            multi_window: cfg.multi_window,
            queued_edits: Vec::new(),
        }
    }

    fn sync_audio(&self, game: &mut Game) {
        if let Some(s) = game.play.as_mut() {
            if s.guest_audible_override != Some(self.audible) {
                s.guest_audible_override = Some(self.audible);
                game.sync_audio_mutes();
            }
        }
    }

    fn apply_frame(&mut self, game: &mut Game, frame: ClientInputFrame) {
        rustudio_core::bench::set_lua_profiling(frame.profile_lua);
        self.is_focused = frame.is_focused;
        self.needs_snapshot = frame.needs_snapshot;
        self.full_quality = frame.full_quality;
        self.audible = frame.audible;
        self.sync_audio(game);
        let taps = frame.keyboard.taps();
        self.carried_taps.0 |= taps.0;
        self.carried_taps.1 |= taps.1;
        self.keyboard = frame.keyboard;
        game.phys = frame.phys;
        if frame.viewport != Rect::NOTHING {
            game.viewport_rect = frame.viewport;
        }
        game.native_safe_insets = frame.native_safe_insets;
        game.device = frame.device;
        game.input_flip = frame.input_flip;
        game.controller_on = frame.controller_on;
        game.frame_no = frame.frame_no;
        if !frame.edits.is_empty() {
            self.queued_edits.extend(frame.edits);
        }
        if let Some(s) = game.play.as_mut() {
            if let Some(w) = s.client.as_mut().and_then(|c| c.world.as_mut()) {
                if frame.viewport != Rect::NOTHING {
                    w.input.view_size = [frame.viewport.width(), frame.viewport.height()];
                }
            }
            let pointer = frame.events.pointer.map(|p| game.resolve_play_pointer(p));
            let ray_clicks = frame
                .events
                .ray_clicks
                .into_iter()
                .filter_map(|(p, btn)| game.resolve_play_pointer(p).click.map(|(r, at)| (r, at, btn)))
                .collect::<Vec<_>>();
            let s = game.play.as_mut().unwrap();
            let p = &mut s.game;
            if pointer.is_some() {
                p.input.pointer = pointer;
            }
            p.input.clicks.extend(frame.events.clicks);
            p.input.clicks.extend(ray_clicks);
            p.input.buttons.extend(frame.events.buttons);
            p.input.chat.extend(frame.events.chat);
            p.input.slots.extend(frame.events.slots);
            p.input.slot_moves.extend(frame.events.slot_moves);
            p.input.drop_tool |= frame.events.drop_tool;
            p.gui_events.extend(frame.gui_events);
            if let Some(layout) = frame.gui_layout {
                p.gui_layout = layout;
            }
            s.mouse_delta += frame.mouse_delta;
            s.mouse_moved |= frame.mouse_moved;
            s.mouse_move_processed |= frame.mouse_move_processed;
            p.uis_mouse.extend(frame.mouse_buttons);
            p.touch_input.extend(frame.touch_input);
            s.wheel.extend(frame.wheel);
            s.wheel_processed |= frame.wheel_processed;
            p.menu_open = frame.menu_open;
            p.menu_events.extend(frame.menu_events);
            p.menu.lua.extend(frame.settings);
            p.reset_request |= frame.reset;
            p.leave_request |= frame.leave;
            p.key_taps.extend(frame.key_taps);
            if frame.active {
                p.last_activity = s.time;
            }
        }
    }

    fn take_keyboard(&mut self) -> PlayKeyboard {
        let mut kb = std::mem::replace(&mut self.keyboard, PlayKeyboard::unfocused());
        // Preserve held state by keeping a copy of non-edge flags for subsequent
        // frames until the next UI Input arrives.
        let mut next = PlayKeyboard::unfocused();
        next.copy_held_from(&kb);
        self.keyboard = next;
        kb.add_taps(std::mem::take(&mut self.carried_taps));
        kb
    }
}

fn capture_client_frame(
    game: &mut Game,
    source: &mut SnapshotSource,
    client_id: u64,
    name: &str,
    capture_snapshot: bool,
) -> Option<ClientPublishedFrame> {
    game.play.as_ref()?;
    let (chat_on, topbar_inset) = game.play_topbar();
    let (backpack_on, emotes_on, settings) = game
        .with_play_side(Side::Client, |rt, _, _| {
            let (backpack_on, emotes_on) = rt.world_mut().map_or((true, true), |w| {
                (!w.core_gui_off.contains("Backpack"), !w.core_gui_off.contains("EmotesMenu"))
            });
            let settings = crate::play::game::game_menu::user_game_settings(&rt.lua);
            (backpack_on, emotes_on, settings)
        })
        .unwrap_or((true, true, None));
    let status = game.play_status().unwrap_or_default();
    let has_character = game.play_has_character();
    let hotbar = game.play_hotbar();
    let s = game.play.as_ref()?;
    let view = PlayView {
        has_character,
        skip: Default::default(),
        chat_on,
        topbar_inset,
        backpack_on,
        emotes_on,
        hotbar,
        status,
        settings,
    };
    let mouse_behavior = s.mouse_behavior;
    let mouse_icon = s.mouse_icon;
    let camera_scriptable = s.camera_scriptable;
    let cursor_image = s.cursor_image.clone();
    let clickable = s.game.clickable;
    let kicked = s.game.kicked.clone();
    let core_scripts_active = s.game.core_scripts_active;
    let flashes = s.game.flashes.clone();
    let leave_requested = s.game.leave_request
        || s.client
            .as_ref()
            .and_then(|c| c.world.as_ref())
            .is_some_and(|w| w.shutdown_requested);
    let snapshot = if capture_snapshot {
        Some(source.capture(&mut game.doc, &game.cam))
    } else {
        None
    };
    Some(ClientPublishedFrame {
        client_id,
        name: name.to_string(),
        snapshot,
        view,
        mouse_behavior,
        mouse_icon,
        camera_scriptable,
        cursor_image,
        clickable,
        kicked,
        core_scripts_active,
        chat_on,
        topbar_inset,
        flashes,
        has_character,
        leave_requested,
    })
}

impl LocalClientWorker {
    pub(super) fn spawn(
        client_id: u64,
        name: String,
        guest_link: GuestLink,
        hooks: Box<dyn GameHost + Send>,
        cfg: ClientInitCfg,
    ) -> io::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>();
        let wake = guest_link.wake_handle();
        if let Some(w) = wake.as_ref() {
            let wake_tx = cmd_tx.clone();
            w.bind(move || {
                let _ = wake_tx.send(ClientCmd::Wake);
            });
        }
        let mailbox = Arc::new(Mutex::new(ClientMailbox::default()));
        let mb = Arc::clone(&mailbox);
        let thread_name = format!("rustudio-client-{client_id}");
        let cname = name.clone();
        let thread = thread::Builder::new()
            .name(thread_name)
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                run_client_thread(client_id, cname, guest_link, wake, hooks, cfg, cmd_rx, mb);
            })?;
        Ok(Self {
            client_id,
            name,
            cmd_tx: Some(cmd_tx),
            mailbox,
            thread: Some(thread),
        })
    }

    pub(super) fn send(&self, cmd: ClientCmd) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(cmd);
        }
    }

    pub(super) fn eval_luau(&self, code: String, identity: u8) -> Option<String> {
        let tx = self.cmd_tx.as_ref()?;
        let (reply, rx) = mpsc::sync_channel(1);
        tx.send(ClientCmd::EvalLuau { code, identity, reply }).ok()?;
        rx.recv().ok().flatten()
    }

    pub(super) fn reset_and_capture(&self) -> Option<ClientPublishedFrame> {
        let tx = self.cmd_tx.as_ref()?;
        let (reply, rx) = mpsc::sync_channel(1);
        tx.send(ClientCmd::ResetSnapshot { reply }).ok()?;
        rx.recv().ok().flatten()
    }

    pub(super) fn take_lua_profile(&self) -> Vec<(String, f64, u64)> {
        let Some(tx) = &self.cmd_tx else { return Vec::new() };
        let (reply, rx) = mpsc::sync_channel(1);
        if tx.send(ClientCmd::TakeLuaProfile { reply }).is_err() {
            return Vec::new();
        }
        rx.recv().unwrap_or_default()
    }

    pub(super) fn take_api_profile(&self) -> Vec<(String, f64, u64)> {
        let Some(tx) = &self.cmd_tx else { return Vec::new() };
        let (reply, rx) = mpsc::sync_channel(1);
        if tx.send(ClientCmd::TakeApiProfile { reply }).is_err() {
            return Vec::new();
        }
        rx.recv().unwrap_or_default()
    }

    /// Signals the client thread to exit without blocking yet (so multiple
    /// client threads can shut down concurrently before `join`).
    pub(super) fn signal_shutdown(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(ClientCmd::Shutdown);
        }
    }

    /// Joins the client thread and drains any final logs.
    pub(super) fn join(mut self) -> Vec<LogLine> {
        self.signal_shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.mailbox
            .lock()
            .map(|mut mb| std::mem::take(&mut mb.log))
            .unwrap_or_default()
    }
}

impl Drop for LocalClientWorker {
    fn drop(&mut self) {
        self.signal_shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run_client_thread(
    client_id: u64,
    name: String,
    guest_link: GuestLink,
    wake: Option<Arc<crate::play::network::LocalWake>>,
    hooks: Box<dyn GameHost + Send>,
    cfg: ClientInitCfg,
    cmd_rx: Receiver<ClientCmd>,
    mailbox: Arc<Mutex<ClientMailbox>>,
) {
    let mut game = Game::new(None);
    game.is_play_worker_game = true;
    game.doc.path = cfg.place_path.clone();
    game.viewport_rect = cfg.viewport_rect;
    game.native_safe_insets = cfg.native_safe_insets;
    game.device = cfg.device.clone();
    game.input_flip = cfg.input_flip;
    game.controller_on = cfg.controller_on;
    game.keep_game_settings = cfg.keep_game_settings;

    let mut host = WorkerHost {
        hooks,
        end_test: None,
        local_peers: Vec::new(),
    };
    let mut guest = Guest::new_local(guest_link, name.clone(), cfg.avatar.clone());
    let mut source = SnapshotSource::default();
    let mut pending = PendingClientInput::new(&cfg);
    game.account = cfg.account;
    game.assets.set_client(game.account.shared_client());
    let mut joined = false;
    let mut last_step = Instant::now();
    let mut next_step_at = last_step;

    'outer: loop {
        // Wait until next step deadline, an urgent UI command, or an event-driven
        // `LocalWake` from `PeerLink::Local::send_update` / `send_welcome_doc`.
        let active_client =
            pending.is_focused || pending.full_quality || (!pending.multi_window && pending.needs_snapshot);
        loop {
            let now = Instant::now();
            let wait = if !joined {
                JOIN_POLL
            } else {
                next_step_at.saturating_duration_since(now)
            };
            if wait.is_zero() {
                break;
            }
            match cmd_rx.recv_timeout(wait) {
                Ok(ClientCmd::Wake) => {
                    if let Some(w) = wake.as_ref() {
                        w.clear();
                    }
                    if !joined || (active_client && last_step.elapsed() >= MIN_WAKE_STEP) {
                        break;
                    }
                }
                Ok(cmd) => {
                    let urgent = matches!(cmd, ClientCmd::Input(_));
                    if handle_cmd(cmd, &mut game, &mut source, &mut pending, &mailbox, client_id, &name) {
                        break 'outer;
                    }
                    if urgent && (!joined || last_step.elapsed() >= MIN_WAKE_STEP) {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break 'outer,
            }
        }
        // Drain any remaining queued commands before stepping.
        if let Some(w) = wake.as_ref() {
            w.clear();
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            if handle_cmd(cmd, &mut game, &mut source, &mut pending, &mailbox, client_id, &name) {
                break 'outer;
            }
        }
        // Apply any deferred Explorer edits once joined.
        if joined && !pending.queued_edits.is_empty() {
            let edits = std::mem::take(&mut pending.queued_edits);
            game.with_play_side(Side::Client, |rt, _, _| apply_doc_edits(rt, edits));
        }

        let step_start = Instant::now();
        // The real elapsed time: wakes may step after MIN_WAKE_STEP (1 ms), and
        // a 1/240 s floor here ran the client's clock and animations fast.
        let dt = step_start
            .duration_since(last_step)
            .as_secs_f32()
            .min(rustudio_core::mech::MAX_FRAME_DT);
        last_step = step_start;

        let kb = pending.take_keyboard();
        let step_result = {
            let _scope = rustudio_core::bench::scope("client_step");
            game.poll_assets();
            guest.tick_with_keyboard(&mut game, &mut host, &kb, dt, pending.is_focused)
        };
        match step_result {
            Ok(is_joined) => {
                if is_joined && !joined {
                    joined = true;
                    pending.sync_audio(&mut game);
                    game.sync_view_size();
                }
                if joined {
                    let queue_has_room = mailbox
                        .lock()
                        .map(|mb| mb.frames.len() < MAX_QUEUED_CLIENT_SNAPSHOTS)
                        .unwrap_or(false);
                    let want_snap = (pending.needs_snapshot || !source.has_captured()) && queue_has_room;
                    let frame = {
                        let _cap = rustudio_core::bench::scope("client_capture");
                        capture_client_frame(&mut game, &mut source, client_id, &name, want_snap)
                    };
                    let log = std::mem::take(&mut game.log);
                    let scopes = rustudio_core::bench::take_sections();
                    let terrain_lod = game.mesh_terrain_lod();
                    if let Ok(mut mb) = mailbox.lock() {
                        mb.joined = true;
                        if let Some(frame) = frame {
                            if frame.snapshot.as_ref().is_some_and(|s| s.replaces_document()) {
                                mb.frames.clear();
                            }
                            if frame.snapshot.is_some() {
                                mb.frames.push(frame);
                            } else if let Some(last) = mb.frames.last_mut().filter(|f| f.snapshot.is_none()) {
                                *last = frame;
                            } else if mb.frames.is_empty() {
                                mb.frames.push(frame);
                            }
                        }
                        if !log.is_empty() {
                            mb.log.extend(log);
                        }
                        if !scopes.is_empty() {
                            mb.scopes.extend(scopes);
                        }
                        if !terrain_lod.is_empty() {
                            mb.terrain_lod.extend(terrain_lod);
                        }
                    }
                }
            }
            Err(err) => {
                if let Ok(mut mb) = mailbox.lock() {
                    mb.log.extend(std::mem::take(&mut game.log));
                    mb.disconnected = Some(err);
                }
                break 'outer;
            }
        }

        let interval = if pending.is_focused || pending.full_quality || (!pending.multi_window && pending.needs_snapshot) {
            ACTIVE_CLIENT_STEP
        } else {
            BG_CLIENT_STEP
        };
        next_step_at = step_start + interval;
    }

    game.stop_play_now(&mut host);
    if let Ok(mut mb) = mailbox.lock() {
        mb.log.extend(std::mem::take(&mut game.log));
    }
}

fn handle_cmd(
    cmd: ClientCmd,
    game: &mut Game,
    source: &mut SnapshotSource,
    pending: &mut PendingClientInput,
    mailbox: &Arc<Mutex<ClientMailbox>>,
    client_id: u64,
    name: &str,
) -> bool {
    match cmd {
        ClientCmd::Input(frame) => {
            pending.apply_frame(game, *frame);
        }
        ClientCmd::SetMode {
            needs_snapshot,
            is_focused,
            full_quality,
            audible,
            profile_lua,
        } => {
            rustudio_core::bench::set_lua_profiling(profile_lua);
            pending.needs_snapshot = needs_snapshot;
            pending.is_focused = is_focused;
            pending.full_quality = full_quality;
            pending.audible = audible;
            pending.sync_audio(game);
        }
        ClientCmd::Wake => {}
        ClientCmd::Edits(edits) => {
            if game.play.is_some() {
                game.with_play_side(Side::Client, |rt, _, _| apply_doc_edits(rt, edits));
            } else {
                pending.queued_edits.extend(edits);
            }
        }
        ClientCmd::EvalLuau { code, identity, reply } => {
            let res = if game.play.is_some() {
                game.run_luau_as(Side::Client, &code, identity)
            } else {
                Some("Client has not joined yet".into())
            };
            let _ = reply.send(res);
        }
        ClientCmd::ResetSnapshot { reply } => {
            if let Ok(mut mb) = mailbox.lock() {
                mb.frames.clear();
            }
            *source = SnapshotSource::default();
            let frame = if game.play.is_some() {
                capture_client_frame(game, source, client_id, name, true)
            } else {
                None
            };
            let _ = reply.send(frame);
        }
        ClientCmd::TakeLuaProfile { reply } => {
            let _ = reply.send(rustudio_core::bench::take_lua());
        }
        ClientCmd::TakeApiProfile { reply } => {
            let _ = reply.send(rustudio_core::bench::take_api());
        }
        ClientCmd::Shutdown => return true,
    }
    false
}
