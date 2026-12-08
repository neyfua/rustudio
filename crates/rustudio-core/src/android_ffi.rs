//! JNI bridge to the Android host activity (`io.github.rippelz.rustudio.RustudioActivity`).
//!
//! Only compiled for `target_os = "android"`. Initialized once in
//! `crates/rustudio-android/src/lib.rs` (`android_main`) with the JVM and
//! Activity pointers from `android_activity::AndroidApp`.

use std::ffi::{c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use jni_sys::{jclass, jfloatArray, jint, jobject, jstring, JNIEnv, JavaVM, JNI_EDETACHED, JNI_OK, JNI_VERSION_1_6};

struct AndroidRuntime {
    vm: *mut JavaVM,
    activity: jobject,
    files_dir: PathBuf,
    cache_dir: PathBuf,
    resource_dir: PathBuf,
}

impl Drop for AndroidRuntime {
    fn drop(&mut self) {
        if !self.vm.is_null() && !self.activity.is_null() {
            unsafe {
                let _ = with_env_raw(self.vm, |env| {
                    if let Some(del) = (**env).DeleteGlobalRef {
                        del(env, self.activity);
                    }
                    clear_exc(env);
                });
            }
        }
    }
}

// SAFETY: `JavaVM` is process-global and thread-safe; `activity` is a JNI global
// reference valid for the lifetime of the activity.
unsafe impl Send for AndroidRuntime {}
unsafe impl Sync for AndroidRuntime {}

static RUNTIME: RwLock<Option<Arc<AndroidRuntime>>> = RwLock::new(None);
static SMALLEST_WIDTH_DP_BITS: AtomicU32 = AtomicU32::new(0);
static LOW_MEMORY: AtomicBool = AtomicBool::new(false);

/// Initializes (or re-initializes on Activity recreation) the Android runtime
/// bridge from `android_main`.
///
/// # Safety
/// `vm` must be a valid `*mut JavaVM` and `activity` must be a valid JNI object
/// reference (local or global) to `RustudioActivity`.
pub unsafe fn init(
    vm: *mut c_void,
    activity: *mut c_void,
    files_dir: PathBuf,
    cache_dir: PathBuf,
    resource_dir: PathBuf,
) {
    if vm.is_null() || activity.is_null() {
        return;
    }
    let vm_ptr = vm as *mut JavaVM;
    let global_activity = with_env_raw(vm_ptr, |env| {
        let Some(new_global) = (**env).NewGlobalRef else {
            return std::ptr::null_mut();
        };
        let g = new_global(env, activity as jobject);
        clear_exc(env);
        g
    })
    .unwrap_or(std::ptr::null_mut());

    if global_activity.is_null() {
        return;
    }
    let prev = RUNTIME.write().ok().and_then(|mut slot| {
        slot.replace(Arc::new(AndroidRuntime {
            vm: vm_ptr,
            activity: global_activity,
            files_dir,
            cache_dir,
            resource_dir,
        }))
    });
    SMALLEST_WIDTH_DP_BITS.store(0, Ordering::Relaxed);
    drop(prev);
}

pub fn files_dir() -> Option<PathBuf> {
    RUNTIME.read().ok().and_then(|g| g.as_ref().map(|r| r.files_dir.clone()))
}

pub fn cache_dir() -> Option<PathBuf> {
    RUNTIME.read().ok().and_then(|g| g.as_ref().map(|r| r.cache_dir.clone()))
}

pub fn resource_dir() -> Option<PathBuf> {
    RUNTIME.read().ok().and_then(|g| g.as_ref().map(|r| r.resource_dir.clone()))
}

pub fn set_low_memory(low: bool) {
    LOW_MEMORY.store(low, Ordering::Relaxed);
}

unsafe fn clear_exc(env: *mut JNIEnv) -> bool {
    let Some(check) = (**env).ExceptionCheck else {
        return false;
    };
    if check(env) != 0 {
        if let Some(clear) = (**env).ExceptionClear {
            clear(env);
        }
        true
    } else {
        false
    }
}

unsafe fn delete_local_ref(env: *mut JNIEnv, obj: jobject) {
    if !obj.is_null() {
        if let Some(del) = (**env).DeleteLocalRef {
            del(env, obj);
        }
    }
}

unsafe fn with_env_raw<R>(vm: *mut JavaVM, f: impl FnOnce(*mut JNIEnv) -> R) -> Option<R> {
    if vm.is_null() {
        return None;
    }
    let mut env: *mut JNIEnv = std::ptr::null_mut();
    let get_env = (**vm).GetEnv?;
    let status = get_env(vm, (&mut env as *mut *mut JNIEnv).cast(), JNI_VERSION_1_6 as jint);
    let mut attached = false;
    if status == JNI_EDETACHED {
        let attach = (**vm).AttachCurrentThread?;
        if attach(vm, (&mut env as *mut *mut JNIEnv).cast(), std::ptr::null_mut()) != JNI_OK {
            return None;
        }
        attached = true;
    } else if status != JNI_OK {
        return None;
    }
    let out = f(env);
    if attached {
        if let Some(detach) = (**vm).DetachCurrentThread {
            let _ = detach(vm);
        }
    }
    Some(out)
}

fn with_activity<R>(f: impl FnOnce(*mut JNIEnv, jobject, jclass) -> R) -> Option<R> {
    let rt = RUNTIME.read().ok()?.as_ref().map(Arc::clone)?;
    unsafe {
        with_env_raw(rt.vm, |env| {
            let get_class = (**env).GetObjectClass?;
            let cls = get_class(env, rt.activity);
            if cls.is_null() || clear_exc(env) {
                return None;
            }
            let res = f(env, rt.activity, cls);
            delete_local_ref(env, cls);
            Some(res)
        })
        .flatten()
    }
}

unsafe fn new_jstring(env: *mut JNIEnv, s: &str) -> jstring {
    let Some(f) = (**env).NewStringUTF else {
        return std::ptr::null_mut();
    };
    let c = CString::new(s.replace('\0', "")).unwrap_or_else(|_| CString::new("").unwrap());
    f(env, c.as_ptr())
}

unsafe fn take_jstring(env: *mut JNIEnv, js: jstring) -> Option<String> {
    if js.is_null() {
        return None;
    }
    let get_utf = (**env).GetStringUTFChars?;
    let rel_utf = (**env).ReleaseStringUTFChars?;
    let ptr = get_utf(env, js, std::ptr::null_mut());
    let out = if ptr.is_null() {
        None
    } else {
        let s = CStr::from_ptr(ptr).to_string_lossy().into_owned();
        rel_utf(env, js, ptr);
        (!s.is_empty()).then_some(s)
    };
    delete_local_ref(env, js);
    out
}

fn call_void(method: &str) {
    let Ok(m) = CString::new(method) else { return };
    let sig = c"()V";
    let _ = with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallVoidMethod) else {
            return;
        };
        let mid = get_mid(env, cls, m.as_ptr(), sig.as_ptr());
        if mid.is_null() || clear_exc(env) {
            return;
        }
        call(env, act, mid);
        clear_exc(env);
    });
}

fn call_void_int(method: &str, arg: i32) {
    let Ok(m) = CString::new(method) else { return };
    let sig = c"(I)V";
    let _ = with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallVoidMethod) else {
            return;
        };
        let mid = get_mid(env, cls, m.as_ptr(), sig.as_ptr());
        if mid.is_null() || clear_exc(env) {
            return;
        }
        call(env, act, mid, arg as jint);
        clear_exc(env);
    });
}

fn call_void_str(method: &str, arg: &str) {
    let Ok(m) = CString::new(method) else { return };
    let sig = c"(Ljava/lang/String;)V";
    let _ = with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallVoidMethod) else {
            return;
        };
        let mid = get_mid(env, cls, m.as_ptr(), sig.as_ptr());
        if mid.is_null() || clear_exc(env) {
            return;
        }
        let js = new_jstring(env, arg);
        if !js.is_null() {
            call(env, act, mid, js);
            clear_exc(env);
            delete_local_ref(env, js);
        }
    });
}

fn call_bool(method: &str) -> bool {
    let Ok(m) = CString::new(method) else { return false };
    let sig = c"()Z";
    with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallBooleanMethod) else {
            return false;
        };
        let mid = get_mid(env, cls, m.as_ptr(), sig.as_ptr());
        if mid.is_null() || clear_exc(env) {
            return false;
        }
        let v = call(env, act, mid);
        !clear_exc(env) && v != 0
    })
    .unwrap_or(false)
}

fn call_int(method: &str) -> i32 {
    let Ok(m) = CString::new(method) else { return 0 };
    let sig = c"()I";
    with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallIntMethod) else {
            return 0;
        };
        let mid = get_mid(env, cls, m.as_ptr(), sig.as_ptr());
        if mid.is_null() || clear_exc(env) {
            return 0;
        }
        let v = call(env, act, mid);
        if clear_exc(env) { 0 } else { v }
    })
    .unwrap_or(0)
}

fn call_float(method: &str) -> f32 {
    let Ok(m) = CString::new(method) else { return 0.0 };
    let sig = c"()F";
    with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallFloatMethod) else {
            return 0.0;
        };
        let mid = get_mid(env, cls, m.as_ptr(), sig.as_ptr());
        if mid.is_null() || clear_exc(env) {
            return 0.0;
        }
        let v = call(env, act, mid);
        if clear_exc(env) { 0.0 } else { v }
    })
    .unwrap_or(0.0)
}

fn call_string(method: &str) -> Option<String> {
    let Ok(m) = CString::new(method) else { return None };
    let sig = c"()Ljava/lang/String;";
    with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallObjectMethod) else {
            return None;
        };
        let mid = get_mid(env, cls, m.as_ptr(), sig.as_ptr());
        if mid.is_null() || clear_exc(env) {
            return None;
        }
        let obj = call(env, act, mid);
        if clear_exc(env) {
            return None;
        }
        take_jstring(env, obj as jstring)
    })
    .flatten()
}

pub fn safe_insets_dp() -> [f32; 4] {
    with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call), Some(get_len), Some(get_region)) = (
            (**env).GetMethodID,
            (**env).CallObjectMethod,
            (**env).GetArrayLength,
            (**env).GetFloatArrayRegion,
        ) else {
            return [0.0; 4];
        };
        let mid = get_mid(env, cls, c"getSafeInsetsDp".as_ptr(), c"()[F".as_ptr());
        if mid.is_null() || clear_exc(env) {
            return [0.0; 4];
        }
        let arr = call(env, act, mid) as jfloatArray;
        if arr.is_null() || clear_exc(env) {
            return [0.0; 4];
        }
        let mut out = [0.0f32; 4];
        if get_len(env, arr) >= 4 {
            get_region(env, arr, 0, 4, out.as_mut_ptr());
            clear_exc(env);
        }
        delete_local_ref(env, arr);
        out.map(|v| v.max(0.0))
    })
    .unwrap_or([0.0; 4])
}

pub fn ime_height_dp() -> f32 {
    call_float("getImeHeightDp").max(0.0)
}

pub fn take_input_blurred() -> bool {
    call_bool("takeInputBlurred")
}

pub fn show_keyboard() {
    call_void("showKeyboard");
}

pub fn hide_keyboard() {
    call_void("hideKeyboard");
}

/// Drains queued IME events from `RustudioActivity`'s `ImeBridgeView`.
/// Each event is prefixed:
/// - `"T:<utf8>"`: text to insert
/// - `"B:<count>"`: backspace count
/// - `"E"`: Enter / Done
/// - `"K:<name>"`: named key (`tab`, `left`, `right`, `up`, `down`, `esc`)
pub fn take_ime_events() -> Vec<String> {
    let Some(raw) = call_string("takeImeEvents") else {
        return Vec::new();
    };
    raw.split('\u{001E}')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn set_orientation(mode: u8) {
    call_void_int("setOrientationMode", mode as i32);
}

pub fn haptic(kind: u8) {
    call_void_int("performHaptic", kind as i32);
}

pub fn clipboard_set(text: &str) {
    call_void_str("clipboardSet", text);
}

pub fn clipboard_get() -> Option<String> {
    call_string("clipboardGet")
}

pub fn share_text(title: &str, text: &str) -> bool {
    with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallBooleanMethod) else {
            return false;
        };
        let mid = get_mid(
            env,
            cls,
            c"shareText".as_ptr(),
            c"(Ljava/lang/String;Ljava/lang/String;)Z".as_ptr(),
        );
        if mid.is_null() || clear_exc(env) {
            return false;
        }
        let jt = new_jstring(env, title);
        let jb = new_jstring(env, text);
        let v = if !jt.is_null() && !jb.is_null() {
            let r = call(env, act, mid, jt, jb);
            !clear_exc(env) && r != 0
        } else {
            false
        };
        delete_local_ref(env, jt);
        delete_local_ref(env, jb);
        v
    })
    .unwrap_or(false)
}

pub fn open_url(url: &str) {
    call_void_str("openUrl", url);
}

pub fn low_memory() -> bool {
    LOW_MEMORY.load(Ordering::Relaxed) || call_bool("isLowMemory")
}

pub fn memory_stats_mb() -> Option<(u64, u64)> {
    let used = crate::platform::resident_bytes()? / (1024 * 1024);
    let avail_mb = call_int("getAvailableMemoryMb").max(0) as u64;
    Some((used, avail_mb))
}

pub fn take_pending_open_url() -> Option<PathBuf> {
    call_string("takePendingOpenPath").map(PathBuf::from)
}

pub fn file_dialog(mode: u8, title: &str, default_name: &str, extensions_csv: &str) -> Vec<PathBuf> {
    let raw = with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallObjectMethod) else {
            return None;
        };
        let mid = get_mid(
            env,
            cls,
            c"runFileDialog".as_ptr(),
            c"(ILjava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;".as_ptr(),
        );
        if mid.is_null() || clear_exc(env) {
            return None;
        }
        let jt = new_jstring(env, title);
        let jn = new_jstring(env, default_name);
        let je = new_jstring(env, extensions_csv);
        let out = if !jt.is_null() && !jn.is_null() && !je.is_null() {
            let obj = call(env, act, mid, mode as jint, jt, jn, je);
            if clear_exc(env) {
                None
            } else {
                take_jstring(env, obj as jstring)
            }
        } else {
            None
        };
        delete_local_ref(env, jt);
        delete_local_ref(env, jn);
        delete_local_ref(env, je);
        out
    })
    .flatten();

    raw.map(|s| {
        s.lines()
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect()
    })
    .unwrap_or_default()
}

pub fn alert(title: &str, body: &str) {
    let _ = with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallVoidMethod) else {
            return;
        };
        let mid = get_mid(
            env,
            cls,
            c"showAlert".as_ptr(),
            c"(Ljava/lang/String;Ljava/lang/String;)V".as_ptr(),
        );
        if mid.is_null() || clear_exc(env) {
            return;
        }
        let jt = new_jstring(env, title);
        let jb = new_jstring(env, body);
        if !jt.is_null() && !jb.is_null() {
            call(env, act, mid, jt, jb);
            clear_exc(env);
        }
        delete_local_ref(env, jt);
        delete_local_ref(env, jb);
    });
}

/// Returns `true` when launched via Firebase Test Lab's
/// `com.google.intent.action.TEST_LOOP` intent.
pub fn is_test_loop() -> bool {
    call_bool("isTestLoop")
}

/// Returns the device's smallest screen width in density-independent pixels
/// (`Configuration.smallestScreenWidthDp`), cached after the Android runtime is
/// initialized so per-frame UI checks stay lock- and JNI-free.
pub fn smallest_screen_width_dp() -> f32 {
    let bits = SMALLEST_WIDTH_DP_BITS.load(Ordering::Relaxed);
    if bits != 0 {
        return f32::from_bits(bits);
    }
    if RUNTIME.read().ok().is_none_or(|g| g.is_none()) {
        return 0.0;
    }
    let dp = call_float("getSmallestScreenWidthDp").max(0.0);
    if dp > 0.0 {
        SMALLEST_WIDTH_DP_BITS.store(dp.to_bits(), Ordering::Relaxed);
    }
    dp
}

/// Returns `true` when running inside ChromeOS's Android container (ARC / ARCVM).
pub fn is_chromeos() -> bool {
    call_bool("isChromeOs")
}

/// Returns `true` when an attached physical QWERTY keyboard is currently active.
pub fn has_hardware_keyboard() -> bool {
    call_bool("hasHardwareKeyboard")
}

/// Returns the `scenario` extra for a Firebase Test Lab Game Loop launch (default 1).
pub fn test_loop_scenario() -> i32 {
    call_int("getTestLoopScenario")
}

/// Finishes the Android activity cleanly (used when a Test Loop finishes).
pub fn finish_activity() {
    call_void("finishCleanly");
}

/// Returns the user-accessible external logs directory
/// (`Android/data/io.github.rippelz.rustudio/files/Logs`).
pub fn logs_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| call_string("getExternalLogsDir").map(PathBuf::from))
        .clone()
}

/// Returns a sanitized short device model tag (e.g. `SM_S918B`, `Pixel_8`).
pub fn device_model_tag() -> String {
    call_string("getDeviceModelTag").unwrap_or_else(|| "android".to_string())
}

/// Returns detailed device hardware/OS/display/RAM metadata.
pub fn device_info() -> String {
    call_string("getDeviceInfo").unwrap_or_default()
}

/// Returns the installed Android `versionCode` from `PackageManager`.
pub fn app_version_code() -> u64 {
    with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallLongMethod) else {
            return 0u64;
        };
        let mid = get_mid(env, cls, c"getAppVersionCode".as_ptr(), c"()J".as_ptr());
        if mid.is_null() || clear_exc(env) {
            return 0u64;
        }
        let v = call(env, act, mid);
        if clear_exc(env) || v < 0 { 0 } else { v as u64 }
    })
    .unwrap_or(0)
}

/// Returns the device's primary ABI (e.g. `"arm64-v8a"` or `"x86_64"`).
pub fn primary_abi() -> String {
    call_string("getPrimaryAbi").unwrap_or_else(|| "arm64-v8a".to_string())
}

/// Returns `true` if the user has enabled "Install unknown apps" for Rustudio.
pub fn can_install_packages() -> bool {
    call_bool("canInstallPackages")
}

/// Streams a verified APK file into Android's `PackageInstaller` so the OS
/// prompts the user to update Rustudio in place.
///
/// Returns `Err("PERMISSION_REQUIRED")` after opening Android's
/// "Install unknown apps" settings screen when permission is not yet granted.
pub fn install_apk(apk_path: &std::path::Path) -> Result<(), String> {
    let Some(path_str) = apk_path.to_str() else {
        return Err("invalid APK path".into());
    };
    let res = with_activity(|env, act, cls| unsafe {
        let (Some(get_mid), Some(call)) = ((**env).GetMethodID, (**env).CallObjectMethod) else {
            return None;
        };
        let mid = get_mid(
            env,
            cls,
            c"installApk".as_ptr(),
            c"(Ljava/lang/String;)Ljava/lang/String;".as_ptr(),
        );
        if mid.is_null() || clear_exc(env) {
            return None;
        }
        let jp = new_jstring(env, path_str);
        let out = if !jp.is_null() {
            let obj = call(env, act, mid, jp);
            if clear_exc(env) {
                None
            } else {
                take_jstring(env, obj as jstring)
            }
        } else {
            None
        };
        delete_local_ref(env, jp);
        out
    })
    .flatten();

    match res.as_deref() {
        Some("OK") => Ok(()),
        Some("PERMISSION_REQUIRED") => Err("PERMISSION_REQUIRED".into()),
        Some(s) if s.starts_with("ERR:") => Err(s[4..].to_string()),
        Some(other) => Err(other.to_string()),
        None => Err("Android installer bridge unavailable".into()),
    }
}
