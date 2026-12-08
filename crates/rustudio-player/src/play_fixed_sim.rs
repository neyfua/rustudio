//! Play under fixed simulation (Workspace.UseFixedSimulation, and every
//! AuthorityMode Server place: rustudio_core::authority, fixed_sim.rs).
//!
//! Each rendered frame runs `k` whole 1/60 s simulation frames
//! (`FixedSim::advance`, at most 4). Studio 0.749's order (measured), on
//! Play's split frame (the world's last step runs as a job and its frame
//! ends at the next display boundary, play.rs `step_play`):
//!
//! - k ≥ 1: PreAnimation(k/60), Stepped, PreSimulation(k/60); then for
//!   each simulation frame f: the BindToAnimation callbacks (server, then
//!   client), the Animators (1/60), stepHumanoid (`hum_pre(1/60)`) and the
//!   other Humanoids, the BindToSimulation callbacks (server, then
//!   client), the pose, and exactly four 240 Hz world ticks (inline for all
//!   but the last frame, which runs as today's job); after the join
//!   PostSimulation(k/60) and Heartbeat(the rendered frame).
//! - k = 0: no PreAnimation, PreSimulation, world step or PostSimulation:
//!   Heartbeat, the scripts' step and replication only (and the client's
//!   RenderStepped / PreRender).
//!
//! Classic places never come here.

use super::*;
use rustc_hash::FxHashMap;
use rustudio_engine::prediction::{self, FrameSnapshot, InstanceMisprediction, PartPhysicsState};
use rustudio_engine::runtime::BindKind;

/// Authoritative server state of one predicted instance at a given sim frame
/// (buffered in `PlaySession::sa_server_snapshots` when `sa_latency_frames > 0`).
#[derive(Clone)]
pub(super) struct ServerInstAuth {
    pub props: FxHashMap<rbx_dom_weak::Ustr, Variant>,
    pub attrs: Option<rbx_dom_weak::types::Attributes>,
    pub physics: Option<PartPhysicsState>,
}

/// Authoritative server state snapshot stamped with `frame`.
#[derive(Clone)]
pub(super) struct ServerAuthFrame {
    pub frame: u64,
    pub instances: FxHashMap<Ref, ServerInstAuth>,
}

/// Plan built before `replicate()` so mispredictions are evaluated against
/// client predicted state before server replication overwrites it.
pub(super) struct SaReconcilePlan {
    server_frame: u64,
    client_frame: u64,
    reports: Vec<InstanceMisprediction>,
    /// When `sa_latency_frames > 0` and prediction matched `server_frame`,
    /// preserves the client's ahead-of-server predicted state across
    /// `replicate()` so non-mispredicted instances do not snap backwards.
    preserve_client_head: Option<FrameSnapshot>,
}

impl Game {
    /// Sets simulated Server Authority network latency in 60 Hz simulation
    /// frames (0 = local Play Solo loopback; > 0 = client runs ahead of the
    /// server's confirmed frame with snapshot history, rollback & forward
    /// resimulation).
    pub fn set_sa_latency_frames(&mut self, frames: u32) {
        if let Some(s) = self.play.as_mut() {
            s.sa_latency_frames = frames;
        }
    }

    /// The simulation part of a rendered frame under fixed simulation, from
    /// where `step_play` would start the world's step. `k` frames are due;
    /// `first` is the number of the first of them.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn step_fixed_frames(
        &mut self,
        host: &mut dyn GameHost,
        keyboard: &PlayKeyboard,
        display_keys: &mut Option<PlayKeys>,
        mode: RunMode,
        dt: f32,
        realtime: bool,
        k: u32,
        first: u64,
    ) {
        if k == 0 {
            // Nothing simulated: Heartbeat, scripts and replication only.
            let input = PlayFrameInput {
                mode, dt, realtime, humanoids: Vec::new(), local_input_edge: self.play_input_pose_due,
                sim_frames: Some(0), earlier: StepResult::default(),
            };
            let keys = display_keys.get_or_insert_with(|| self.capture_play_keys(keyboard));
            self.finish_play_tick(host, input, StepResult::default(), keys);
            return;
        }
        let step = 1.0 / rustudio_core::mech::SIM_HZ as f32;
        let sim_dt = k as f32 * step;
        let client_count = self.play.as_ref().map_or(0, |s| s.client_count);
        {
            let _s = rustudio_core::bench::scope("p2a_lua_pre");
            if mode == RunMode::Play && !studio_path() {
                for idx in 0..client_count {
                    self.swap_client(idx);
                    self.hum_face_camera();
                }
            }
            // PreAnimation, then Stepped and PreSimulation, once per rendered
            // frame with the frames' time (measured in Studio 0.749); the Animators step per
            // simulation frame below.
            self.lua_pre_physics(mode, sim_dt, 0);
            self.lua_pre_physics(mode, sim_dt, 1);
        }
        let mut earlier = StepResult::default();
        let mut carried: HashMap<usize, hum_glue::HumFrameOut> = HashMap::default();
        let server_authority = self.play.as_ref().is_some_and(|s| s.authority.server) && mode == RunMode::Play;
        for i in 0..k {
            let frame = first + u64::from(i);
            let last = i + 1 == k;
            if server_authority {
                let _s = rustudio_core::bench::scope("p2_input_stream");
                for idx in 0..client_count {
                    self.swap_client(idx);
                    self.copy_inputs(frame);
                }
            }
            {
                let _s = rustudio_core::bench::scope("p2_sim_binds");
                self.sim_binds_both(mode, BindKind::Animation, frame);
                if server_authority {
                    for idx in 0..client_count {
                        self.swap_client(idx);
                        self.take_server_jumps();
                    }
                }
                self.step_animators(mode, step);
            }
            let sc = rustudio_core::bench::scope("p2_character");
            let mut hum_outs: Vec<(usize, hum_glue::HumFrameOut)> = Vec::new();
            if mode == RunMode::Play {
                let _s = rustudio_core::bench::scope("p2_player_humanoid");
                if let Some(s) = self.play.as_mut() {
                    s.physics.clear_client_movers();
                }
                for idx in 0..client_count {
                    self.swap_client(idx);
                    if self.play_has_character()
                        && !self.play.as_ref().is_some_and(|s| s.map.gameplay_paused())
                    {
                        hum_outs.push((idx, self.hum_pre(step)));
                    }
                }
            }
            {
                let _s = rustudio_core::bench::scope("p2_npc_pre");
                self.npc_pre(step);
            }
            {
                let _s = rustudio_core::bench::scope("p2_sim_binds");
                self.sim_binds_both(mode, BindKind::Simulation, frame);
            }
            if server_authority {
                for idx in 0..client_count {
                    self.swap_client(idx);
                    self.capture_client_prediction(frame);
                }
            }
            if !hum_outs.is_empty() {
                let _s = rustudio_core::bench::scope("p2_client_writes");
                if let Some(s) = self.play.as_mut() {
                    s.physics.clear_client_movers();
                }
                for &(idx, _) in &hum_outs {
                    self.swap_client(idx);
                    if let Some(model) = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model) {
                        self.hum_client_writes(model);
                    }
                }
                for &(idx, _) in &hum_outs {
                    self.swap_client(idx);
                    self.hum_sim_root_writes();
                }
            }
            self.sim_frame_sync();
            if !hum_outs.is_empty() {
                for &(idx, _) in &hum_outs {
                    self.swap_client(idx);
                    self.hum_roots_seen();
                }
                let _pose = rustudio_core::bench::scope("p2_humanoid_pose");
                for &(idx, _) in &hum_outs {
                    self.swap_client(idx);
                    self.hum_pose();
                }
            }
            {
                let _pose = rustudio_core::bench::scope("p2_npc_pose");
                self.npc_pose();
                self.server_pose_rigs();
            }
            drop(sc);
            self.sync_touch_interest();
            if !last {
                // An earlier simulation frame: its world ticks now, on this
                // thread, and its poses published for the next frame's
                // callbacks to read.
                let _sc = rustudio_core::bench::scope("p3_physics_step");
                let result = {
                    let s = self.play.as_mut().expect("playing");
                    s.physics.set_realtime(realtime);
                    s.physics.step(&mut self.doc, step)
                };
                self.set_both_sim_frames(frame + 1);
                self.npc_post();
                self.server_pose_rigs();
                for (idx, mut o) in hum_outs {
                    self.swap_client(idx);
                    self.hum_post(&mut o);
                    if let Some(c) = carried.remove(&idx) {
                        o.absorb_earlier(c);
                    }
                    carried.insert(idx, o);
                }
                earlier.moved.extend(result.moved);
                earlier.touches.extend(result.touches);
                earlier.fallen.extend(result.fallen);
                continue;
            }
            // Merge carried earlier-subframe transitions for each client.
            let mut merged: Vec<(usize, hum_glue::HumFrameOut)> = Vec::with_capacity(hum_outs.len() + carried.len());
            for (idx, mut o) in hum_outs {
                if let Some(c) = carried.remove(&idx) {
                    o.absorb_earlier(c);
                }
                merged.push((idx, o));
            }
            for (idx, c) in carried.drain() {
                merged.push((idx, c));
            }
            let sc = rustudio_core::bench::scope("p3_physics_step");
            let input = PlayFrameInput {
                mode, dt, realtime, humanoids: merged, local_input_edge: self.play_input_pose_due,
                sim_frames: Some(k), earlier: std::mem::take(&mut earlier),
            };
            let s = self.play.as_mut().expect("playing");
            let mut physics = s.physics.0.take().expect("physics is ready");
            physics.set_realtime(realtime);
            let queued = if realtime {
                let skip = physics.skip.clone();
                physics.start_frame(&mut self.doc, step).map(|job| (job, skip))
            } else {
                Err(physics)
            };
            match queued {
                Ok((job, skip)) => {
                    s.pending_frame = Some(PendingPlayFrame {
                        input, job: Some(job), ready: None, deferred_dt: 0.0, skip,
                    });
                    self.set_both_sim_frames(frame + 1);
                    self.shown_front();
                }
                Err(mut physics) => {
                    let result = physics.step(&mut self.doc, step);
                    s.physics.0 = Some(physics);
                    drop(sc);
                    self.set_both_sim_frames(frame + 1);
                    let keys = display_keys.get_or_insert_with(|| self.capture_play_keys(keyboard));
                    self.finish_play_tick(host, input, result, keys);
                }
            }
        }
    }

    /// Server Authority: the client's inputs, ControlStates and camera reach
    /// the server's copies before this simulation frame's callbacks
    /// (input_stream.rs), and the client learns which character it
    /// predicts (prediction.rs). When `sa_latency_frames > 0`, inputs are
    /// delayed into `sa_input_queue` and recorded in `sa_client_inputs` for
    /// forward resimulation replay.
    fn copy_inputs(&mut self, frame: u64) {
        // Replicate any server-declared ControlState fields (e.g. custom
        // AvatarAbilities fields like Interact/Carry) to the client's copy so
        // PlayerModule/InputSlots can write them without "unknown field".
        if let Some(schemas) = self.with_side(Side::Server, |rt, _, _| {
            rustudio_engine::runtime::domains::world::controls::export_schemas(&rt.lua)
        }) {
            if !schemas.is_empty() {
                self.with_side(Side::Client, |rt, _, map| {
                    rustudio_engine::runtime::domains::world::controls::import_schemas(&rt.lua, &schemas, &map.s2c);
                });
            }
        }
        let input = self.with_side(Side::Client, |rt, _, _| {
            rustudio_engine::input_stream::collect_client(&rt.lua, frame).map_err(|e| {
                if let Some(mut w) = rt.world_mut() {
                    w.output.push((Level::Warn, format!("Server Authority input: {}", rustudio_engine::runtime::describe_error(&e))));
                }
            })
        });
        let Some(Ok(input)) = input else { return };
        let Some(s) = self.play.as_mut() else { return };
        let player = s.player;
        let hrp = s.character.as_ref().and_then(|c| s.map.s2c.get(&c.rig.root).copied());
        if let Some(w) = s.client.as_mut().and_then(|c| c.world.as_mut()) {
            if w.predicted.character.map(|c| c.0) != hrp {
                let now = w.time;
                w.predicted.character = hrp.map(|h| (h, now));
            }
        }
        // Record client input for resimulation replay.
        if let Some(pos) = s.sa_client_inputs.iter().position(|(f, _)| *f == frame) {
            s.sa_client_inputs[pos].1 = input.clone();
        } else {
            s.sa_client_inputs.push_back((frame, input.clone()));
            while s.sa_client_inputs.len() > mech::SA_HISTORY_FRAMES {
                s.sa_client_inputs.pop_front();
            }
        }
        let latency = u64::from(s.sa_latency_frames);
        let to_apply: Vec<rustudio_engine::input_stream::InputFrame> = if latency == 0 {
            vec![input]
        } else {
            s.sa_input_queue.push_back((frame + latency, input));
            let mut due = Vec::new();
            while s.sa_input_queue.front().is_some_and(|(at, _)| *at <= frame) {
                if let Some((_, inp)) = s.sa_input_queue.pop_front() {
                    due.push(inp);
                }
            }
            due
        };
        if to_apply.is_empty() {
            return;
        }
        self.with_side(Side::Server, |rt, _, map| {
            for inp in &to_apply {
                if let Err(e) = rustudio_engine::input_stream::apply_server(&rt.lua, inp, &map.c2s, player) {
                    if let Some(mut w) = rt.world_mut() {
                        w.output.push((Level::Warn, format!("Server Authority input: {}", rustudio_engine::runtime::describe_error(&e))));
                    }
                }
            }
            rt.dispatch();
        });
    }

    /// Captures the client's predicted state snapshot for `frame` right after
    /// client `BindToSimulation(frame)` runs, along with server pre-physics
    /// CFrames for shared-physics 0-latency compensation.
    fn capture_client_prediction(&mut self, frame: u64) {
        let mut pre_cframes = HashMap::default();
        let snap = self.with_side(Side::Client, |rt, _, map| {
            let mut w = rt.world_mut()?;
            let snap = prediction::capture_snapshot(&w, frame);
            let refs: Vec<Ref> = snap.instances.keys().filter_map(|c| map.c2s.get(c).copied()).collect();
            w.predicted.push_snapshot(snap);
            Some(refs)
        });
        if let Some(Some(server_refs)) = snap {
            for sr in server_refs {
                if let Some(xf) = rustudio_render::scene::xform_of(&self.doc, sr) {
                    pre_cframes.insert(sr, xf);
                }
            }
        }
        if let Some(s) = self.play.as_mut() {
            s.sa_pre_physics_cframes = pre_cframes;
            s.sa_client_frame = frame;
            s.sa_stepped = true;
        }
    }

    /// Evaluates mispredictions on all predicted client instances against the
    /// authoritative server state BEFORE `replicate()` overwrites client state
    ///.
    pub(super) fn detect_sa_mispredictions(&mut self) -> Option<SaReconcilePlan> {
        let (client_frame, latency, stepped) = {
            let s = self.play.as_ref()?;
            (s.sa_client_frame, u64::from(s.sa_latency_frames), s.sa_stepped)
        };
        if !stepped {
            return None;
        }
        // When `latency > 0`, capture the server's authoritative state for
        // `client_frame` into the latency ring buffer so that `latency` frames
        // later the client compares its historical snapshot at `server_frame`
        // against the server's exact state at `server_frame` (not the future!).
        if latency > 0 {
            let pred_refs = self
                .with_side(Side::Client, |rt, _, _| {
                    let w = rt.world_mut()?;
                    Some(prediction::predicted_instances(&w))
                })
                .flatten()
                .unwrap_or_default();
            let auth_now = self.capture_server_auth_frame(client_frame, &pred_refs);
            if let Some(s) = self.play.as_mut() {
                if let Some(pos) = s.sa_server_snapshots.iter().position(|f| f.frame == client_frame) {
                    s.sa_server_snapshots[pos] = auth_now;
                } else {
                    s.sa_server_snapshots.push_back(auth_now);
                    while s.sa_server_snapshots.len() > mech::SA_HISTORY_FRAMES {
                        s.sa_server_snapshots.pop_front();
                    }
                }
            }
        }
        // Latency pipeline warmup: before `client_frame >= latency` (or before
        // the server snapshot for `server_frame` exists in the buffer), keep
        // predicting ahead without snapping back.
        let server_frame = client_frame.saturating_sub(latency);
        let buffered_server = if latency > 0 {
            let (found, confirmed) = {
                let s = self.play.as_ref()?;
                (
                    s.sa_server_snapshots.iter().rev().find(|f| f.frame == server_frame).cloned(),
                    s.sa_confirmed_frame,
                )
            };
            if found.is_none() {
                let head = self
                    .with_side(Side::Client, |rt, _, _| {
                        let w = rt.world_mut()?;
                        Some(prediction::capture_snapshot(&w, client_frame))
                    })
                    .flatten();
                return Some(SaReconcilePlan {
                    server_frame: confirmed,
                    client_frame,
                    reports: Vec::new(),
                    preserve_client_head: head,
                });
            }
            found
        } else {
            None
        };
        let snap = self
            .with_side(Side::Client, |rt, _, _| {
                let w = rt.world_mut()?;
                w.predicted
                    .snapshot_at(server_frame)
                    .cloned()
                    .or_else(|| (server_frame == client_frame).then(|| prediction::capture_snapshot(&w, server_frame)))
            })
            .flatten()?;
        let s = self.play.as_ref()?;
        let attrs_key = ustr("Attributes");
        let cf_key = ustr("CFrame");
        let lv_key = ustr("AssemblyLinearVelocity");
        let av_key = ustr("AssemblyAngularVelocity");
        let phys_vels = s.physics.velocities();
        let mut reports = Vec::new();
        for (&c_ref, pred_snap) in &snap.instances {
            if let Some(auth_frame) = &buffered_server {
                let Some(auth) = auth_frame.instances.get(&c_ref) else { continue };
                if let Some(rep) = prediction::diff_instance(
                    c_ref,
                    pred_snap,
                    &auth.props,
                    auth.attrs.as_ref(),
                    auth.physics.as_ref(),
                ) {
                    reports.push(rep);
                }
                continue;
            }
            let Some(&s_ref) = s.map.c2s.get(&c_ref) else { continue };
            let Some(s_inst) = self.doc.dom.get_by_ref(s_ref) else { continue };
            let auth_attrs = match s_inst.properties.get(&attrs_key) {
                Some(Variant::Attributes(a)) => Some(a),
                _ => None,
            };
            let auth_physics = if rustudio_core::doc::is_a(s_inst.class.as_str(), "BasePart") {
                match s_inst.properties.get(&cf_key) {
                    Some(Variant::CFrame(cf)) => {
                        let lin = phys_vels.get(&s_ref).copied().unwrap_or(Vec3::ZERO);
                        let ang = match s_inst.properties.get(&av_key) {
                            Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
                            _ => Vec3::ZERO,
                        };
                        Some(PartPhysicsState::from_cframe_vel(cf, lin, ang))
                    }
                    _ => None,
                }
            } else {
                None
            };
            // In single-process 0-latency Play Solo, `s.physics.step` advances
            // the shared physics world AFTER `capture_client_prediction`. Add
            // that pure physics-step delta (post_xf - pre_xf) to `pred_snap`'s
            // physics so normal server-simulated walking/falling never falsely
            // mispredicts, while any script CFrame/velocity divergence DOES.
            let mut adj_pred;
            let pred_ref = if let (Some(pp), Some(ap), Some(pre_xf)) = (
                pred_snap.physics.as_ref(),
                auth_physics.as_ref(),
                s.sa_pre_physics_cframes.get(&s_ref),
            ) {
                let dp = ap.pos - pre_xf.pos;
                let drot = ap.rot * pre_xf.rot.transpose();
                let mut p = pp.clone();
                p.pos += dp;
                p.rot = drot * p.rot;
                if !pred_snap.props.contains_key(&lv_key) {
                    p.lin_vel = ap.lin_vel;
                }
                if !pred_snap.props.contains_key(&av_key) {
                    p.ang_vel = ap.ang_vel;
                }
                adj_pred = pred_snap.clone();
                adj_pred.physics = Some(p);
                &adj_pred
            } else {
                pred_snap
            };
            if let Some(rep) = prediction::diff_instance_live(
                c_ref,
                pred_ref,
                &s_inst.properties,
                &s.map.s2c,
                auth_attrs,
                auth_physics.as_ref(),
            ) {
                reports.push(rep);
            }
        }
        let preserve_client_head = if latency > 0 && reports.is_empty() {
            self.with_side(Side::Client, |rt, _, _| {
                let w = rt.world_mut()?;
                Some(prediction::capture_snapshot(&w, client_frame))
            })
            .flatten()
        } else {
            None
        };
        Some(SaReconcilePlan { server_frame, client_frame, reports, preserve_client_head })
    }

    /// Captures the server's authoritative state for all `client_refs` at `frame`.
    fn capture_server_auth_frame(&self, frame: u64, client_refs: &[Ref]) -> ServerAuthFrame {
        let mut instances = FxHashMap::with_capacity_and_hasher(client_refs.len(), Default::default());
        let Some(s) = self.play.as_ref() else {
            return ServerAuthFrame { frame, instances };
        };
        let attrs_key = ustr("Attributes");
        let tags_key = ustr("Tags");
        let cf_key = ustr("CFrame");
        let av_key = ustr("AssemblyAngularVelocity");
        let phys_vels = s.physics.velocities();
        for &c_ref in client_refs {
            let Some(&s_ref) = s.map.c2s.get(&c_ref) else { continue };
            let Some(s_inst) = self.doc.dom.get_by_ref(s_ref) else { continue };
            let mut props = FxHashMap::default();
            for (k, v) in &s_inst.properties {
                if *k == attrs_key || *k == tags_key || !prediction::is_predicted_prop(s_inst.class, *k) {
                    continue;
                }
                let mapped = match v {
                    Variant::Ref(r) if r.is_some() => {
                        Variant::Ref(s.map.s2c.get(r).copied().unwrap_or_else(Ref::none))
                    }
                    other => other.clone(),
                };
                props.insert(*k, mapped);
            }
            let attrs = match s_inst.properties.get(&attrs_key) {
                Some(Variant::Attributes(a)) => Some(a.clone()),
                _ => None,
            };
            let physics = if rustudio_core::doc::is_a(s_inst.class.as_str(), "BasePart") {
                match s_inst.properties.get(&cf_key) {
                    Some(Variant::CFrame(cf)) => {
                        let lin = phys_vels.get(&s_ref).copied().unwrap_or(Vec3::ZERO);
                        let ang = match s_inst.properties.get(&av_key) {
                            Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
                            _ => Vec3::ZERO,
                        };
                        Some(PartPhysicsState::from_cframe_vel(cf, lin, ang))
                    }
                    _ => None,
                }
            } else {
                None
            };
            instances.insert(c_ref, ServerInstAuth { props, attrs, physics });
        }
        ServerAuthFrame { frame, instances }
    }

    /// Executes Studio's Aurora rollback & forward resimulation pipeline
    ///
    /// after `replicate()` has applied incoming server state.
    pub(super) fn apply_sa_rollback_and_resim(&mut self, plan: SaReconcilePlan) {
        let server_frame = plan.server_frame;
        let client_frame = plan.client_frame;
        let resim_frames = client_frame
            .saturating_sub(server_frame)
            .min(u64::from(mech::SA_MAX_RESIM_FRAMES));
        if !plan.reports.is_empty() {
            let rollback_time = (server_frame as f64) / mech::SIM_HZ;
            let resim_time = (resim_frames as f64) / mech::SIM_HZ;
            // 1. Apply authoritative values for every mispredicted instance
            //    (handles cases where server's property didn't change on server
            //    while client predicted a different value).
            self.with_side(Side::Client, |rt, _, _| {
                for rep in &plan.reports {
                    for (prop, diff) in &rep.properties {
                        if let Some(av) = &diff.authoritative {
                            rt.apply_prop(rep.inst, prop.as_str(), av.clone());
                        }
                    }
                    for (attr, diff) in &rep.attributes {
                        rt.apply_attr(rep.inst, attr, diff.authoritative.clone());
                    }
                }
                rt.dispatch();
            });
            // 2. Roll back speculative stitches created after `server_frame`
            //: reset counters, mark `rolled_back = true`,
            //    and temporarily set `Parent = nil` so they can be recycled
            // during resimulation.
            if resim_frames > 0 {
                let rollback_from = server_frame + 1;
                if let Some(s) = self.play.as_mut() {
                    s.map.rollback_client_stitches(rollback_from);
                }
                self.with_side(Side::Client, |rt, _, _| {
                    let to_unparent = rt
                        .world_mut()
                        .map(|mut w| {
                            w.predicted.truncate_from(rollback_from);
                            w.stitch.rollback_to(rollback_from)
                        })
                        .unwrap_or_default();
                    for c in to_unparent {
                        rt.apply_parent(c, Ref::none());
                    }
                    rt.dispatch();
                });
            }
            // 3. Fire `RunService.Misprediction` and `RunService.Rollback`
            //.
            self.with_side(Side::Client, |rt, _, _| {
                rt.fire_misprediction(rollback_time, &plan.reports, resim_time);
                rt.fire_rollback(rollback_time);
            });
            // 4. Forward resimulation: step client simulation
            //    frames `(server_frame + 1)..=client_frame` with
            //    `RunService:IsResimulating() == true` and input replay.
            if resim_frames > 0 {
                let start = client_frame.saturating_sub(resim_frames) + 1;
                let inputs: Vec<(u64, Option<rustudio_engine::input_stream::InputFrame>)> = self
                    .play
                    .as_ref()
                    .map(|s| {
                        (start..=client_frame)
                            .map(|rf| {
                                let inp = s
                                    .sa_client_inputs
                                    .iter()
                                    .rev()
                                    .find(|(f, _)| *f == rf)
                                    .map(|(_, i)| i.clone());
                                (rf, inp)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let step = 1.0 / mech::SIM_HZ;
                self.with_side(Side::Client, |rt, _, _| {
                    struct ResimGuard<'a>(&'a Runtime);
                    impl Drop for ResimGuard<'_> {
                        fn drop(&mut self) {
                            self.0.set_resimulating(false);
                        }
                    }
                    rt.set_resimulating(true);
                    let _resim_guard = ResimGuard(rt);
                    let crs = rt.world_mut().and_then(|w| {
                        let root = w.d().dom.root_ref();
                        w.d().find_child(root, "RunService")
                    });
                    for (rf, inp) in &inputs {
                        if let Some(inp) = inp {
                            let _ = rustudio_engine::input_stream::apply_client_replay(&rt.lua, inp);
                        }
                        rt.sim_binds(BindKind::Animation, *rf);
                        if let Some(rs) = crs {
                            rt.queue_frame_hook(rs, "PreAnimation", step);
                            rt.dispatch();
                        }
                        rt.sim_binds(BindKind::Simulation, *rf);
                        if let Some(mut w) = rt.world_mut() {
                            let snap = prediction::capture_snapshot(&w, *rf);
                            w.predicted.push_snapshot(snap);
                        }
                    }
                    drop(_resim_guard);
                    // Destroy any rolled-back speculative instances that
                    // resimulation did NOT recreate.
                    let abandoned = rt
                        .world_mut()
                        .map(|mut w| w.stitch.drain_rolled_back())
                        .unwrap_or_default();
                    for c in abandoned {
                        let exists = rt.world_mut().is_some_and(|w| w.d().exists(c));
                        if exists {
                            rt.apply_destroy(c);
                        }
                    }
                    if let Some(mut w) = rt.world_mut() {
                        w.sim.frame = client_frame + 1;
                    }
                    rt.dispatch();
                });
                // Re-register any newly created/recycled client stitch keys.
                self.gather_stitch_keys();
            }
        } else if let Some(head) = plan.preserve_client_head {
            // Prediction matched at `server_frame`: keep client's ahead-of-server
            // predicted properties/attributes at `client_frame` intact.
            self.with_side(Side::Client, |rt, _, _| {
                for (c_ref, snap) in &head.instances {
                    for (k, v) in &snap.props {
                        rt.apply_prop(*c_ref, k.as_str(), v.clone());
                    }
                    for (ak, av) in snap.attrs.iter() {
                        rt.apply_attr(*c_ref, ak, Some(av.clone()));
                    }
                }
                rt.dispatch();
            });
        }
        // 5. Confirmed-frame speculative cleanup and history prune.
        if let Some(s) = self.play.as_mut() {
            s.sa_confirmed_frame = server_frame;
            while s.sa_client_inputs.front().is_some_and(|(f, _)| *f < server_frame) {
                s.sa_client_inputs.pop_front();
            }
            while s.sa_server_snapshots.front().is_some_and(|f| f.frame < server_frame) {
                s.sa_server_snapshots.pop_front();
            }
        }
        self.remove_unmatched_stitches_up_to(server_frame);
        self.with_side(Side::Client, |rt, _, _| {
            if let Some(mut w) = rt.world_mut() {
                w.predicted.prune_before(server_frame);
            }
        });
    }

    /// Server Authority: both sides' instances made in simulation callbacks
    /// since the last replication, keyed for stitching (stitch.rs).
    /// Used after resimulation for a single client.
    pub(super) fn gather_stitch_keys(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        let take = |side: Option<&mut SideState>| {
            side.and_then(|x| x.world.as_mut()).map(|w| std::mem::take(&mut w.stitch.made)).unwrap_or_default()
        };
        let server = take(s.server.as_mut());
        let client = take(s.client.as_mut());
        if !server.is_empty() || !client.is_empty() {
            s.map.add_stitch_keys(server, client);
        }
    }

    /// Server Authority (multi-client aware): drains server stitch keys ONCE
    /// and fans them out to every client's RepMap along with that client's own
    /// speculative stitch keys.
    pub(super) fn gather_stitch_keys_all(&mut self) {
        let Some(client_count) = self.play.as_ref().map(|s| s.client_count) else { return };
        if client_count <= 1 {
            self.gather_stitch_keys();
            return;
        }
        let server_keys = self
            .play
            .as_mut()
            .and_then(|s| s.server.as_mut())
            .and_then(|x| x.world.as_mut())
            .map(|w| std::mem::take(&mut w.stitch.made))
            .unwrap_or_default();
        for idx in 0..client_count {
            self.swap_client(idx);
            let Some(s) = self.play.as_mut() else { continue };
            let client_keys = s
                .client
                .as_mut()
                .and_then(|x| x.world.as_mut())
                .map(|w| std::mem::take(&mut w.stitch.made))
                .unwrap_or_default();
            if !server_keys.is_empty() || !client_keys.is_empty() {
                s.map.add_stitch_keys(server_keys.clone(), client_keys);
            }
        }
    }

    /// Server Authority: client-made instances the server never made go once
    /// the server's state for their frame has arrived (Studio 0.749).
    pub(super) fn remove_unmatched_stitches(&mut self) {
        self.remove_unmatched_stitches_up_to(u64::MAX);
    }

    /// Server Authority: expires unmatched client-made
    /// speculative instances at or before `confirmed_frame`.
    pub(super) fn remove_unmatched_stitches_up_to(&mut self, confirmed_frame: u64) {
        let mut gone = match self.play.as_mut() {
            Some(s) => s.map.unmatched_stitches_up_to(confirmed_frame),
            None => return,
        };
        let expired_from_stitch = self
            .with_side(Side::Client, |rt, _, _| {
                rt.world_mut().map(|mut w| w.stitch.expire_before(confirmed_frame))
            })
            .flatten()
            .unwrap_or_default();
        for c in expired_from_stitch {
            if !gone.contains(&c) {
                gone.push(c);
            }
        }
        if gone.is_empty() {
            return;
        }
        // (Only ones in the DataModel: one never parented stays as it is, as in Studio;
        // an Animate keeps its Animation objects unparented in a table.)
        self.with_side(Side::Client, |rt, _, _| {
            for c in gone {
                let placed = rt.world_mut().is_some_and(|w| {
                    let d = w.d();
                    d.is_ancestor(d.dom.root_ref(), c)
                });
                if placed {
                    rt.apply_destroy(c);
                }
                if let Some(mut w) = rt.world_mut() {
                    w.stitch.confirm_stitched(c);
                }
            }
            rt.dispatch();
        });
    }

    /// Server Authority: a jump the server's PlayerModule asked for in this
    /// frame's BindToAnimation callbacks (Humanoid.Jump from the
    /// ControlState) reaches this frame's controller step, not the next
    /// rendered frame's (the rest of the requests wait for `game_requests`).
    fn take_server_jumps(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        let Some(h) = s.character.as_ref().map(|c| c.humanoid) else { return };
        let Some(w) = s.server.as_mut().and_then(|x| x.world.as_mut()) else { return };
        let before = w.requests.jumps.len();
        w.requests.jumps.retain(|j| *j != h);
        if w.requests.jumps.len() != before {
            s.game.jump = true;
        }
    }

    /// One kind of simulation callbacks at `frame`: the server's, then each
    /// client's (Studio 0.749's order on each side).
    fn sim_binds_both(&mut self, mode: RunMode, kind: BindKind, frame: u64) {
        self.with_side(Side::Server, |rt, _, _| rt.sim_binds(kind, frame));
        if mode == RunMode::Play {
            let count = self.play.as_ref().map_or(0, |s| s.client_count);
            for idx in 0..count {
                self.swap_client(idx);
                self.with_side(Side::Client, |rt, _, _| rt.sim_binds(kind, frame));
            }
        }
    }

    /// The Animators of server and every client step one simulation frame, after
    /// the BindToAnimation callbacks (Roblox's docs: those run "before the
    /// Animators update").
    fn step_animators(&mut self, mode: RunMode, step: f32) {
        let root = self.doc.dom.root_ref();
        if let Some(srs) = self.doc.find_child(root, "RunService") {
            self.with_side(Side::Server, |rt, _, _| {
                rt.queue_frame_hook(srs, "PreAnimation", f64::from(step));
                rt.dispatch();
            });
        }
        if mode != RunMode::Play {
            return;
        }
        let count = self.play.as_ref().map_or(0, |s| s.client_count);
        for idx in 0..count {
            self.swap_client(idx);
            let crs = self.play.as_ref().and_then(|s| s.other_doc.as_ref()).and_then(|cd| {
                let r = cd.dom.root_ref();
                cd.find_child(r, "RunService")
            });
            if let Some(rs) = crs {
                self.with_side(Side::Client, |rt, _, _| {
                    rt.queue_frame_hook(rs, "PreAnimation", f64::from(step));
                    rt.dispatch();
                });
            }
        }
    }

    /// `time()` after the frames run so far, on server and every client.
    fn set_both_sim_frames(&mut self, frame: u64) {
        let count = self.play.as_ref().map_or(0, |s| s.client_count);
        if let Some(w) = self.play.as_mut().and_then(|s| s.server.as_mut()).and_then(|x| x.world.as_mut()) {
            w.sim.frame = frame;
        }
        for idx in 0..count {
            self.swap_client(idx);
            if let Some(w) = self.play.as_mut().and_then(|s| s.client.as_mut()).and_then(|x| x.world.as_mut()) {
                w.sim.frame = frame;
            }
        }
    }

    /// Writes from this frame's callbacks (and Stepped / PreSimulation) reach
    /// its world step: `step_play`'s sync after PreSimulation, per
    /// simulation frame.
    fn sim_frame_sync(&mut self) {
        let _s = rustudio_core::bench::scope("p2_stepped_sync");
        let client_count = self.play.as_ref().map_or(0, |s| s.client_count);
        if let Some(s) = self.play.as_mut() {
            let vel = s.server.as_mut().and_then(|server| server.world.as_mut()).map(|w| std::mem::take(&mut w.velocity_requests)).unwrap_or_default();
            s.physics.sync(&mut self.doc);
            if !s.authority.server && s.client_count <= 1 {
                if let Some(c) = s.other_doc.as_mut() {
                    s.physics.follow_client(&self.doc, c, &s.map.c2s);
                }
            }
            for (r, v) in vel {
                s.physics.set_velocity(r, v);
            }
        }
        for idx in 0..client_count {
            self.swap_client(idx);
            let model = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model);
            if let Some((model, hold)) = model.zip(self.character_hold()) {
                if let Some(s) = self.play.as_mut() {
                    s.physics.seat_humanoid(model, Some(hold));
                }
            }
        }
    }
}
