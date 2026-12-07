//! rustudio's engine: the Luau runtime, its API domains, replication, GUI
//! objects, audio and rigs. It sits on rustudio-core, -physics, -render and
//! -account. Studio and the player binary use the engine. Studio's plugin API
//! domain is registered into it at start-up (`runtime::domains::register`).
//!
//! What is not added here: anything that only the editor or the player needs,
//! and any reference to `crate::app`, `crate::plugin_host` or a player module
//! — those do not compile. Studio's own pieces arrive through hooks: the
//! plugin domain through `domains::register`, the settings store through
//! `domains::settings_host`, editable content through `editable_source`.
//! `cargo test -p rustudio-engine` builds without egui-wgpu's surface or the
//! editor.

pub mod lua_bridge;
pub mod bytecode_cache;
pub mod bytecode_dump;
pub mod env_probe;
pub mod game_avatar;
pub mod cmeta;
pub mod dtmeta;
#[cfg(not(target_arch = "wasm32"))]
pub mod audio;
#[cfg(not(target_arch = "wasm32"))]
pub mod audio_dsp;
#[cfg(not(target_arch = "wasm32"))]
pub mod audio_scene;
#[cfg(not(target_arch = "wasm32"))]
pub mod audio_capture;
pub mod avatar;
pub mod gui;
pub mod font_enum;
pub mod gui_modal;
pub mod mouse_lock;
pub mod ltypes;
pub mod replicate;
mod replicate_streaming;
pub mod anim_replicate;
pub mod input_stream;
pub mod prediction;
pub mod stitch;
pub mod rig;
pub mod runtime;
pub mod play_teleport;
pub mod tool_grip;
pub mod script_profiler;
pub mod globals_parity;
pub mod sharedtable;
pub mod theme;
pub mod ti;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod luau_bench;

#[cfg(target_arch = "wasm32")]
mod wasm_stubs;
#[cfg(target_arch = "wasm32")]
pub use wasm_stubs::{audio, audio_dsp, audio_scene, luau_smoke_test};

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "selftest/attachment_runtime.rs"]
mod attachment_runtime;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "selftest/bridge.rs"]
mod bridge;
