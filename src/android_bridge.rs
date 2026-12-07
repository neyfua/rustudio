//! Platform bridge for touch/mobile browsers (`wasm32`) and native preview.
//!
//! Provides safe-area insets (`env(safe-area-inset-*)`), web haptics
//! (`navigator.vibrate`), clipboard/share helpers, `localStorage` persistence
//! for custom `MobileLayoutConfig`s, and automatic mobile-browser detection.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum HapticKind {
    Tick = 0,
    Click = 1,
    Heavy = 2,
    Double = 3,
}

static HAPTICS_ENABLED: AtomicBool = AtomicBool::new(true);
static ORIENTATION_MODE: AtomicU8 = AtomicU8::new(0);
static LAST_CLIPBOARD: Mutex<String> = Mutex::new(String::new());

/// Returns `[left, top, right, bottom]` safe-area insets in logical egui points
/// for the Mobile Editor HUD (with the non-notch landscape edge trimmed so
/// docked drawers sit flush).
pub fn safe_insets_dp(_ppp: f32) -> [f32; 4] {
    #[cfg(target_os = "ios")]
    {
        return rustudio_core::ios_ffi::safe_insets_dp();
    }
    #[cfg(target_os = "android")]
    {
        return rustudio_core::android_ffi::safe_insets_dp();
    }
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(insets) = read_js_insets("__rswSafeInsets") {
            return insets;
        }
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    [0.0; 4]
}

/// Returns `[left, top, right, bottom]` safe-area insets for Roblox Play mode
/// (symmetrical horizontal notch insets and `bottom = 0` on iOS landscape,
/// matching Roblox's native iOS client and Studio's Device Simulator).
pub fn play_safe_insets_dp(_ppp: f32) -> [f32; 4] {
    #[cfg(target_os = "ios")]
    {
        let [l, t, r, b] = rustudio_core::ios_ffi::safe_insets_dp();
        let horiz = l.max(r);
        return if horiz > 0.0 { [horiz, t, horiz, 0.0] } else { [l, t, r, b] };
    }
    #[cfg(target_os = "android")]
    {
        let [l, t, r, b] = rustudio_core::android_ffi::safe_insets_dp();
        let horiz = l.max(r);
        return if horiz > 0.0 { [horiz, t, horiz, 0.0] } else { [l, t, r, b] };
    }
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(insets) = read_js_insets("__rswPlaySafeInsets") {
            return insets;
        }
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    safe_insets_dp(_ppp)
}

#[cfg(target_arch = "wasm32")]
fn read_js_insets(fn_name: &str) -> Option<[f32; 4]> {
    let win = web_sys::window()?;
    let fn_val = js_sys::Reflect::get(&win, &fn_name.into()).ok()?;
    let func = wasm_bindgen::JsCast::dyn_into::<js_sys::Function>(fn_val).ok()?;
    let arr_val = func.call0(&wasm_bindgen::JsValue::NULL).ok()?;
    let arr = js_sys::Array::from(&arr_val);
    if arr.length() < 4 {
        return None;
    }
    let l = arr.get(0).as_f64().unwrap_or(0.0).max(0.0) as f32;
    let t = arr.get(1).as_f64().unwrap_or(0.0).max(0.0) as f32;
    let r = arr.get(2).as_f64().unwrap_or(0.0).max(0.0) as f32;
    let b = arr.get(3).as_f64().unwrap_or(0.0).max(0.0) as f32;
    Some([l, t, r, b])
}

pub fn ime_height_dp(_ppp: f32) -> f32 {
    #[cfg(target_os = "ios")]
    {
        return rustudio_core::ios_ffi::ime_height_dp();
    }
    #[cfg(target_os = "android")]
    {
        return rustudio_core::android_ffi::ime_height_dp();
    }
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswImeHeight".into()) {
                if let Ok(func) = wasm_bindgen::JsCast::dyn_into::<js_sys::Function>(fn_val) {
                    if let Ok(v) = func.call0(&wasm_bindgen::JsValue::NULL) {
                        return v.as_f64().unwrap_or(0.0).max(0.0) as f32;
                    }
                }
            }
        }
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    0.0
}

pub fn is_ime_visible() -> bool {
    ime_height_dp(1.0) > 40.0
}

/// Returns `true` once when the browser's hidden text input lost focus
/// externally (e.g. user tapped iOS Safari's keyboard Done `✓` button).
pub fn take_input_blurred() -> bool {
    #[cfg(target_os = "ios")]
    {
        return rustudio_core::ios_ffi::take_input_blurred();
    }
    #[cfg(target_os = "android")]
    {
        return rustudio_core::android_ffi::take_input_blurred();
    }
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswTakeInputBlurred".into()) {
                if let Ok(func) = wasm_bindgen::JsCast::dyn_into::<js_sys::Function>(fn_val) {
                    if let Ok(v) = func.call0(&wasm_bindgen::JsValue::NULL) {
                        return v.as_bool().unwrap_or(false);
                    }
                }
            }
        }
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    false
}

pub fn sync_keyboard(_wants_keyboard: bool) -> bool {
    false
}

pub fn keep_keyboard_alive() {}
pub fn show_keyboard_now() {
    #[cfg(target_os = "ios")]
    rustudio_core::ios_ffi::show_keyboard();
    #[cfg(target_os = "android")]
    rustudio_core::android_ffi::show_keyboard();
}
pub fn hide_keyboard_now() {
    #[cfg(target_os = "ios")]
    rustudio_core::ios_ffi::hide_keyboard();
    #[cfg(target_os = "android")]
    rustudio_core::android_ffi::hide_keyboard();
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Some(doc) = win.document() {
                if let Some(el) = doc.active_element() {
                    let tag = el.tag_name();
                    let is_text_input = tag.eq_ignore_ascii_case("INPUT")
                        || tag.eq_ignore_ascii_case("TEXTAREA")
                        || wasm_bindgen::JsCast::dyn_ref::<web_sys::HtmlElement>(&el)
                            .is_some_and(|h| h.is_content_editable());
                    if is_text_input {
                        if let Ok(html) = wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(el) {
                            let _ = html.blur();
                        }
                    }
                }
            }
        }
    }
}
pub fn push_ime_text(_text: String) {}

/// Publishes canvas-CSS-pixel rectangles `[x0, y0, x1, y1]` for text-editable
/// Roblox GUI objects (`single_tap`: `TextBox` / active inline edit;
/// `double_tap`: Edit-mode `TextLabel` / `TextButton`) so mobile web browsers
/// (especially iOS / iPadOS Safari) can synchronously focus `eframe`'s hidden
/// `text_agent` `<input>` inside `touchend` even on fast taps or release-triggered
/// clicks. Cached so JS is only touched when the rectangles change.
pub fn sync_web_text_rects(single_tap: &[[f32; 4]], double_tap: &[[f32; 4]]) {
    #[cfg(target_arch = "wasm32")]
    {
        use std::cell::RefCell;
        thread_local! {
            static LAST: RefCell<(Vec<[u32; 4]>, Vec<[u32; 4]>)> = const { RefCell::new((Vec::new(), Vec::new())) };
        }
        let quant = |rects: &[[f32; 4]]| -> Vec<[u32; 4]> {
            rects
                .iter()
                .map(|r| r.map(|v| (v.round().clamp(-32768.0, 32768.0) as i32) as u32))
                .collect()
        };
        let q_single = quant(single_tap);
        let q_double = quant(double_tap);
        let changed = LAST.with(|cell| {
            let mut prev = cell.borrow_mut();
            if prev.0 == q_single && prev.1 == q_double {
                false
            } else {
                prev.0 = q_single;
                prev.1 = q_double;
                true
            }
        });
        if !changed {
            return;
        }
        if let Some(win) = web_sys::window() {
            let to_js = |rects: &[[f32; 4]]| -> js_sys::Array {
                let arr = js_sys::Array::new_with_length((rects.len() * 4) as u32);
                for (i, r) in rects.iter().enumerate() {
                    let base = (i * 4) as u32;
                    arr.set(base, wasm_bindgen::JsValue::from_f64(r[0] as f64));
                    arr.set(base + 1, wasm_bindgen::JsValue::from_f64(r[1] as f64));
                    arr.set(base + 2, wasm_bindgen::JsValue::from_f64(r[2] as f64));
                    arr.set(base + 3, wasm_bindgen::JsValue::from_f64(r[3] as f64));
                }
                arr
            };
            let _ = js_sys::Reflect::set(&win, &"__rswTextRects".into(), &to_js(single_tap));
            let _ = js_sys::Reflect::set(&win, &"__rswDoubleTapTextRects".into(), &to_js(double_tap));
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (single_tap, double_tap);
}

pub fn set_orientation(mode: u8) {
    let clamped = mode.min(2);
    ORIENTATION_MODE.store(clamped, Ordering::Relaxed);
    #[cfg(target_os = "ios")]
    rustudio_core::ios_ffi::set_orientation(clamped);
    #[cfg(target_os = "android")]
    rustudio_core::android_ffi::set_orientation(clamped);
}

pub fn orientation_mode() -> u8 {
    ORIENTATION_MODE.load(Ordering::Relaxed)
}

pub fn orientation_label(mode: u8) -> &'static str {
    match mode {
        1 => "Landscape",
        2 => "Portrait",
        _ => "Auto",
    }
}

pub fn set_haptics_enabled(enabled: bool) {
    HAPTICS_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn haptics_enabled() -> bool {
    HAPTICS_ENABLED.load(Ordering::Relaxed)
}

pub fn haptic(kind: HapticKind) {
    if !HAPTICS_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    #[cfg(target_os = "ios")]
    {
        rustudio_core::ios_ffi::haptic(kind as u8);
    }
    #[cfg(target_os = "android")]
    {
        rustudio_core::android_ffi::haptic(kind as u8);
    }
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswHaptic".into()) {
                if let Ok(func) = wasm_bindgen::JsCast::dyn_into::<js_sys::Function>(fn_val) {
                    let _ = func.call1(&wasm_bindgen::JsValue::NULL, &wasm_bindgen::JsValue::from(kind as u32));
                }
            }
        }
    }
    #[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
    let _ = kind;
}

pub fn clipboard_set(text: &str) {
    if let Ok(mut g) = LAST_CLIPBOARD.lock() {
        *g = text.to_string();
    }
    #[cfg(target_os = "ios")]
    rustudio_core::ios_ffi::clipboard_set(text);
    #[cfg(target_os = "android")]
    rustudio_core::android_ffi::clipboard_set(text);
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswCopyText".into()) {
                if let Ok(func) = wasm_bindgen::JsCast::dyn_into::<js_sys::Function>(fn_val) {
                    let _ = func.call1(&wasm_bindgen::JsValue::NULL, &wasm_bindgen::JsValue::from_str(text));
                }
            }
        }
    }
}

pub fn clipboard_get() -> Option<String> {
    #[cfg(target_os = "ios")]
    if let Some(s) = rustudio_core::ios_ffi::clipboard_get() {
        if let Ok(mut g) = LAST_CLIPBOARD.lock() {
            *g = s.clone();
        }
        return Some(s);
    }
    #[cfg(target_os = "android")]
    if let Some(s) = rustudio_core::android_ffi::clipboard_get() {
        if let Ok(mut g) = LAST_CLIPBOARD.lock() {
            *g = s.clone();
        }
        return Some(s);
    }
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswPromptPaste".into()) {
                if let Ok(func) = wasm_bindgen::JsCast::dyn_into::<js_sys::Function>(fn_val) {
                    if let Ok(v) = func.call0(&wasm_bindgen::JsValue::NULL) {
                        if let Some(s) = v.as_string() {
                            if !s.trim().is_empty() {
                                return Some(s);
                            }
                        }
                    }
                }
            }
        }
    }
    LAST_CLIPBOARD.lock().ok().filter(|s| !s.is_empty()).map(|s| s.clone())
}

pub fn share_text(title: &str, text: &str) -> bool {
    clipboard_set(text);
    #[cfg(target_os = "ios")]
    {
        return rustudio_core::ios_ffi::share_text(title, text);
    }
    #[cfg(target_os = "android")]
    {
        return rustudio_core::android_ffi::share_text(title, text);
    }
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswShareText".into()) {
                if let Ok(func) = wasm_bindgen::JsCast::dyn_into::<js_sys::Function>(fn_val) {
                    if let Ok(v) = func.call2(
                        &wasm_bindgen::JsValue::NULL,
                        &wasm_bindgen::JsValue::from_str(title),
                        &wasm_bindgen::JsValue::from_str(text),
                    ) {
                        return v.as_bool().unwrap_or(false);
                    }
                }
            }
        }
    }
    #[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
    let _ = (title, text);
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    false
}

pub fn open_url(url: &str) {
    #[cfg(target_os = "ios")]
    rustudio_core::ios_ffi::open_url(url);
    #[cfg(target_os = "android")]
    rustudio_core::android_ffi::open_url(url);
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            let _ = win.open_with_url_and_target(url, "_blank");
        }
    }
    #[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
    {
        let _ = url;
    }
}

/// Persists the customizable Mobile UI layout in `localStorage` on web, or disk on native.
pub fn save_mobile_layout(layout: &rustudio_core::mobile_layout::MobileLayoutConfig) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Ok(json) = layout.to_json_pretty() {
            if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
                let _ = storage.set_item("rustudio_mobile_layout_v1", &json);
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        layout.save_to_disk();
    }
}

/// Loads the saved customizable Mobile UI layout from `localStorage` on web, or disk on native.
pub fn load_mobile_layout() -> rustudio_core::mobile_layout::MobileLayoutConfig {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
            if let Ok(Some(raw)) = storage.get_item("rustudio_mobile_layout_v1") {
                let saved_version = serde_json::from_str::<serde_json::Value>(&raw)
                    .ok()
                    .and_then(|v| v.get("version")?.as_u64())
                    .unwrap_or(1) as u32;
                if let Ok(mut prev) = rustudio_core::mobile_layout::MobileLayoutConfig::decode_import(&raw) {
                    if prev.layout.migrate_saved(saved_version) {
                        save_mobile_layout(&prev.layout);
                    }
                    return prev.layout;
                }
            }
        }
        return rustudio_core::mobile_layout::MobileLayoutConfig::default_ergonomic();
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        rustudio_core::mobile_layout::MobileLayoutConfig::load_or_default()
    }
}

/// Detects whether the current browser is a touch-primary phone/tablet with no
/// fine mouse pointer (ignores `?mobile=0` UI layout overrides).
pub fn is_touch_browser() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswIsMobile".into()) {
                if let Ok(func) = wasm_bindgen::JsCast::dyn_into::<js_sys::Function>(fn_val) {
                    if let Ok(v) = func.call0(&wasm_bindgen::JsValue::NULL) {
                        return v.as_bool().unwrap_or(false);
                    }
                }
            }
        }
    }
    false
}

/// Detects whether the current browser should default to Mobile UI (a touch
/// phone, or explicitly requested via `?mobile=1` / suppressed via `?mobile=0`).
/// iPads and >=600dp Android tablets default to Desktop Studio layout while
/// keeping `is_touch_browser() == true`.
pub fn detect_mobile_browser() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Ok(search) = win.location().search() {
                for p in search.trim_start_matches('?').split('&') {
                    if p == "mobile=1" || p == "mobile=true" {
                        return true;
                    }
                    if p == "mobile=0" || p == "mobile=false" {
                        return false;
                    }
                }
            }
            if !is_touch_browser() {
                return false;
            }
            let nav = win.navigator();
            let ua = nav.user_agent().unwrap_or_default();
            let is_ipad = ua.contains("iPad")
                || (ua.contains("Macintosh") && nav.max_touch_points() > 1);
            if is_ipad {
                return false;
            }
            if ua.contains("Android") {
                let sw = js_sys::Reflect::get(&win, &"screen".into())
                    .ok()
                    .and_then(|s| {
                        let w = js_sys::Reflect::get(&s, &"width".into()).ok()?.as_f64()? as f32;
                        let h = js_sys::Reflect::get(&s, &"height".into()).ok()?.as_f64()? as f32;
                        (w > 0.0 && h > 0.0).then(|| w.min(h))
                    })
                    .unwrap_or_else(|| {
                        let w = win.inner_width().ok().and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                        let h = win.inner_height().ok().and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                        w.min(h)
                    });
                if rustudio_core::rustudio_settings::android_prefers_desktop_ui(sw) {
                    return false;
                }
            }
            return true;
        }
    }
    is_touch_browser()
}
