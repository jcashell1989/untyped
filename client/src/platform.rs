use std::fs::{self, DirBuilder, Permissions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::api::{self, DictateOptions};
use crate::audio::Recorder;
use crate::config::ClientConfig;
use crate::wav;

const MIN_RECORDING_MS: u128 = 250;
const RELEASE_TAIL_MS: u64 = 150;
const CLIPBOARD_RESTORE_DELAY_MS: u64 = 150;

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyEvent {
    Press,
    Release,
    Cancel,
}

#[cfg(any(target_os = "macos", test))]
struct HotkeyStateMachine {
    required_mask: u64,
    key_held: bool,
    active: bool,
}

#[cfg(any(target_os = "macos", test))]
impl HotkeyStateMachine {
    fn new(required_mask: u64) -> Self {
        Self {
            required_mask,
            key_held: false,
            active: false,
        }
    }

    fn on_key_down(&mut self) -> Option<HotkeyEvent> {
        if self.active {
            self.active = false;
            Some(HotkeyEvent::Cancel)
        } else {
            None
        }
    }

    fn on_flags_changed(&mut self, flags: u64) -> Option<HotkeyEvent> {
        let pressed = (flags & self.required_mask) == self.required_mask;
        if pressed && !self.key_held {
            self.key_held = true;
            self.active = true;
            Some(HotkeyEvent::Press)
        } else if !pressed && self.key_held {
            self.key_held = false;
            if self.active {
                self.active = false;
                Some(HotkeyEvent::Release)
            } else {
                None
            }
        } else {
            None
        }
    }
}

fn current_uid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

const MAX_UNIX_SOCKET_PATH_BYTES: usize = 96;

fn socket_dir() -> PathBuf {
    let uid_dir = format!("untyped-{}", current_uid());
    if let Some(dir) = dirs::runtime_dir() {
        let candidate = dir.join("untyped");
        if candidate.join("untyped.sock").as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return candidate;
        }
    }
    let tmp_candidate = std::env::temp_dir().join(&uid_dir);
    if tmp_candidate.join("untyped.sock").as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
        return tmp_candidate;
    }
    PathBuf::from("/tmp").join(uid_dir)
}

pub fn socket_path() -> PathBuf {
    socket_dir().join("untyped.sock")
}

fn ensure_private_socket_dir(dir: &Path) -> Result<(), String> {
    match DirBuilder::new().recursive(false).mode(0o700).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(format!(
                "failed creating private socket directory {}: {err}",
                dir.display()
            ));
        }
    }

    let meta = fs::symlink_metadata(dir)
        .map_err(|err| format!("failed inspecting socket directory {}: {err}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "socket directory {} must be a real directory",
            dir.display()
        ));
    }
    let uid = current_uid();
    if meta.uid() != uid {
        return Err(format!(
            "socket directory {} is owned by uid {}, expected {uid}",
            dir.display(),
            meta.uid()
        ));
    }
    fs::set_permissions(dir, Permissions::from_mode(0o700)).map_err(|err| {
        format!(
            "failed setting owner-only permissions on {}: {err}",
            dir.display()
        )
    })?;
    Ok(())
}

fn bind_private_socket(path: &Path) -> Result<UnixListener, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("socket path {} has no parent directory", path.display()))?;
    ensure_private_socket_dir(parent)?;

    if fs::symlink_metadata(path).is_ok() {
        fs::remove_file(path)
            .map_err(|err| format!("failed removing stale socket {}: {err}", path.display()))?;
    }
    let listener = UnixListener::bind(path)
        .map_err(|err| format!("failed binding control socket {}: {err}", path.display()))?;
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(|err| {
        format!(
            "failed setting owner-only permissions on socket {}: {err}",
            path.display()
        )
    })?;
    Ok(listener)
}

pub fn is_terminal_app(app_name: &str) -> bool {
    let lower = app_name.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "st" | "st-256color") {
        return true;
    }
    [
        "konsole",
        "kitty",
        "alacritty",
        "wezterm",
        "ghostty",
        "foot",
        "gnome-terminal",
        "tilix",
        "terminator",
        "xterm",
        "urxvt",
        "terminal",
        "iterm",
        "warp",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(target_os = "macos")]
pub fn active_app_name() -> Option<String> {
    let output = Command::new("osascript")
        .args([
            "-e",
            "tell application \"System Events\" to get name of first application process whose frontmost is true",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_hyprctl_active_window_class(stdout: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(stdout).ok()?;
    for key in ["class", "initialClass"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub fn active_app_name() -> Option<String> {
    let try_cmd = |program: &str, args: &[&str]| -> Option<String> {
        let output = Command::new(program)
            .args(args)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    };

    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        if let Some(json) = try_cmd("hyprctl", &["activewindow", "-j"]) {
            if let Some(class) = parse_hyprctl_active_window_class(&json) {
                return Some(class);
            }
        }
    }

    try_cmd("kdotool", &["getactivewindow", "getwindowclassname"])
        .or_else(|| try_cmd("xdotool", &["getactivewindow", "getwindowclassname"]))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn active_app_name() -> Option<String> {
    None
}

pub fn play_cue(enabled: bool, start: bool) {
    if !enabled {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        let sound = if start {
            "/System/Library/Sounds/Tink.aiff"
        } else {
            "/System/Library/Sounds/Pop.aiff"
        };
        let _ = Command::new("afplay")
            .arg(sound)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    #[cfg(target_os = "linux")]
    {
        let rel_candidates: &[&str] = if start {
            &[
                "sounds/freedesktop/stereo/message-new-instant.oga",
                "sounds/freedesktop/stereo/audio-volume-change.oga",
            ]
        } else {
            &[
                "sounds/freedesktop/stereo/complete.oga",
                "sounds/freedesktop/stereo/bell.oga",
            ]
        };
        let mut search_roots: Vec<PathBuf> = std::env::var_os("XDG_DATA_DIRS")
            .map(|val| std::env::split_paths(&val).collect())
            .unwrap_or_default();
        search_roots.push(PathBuf::from("/run/current-system/sw/share"));
        search_roots.push(PathBuf::from("/usr/share"));

        let sound_path = rel_candidates.iter().find_map(|rel| {
            search_roots
                .iter()
                .map(|root| root.join(rel))
                .find(|p| p.exists())
        });
        if let Some(path) = sound_path {
            if Command::new("pw-play")
                .arg(&path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .is_err()
            {
                let _ = Command::new("paplay")
                    .arg(&path)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }
    }
}

fn write_stdin_command(program: &str, args: &[&str], data: &[u8]) -> Result<(), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("failed launching {program}: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(data)
            .map_err(|err| format!("failed writing stdin to {program}: {err}"))?;
    }
    let status = child
        .wait()
        .map_err(|err| format!("failed waiting on {program}: {err}"))?;
    if !status.success() {
        return Err(format!("{program} exited with status {status}"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn inject_text(text: &str, _app_name: Option<&str>, restore_clipboard: bool) -> Result<(), String> {
    let previous = if restore_clipboard {
        Command::new("pbpaste")
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| out.stdout)
    } else {
        None
    };

    write_stdin_command("pbcopy", &[], text.as_bytes())?;
    thread::sleep(Duration::from_millis(20));
    macos_native::send_cmd_v();

    if let Some(prev_bytes) = previous {
        thread::sleep(Duration::from_millis(CLIPBOARD_RESTORE_DELAY_MS));
        let _ = write_stdin_command("pbcopy", &[], &prev_bytes);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn inject_text(text: &str, app_name: Option<&str>, restore_clipboard: bool) -> Result<(), String> {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();

    let previous = if restore_clipboard {
        if is_wayland {
            Command::new("wl-paste")
                .arg("--no-newline")
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| out.stdout)
        } else {
            Command::new("xclip")
                .args(["-o", "-selection", "clipboard"])
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| out.stdout)
        }
    } else {
        None
    };

    if is_wayland {
        write_stdin_command("wl-copy", &[], text.as_bytes())?;
    } else {
        write_stdin_command("xclip", &["-i", "-selection", "clipboard"], text.as_bytes())?;
    }

    thread::sleep(Duration::from_millis(20));

    let terminal = app_name.map(is_terminal_app).unwrap_or(false);
    let pasted = if is_wayland {
        let ydotool_args: &[&str] = if terminal {
            &["key", "29:1", "42:1", "47:1", "47:0", "42:0", "29:0"]
        } else {
            &["key", "29:1", "47:1", "47:0", "29:0"]
        };
        let yd_ok = Command::new("ydotool")
            .args(ydotool_args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if yd_ok {
            true
        } else {
            let wtype_args: &[&str] = if terminal {
                &["-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl"]
            } else {
                &["-M", "ctrl", "-k", "v", "-m", "ctrl"]
            };
            Command::new("wtype")
                .args(wtype_args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        }
    } else {
        let key = if terminal { "ctrl+shift+v" } else { "ctrl+v" };
        Command::new("xdotool")
            .args(["key", "--clearmodifiers", key])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };

    if let Some(prev_bytes) = previous {
        thread::sleep(Duration::from_millis(CLIPBOARD_RESTORE_DELAY_MS));
        if is_wayland {
            let _ = write_stdin_command("wl-copy", &[], &prev_bytes);
        } else {
            let _ = write_stdin_command(
                "xclip",
                &["-i", "-selection", "clipboard"],
                &prev_bytes,
            );
        }
    }

    if !pasted {
        return Err(
            "copied transcript to clipboard, but paste tool (ydotool/wtype/xdotool) failed"
                .to_string(),
        );
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn inject_text(_text: &str, _app_name: Option<&str>, _restore_clipboard: bool) -> Result<(), String> {
    Err("text injection is only supported on macOS and Linux".to_string())
}

struct ActiveCapture {
    recorder: Recorder,
    started_at: Instant,
    app_handle: thread::JoinHandle<Option<String>>,
}

pub struct DictationController {
    cfg: ClientConfig,
    capture: Mutex<Option<ActiveCapture>>,
}

impl DictationController {
    pub fn new(cfg: ClientConfig) -> Self {
        Self {
            cfg,
            capture: Mutex::new(None),
        }
    }

    pub fn is_recording(&self) -> bool {
        self.capture
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }

    pub fn start_recording(&self) -> Result<(), String> {
        let mut guard = self
            .capture
            .lock()
            .map_err(|_| "controller lock poisoned".to_string())?;
        if guard.is_some() {
            return Ok(());
        }
        let recorder = Recorder::start()?;
        let app_handle = thread::spawn(active_app_name);
        *guard = Some(ActiveCapture {
            recorder,
            started_at: Instant::now(),
            app_handle,
        });
        play_cue(self.cfg.sound_cues, true);
        Ok(())
    }

    pub fn cancel_recording(&self) {
        if let Ok(mut guard) = self.capture.lock() {
            if let Some(active) = guard.take() {
                let _ = active.recorder.stop();
            }
        }
    }

    pub fn stop_and_dictate(&self) -> Result<Option<String>, String> {
        let active = {
            let mut guard = self
                .capture
                .lock()
                .map_err(|_| "controller lock poisoned".to_string())?;
            match guard.take() {
                Some(c) => c,
                None => return Ok(None),
            }
        };

        let elapsed_ms = active.started_at.elapsed().as_millis();
        if elapsed_ms >= MIN_RECORDING_MS {
            thread::sleep(Duration::from_millis(RELEASE_TAIL_MS));
        }
        let captured = active.recorder.stop()?;
        let app_name = active.app_handle.join().ok().flatten();

        if elapsed_ms < MIN_RECORDING_MS || captured.wav_bytes.len() <= 44 + 4_000 {
            return Ok(None);
        }
        if wav::is_silent_wav(&captured.wav_bytes) {
            let peak = wav::wav_pcm16_peak(&captured.wav_bytes).unwrap_or(0);
            let device = captured.input_device.as_deref().unwrap_or("default");
            eprintln!(
                "skipping upload: captured audio is silent (peak={peak}, device={device}); check active microphone or mute/clamshell state"
            );
            return Ok(None);
        }

        play_cue(self.cfg.sound_cues, false);

        let started_req = Instant::now();
        let opts = DictateOptions {
            style: self.cfg.default_style.clone(),
            app_name: app_name.clone(),
            emphasis: self.cfg.emphasis,
            preserve_terms: self.cfg.preserve_terms.clone(),
        };
        let resp = api::dictate_wav(&self.cfg, &captured.wav_bytes, &opts)?;
        let text = resp.text.trim().to_string();
        if text.is_empty() {
            return Ok(None);
        }

        inject_text(&text, app_name.as_deref(), self.cfg.restore_clipboard)?;
        let stressed_count = resp
            .prosody
            .as_ref()
            .map(|p| p.stressed_words.len())
            .unwrap_or(0);
        let q_prob = resp
            .prosody
            .as_ref()
            .and_then(|p| p.question_prob)
            .map(|q| format!("{q:.2}"))
            .unwrap_or_else(|| "none".to_string());
        eprintln!(
            "dictated {} chars in {} ms (app={}, style={}, stressed_count={}, q_prob={})",
            text.chars().count(),
            started_req.elapsed().as_millis(),
            app_name.as_deref().unwrap_or("unknown"),
            resp.style.as_deref().unwrap_or("default"),
            stressed_count,
            q_prob,
        );
        Ok(Some(text))
    }
}

pub fn send_daemon_command(cmd: &str) -> Result<String, String> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|err| {
        format!(
            "untyped daemon is not running at {} ({err}); start it with `untyped daemon`",
            path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(35)));
    writeln!(stream, "{cmd}")
        .map_err(|err| format!("failed sending command to daemon: {err}"))?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader
        .read_line(&mut reply)
        .map_err(|err| format!("failed reading daemon reply: {err}"))?;
    let trimmed = reply.trim().to_string();
    if let Some(err_msg) = trimmed.strip_prefix("ERR ") {
        Err(err_msg.to_string())
    } else {
        Ok(trimmed.strip_prefix("OK ").unwrap_or(&trimmed).to_string())
    }
}

fn spawn_socket_server(controller: Arc<DictationController>) -> Result<thread::JoinHandle<()>, String> {
    let path = socket_path();
    let listener = bind_private_socket(&path)?;

    let handle = thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let mut line = String::new();
            let read_ok = {
                let mut reader = BufReader::new((&stream).take(4096));
                reader.read_line(&mut line).is_ok()
            };
            if !read_ok || !line.ends_with('\n') {
                let _ = writeln!(stream, "ERR invalid or unterminated command");
                continue;
            }
            let cmd = line.trim();
            let reply = match cmd {
                "start" => match controller.start_recording() {
                    Ok(()) => "OK recording".to_string(),
                    Err(err) => format!("ERR {err}"),
                },
                "stop" => match controller.stop_and_dictate() {
                    Ok(Some(text)) => format!("OK {text}"),
                    Ok(None) => "OK idle".to_string(),
                    Err(err) => format!("ERR {err}"),
                },
                "toggle" => {
                    if controller.is_recording() {
                        match controller.stop_and_dictate() {
                            Ok(Some(text)) => format!("OK {text}"),
                            Ok(None) => "OK idle".to_string(),
                            Err(err) => format!("ERR {err}"),
                        }
                    } else {
                        match controller.start_recording() {
                            Ok(()) => "OK recording".to_string(),
                            Err(err) => format!("ERR {err}"),
                        }
                    }
                }
                "cancel" => {
                    controller.cancel_recording();
                    "OK cancelled".to_string()
                }
                "status" => {
                    if controller.is_recording() {
                        "OK recording".to_string()
                    } else {
                        "OK ready".to_string()
                    }
                }
                other => format!("ERR unknown command: {other}"),
            };
            let _ = writeln!(stream, "{reply}");
        }
    });
    Ok(handle)
}

pub fn run_daemon(cfg: ClientConfig, debug_keys: bool) -> Result<(), String> {
    let controller = Arc::new(DictationController::new(cfg.clone()));
    let sock_handle = spawn_socket_server(Arc::clone(&controller))?;
    eprintln!(
        "untyped daemon ready (socket={}, gateway={})",
        socket_path().display(),
        cfg.gateway_url
    );

    #[cfg(target_os = "macos")]
    {
        let _ = sock_handle;
        let debug = debug_keys || std::env::var("UNTYPED_DEBUG_KEYS").is_ok_and(|v| v == "1");
        macos_native::run_hotkey_loop(controller, &cfg.macos_hotkey, debug)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = debug_keys;
        let _ = sock_handle.join();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_native {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::{mpsc, Arc};
    use std::thread;

    use super::{DictationController, HotkeyEvent, HotkeyStateMachine};

    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_SESSION_EVENT_TAP: u32 = 1;
    const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;

    const K_CG_EVENT_KEY_DOWN: u32 = 10;
    const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
    const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
    const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

    const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
    const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
    const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;
    const K_CG_EVENT_FLAG_MASK_SECONDARY_FN: u64 = 0x0080_0000;
    const NX_DEVICERCMDKEYMASK: u64 = 0x0000_0010;
    const NX_DEVICELALTKEYMASK: u64 = 0x0000_0020;
    const NX_DEVICERALTKEYMASK: u64 = 0x0000_0040;

    const K_VK_ANSI_V: u16 = 9;

    type CGEventTapCallBack = extern "C" fn(
        proxy: *mut c_void,
        event_type: u32,
        event: *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightListenEventAccess() -> bool;
        fn CGRequestListenEventAccess() -> bool;
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> *mut c_void;
        fn CGEventTapEnable(tap: *mut c_void, enable: bool);
        fn CGEventGetFlags(event: *mut c_void) -> u64;
        fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
        fn CGEventCreateKeyboardEvent(
            source: *mut c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopCommonModes: *const c_void;
        fn CFMachPortCreateRunLoopSource(
            allocator: *mut c_void,
            port: *mut c_void,
            order: isize,
        ) -> *mut c_void;
        fn CFRunLoopGetCurrent() -> *mut c_void;
        fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
        fn CFRunLoopRun();
        fn CFRelease(cf: *mut c_void);
    }

    struct TapContext {
        state: HotkeyStateMachine,
        debug_keys: bool,
        tap_port: *mut c_void,
        tx: mpsc::Sender<HotkeyEvent>,
    }

    fn resolve_hotkey_mask(name: &str) -> Result<u64, String> {
        match name.trim().to_ascii_lowercase().as_str() {
            "right_option" | "right_alt" => {
                Ok(K_CG_EVENT_FLAG_MASK_ALTERNATE | NX_DEVICERALTKEYMASK)
            }
            "left_option" | "left_alt" => {
                Ok(K_CG_EVENT_FLAG_MASK_ALTERNATE | NX_DEVICELALTKEYMASK)
            }
            "right_command" | "right_cmd" => {
                Ok(K_CG_EVENT_FLAG_MASK_COMMAND | NX_DEVICERCMDKEYMASK)
            }
            "fn" | "globe" => Ok(K_CG_EVENT_FLAG_MASK_SECONDARY_FN),
            other => Err(format!(
                "unsupported macOS hotkey '{other}'; choose right_option, left_option, right_command, or fn"
            )),
        }
    }

    extern "C" fn event_tap_callback(
        _proxy: *mut c_void,
        event_type: u32,
        event: *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void {
        if user_info.is_null() {
            return event;
        }
        let ctx = unsafe { &mut *(user_info as *mut TapContext) };

        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            if !ctx.tap_port.is_null() {
                unsafe { CGEventTapEnable(ctx.tap_port, true) };
            }
            return event;
        }

        if event_type == K_CG_EVENT_KEY_DOWN {
            if let Some(ev) = ctx.state.on_key_down() {
                let _ = ctx.tx.send(ev);
            }
            return event;
        }

        if event_type == K_CG_EVENT_FLAGS_CHANGED {
            let flags = unsafe { CGEventGetFlags(event) };
            if ctx.debug_keys {
                let keycode =
                    unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
                let pressed = (flags & ctx.state.required_mask) == ctx.state.required_mask;
                eprintln!(
                    "flagsChanged keycode={keycode} flags=0x{flags:08x} required=0x{:08x} pressed={pressed}",
                    ctx.state.required_mask
                );
            }
            if let Some(ev) = ctx.state.on_flags_changed(flags) {
                let _ = ctx.tx.send(ev);
            }
        }
        event
    }

    pub fn send_cmd_v() {
        unsafe {
            let down = CGEventCreateKeyboardEvent(ptr::null_mut(), K_VK_ANSI_V, true);
            if !down.is_null() {
                CGEventSetFlags(down, K_CG_EVENT_FLAG_MASK_COMMAND);
                CGEventPost(K_CG_HID_EVENT_TAP, down);
                CFRelease(down);
            }
            let up = CGEventCreateKeyboardEvent(ptr::null_mut(), K_VK_ANSI_V, false);
            if !up.is_null() {
                CGEventSetFlags(up, K_CG_EVENT_FLAG_MASK_COMMAND);
                CGEventPost(K_CG_HID_EVENT_TAP, up);
                CFRelease(up);
            }
        }
    }

    pub fn run_hotkey_loop(
        controller: Arc<DictationController>,
        hotkey_name: &str,
        debug_keys: bool,
    ) -> Result<(), String> {
        let required_mask = resolve_hotkey_mask(hotkey_name)?;
        let listen_ok = unsafe { CGPreflightListenEventAccess() };
        let ax_ok = unsafe { AXIsProcessTrusted() };
        eprintln!("macOS permissions: input_monitoring={listen_ok} accessibility={ax_ok}");
        if !listen_ok {
            let _ = unsafe { CGRequestListenEventAccess() };
            eprintln!(
                "warning: Input Monitoring is not granted for this process; grant it in System Settings -> Privacy & Security -> Input Monitoring and restart Untyped"
            );
        }
        if !ax_ok {
            eprintln!(
                "warning: Accessibility is not granted for this process; Cmd+V auto-paste requires System Settings -> Privacy & Security -> Accessibility"
            );
        }

        let (tx, rx) = mpsc::channel::<HotkeyEvent>();

        let worker_ctrl = Arc::clone(&controller);
        thread::spawn(move || {
            for ev in rx {
                match ev {
                    HotkeyEvent::Press => {
                        if let Err(err) = worker_ctrl.start_recording() {
                            eprintln!("recording start error: {err}");
                        }
                    }
                    HotkeyEvent::Cancel => {
                        worker_ctrl.cancel_recording();
                    }
                    HotkeyEvent::Release => {
                        if let Err(err) = worker_ctrl.stop_and_dictate() {
                            eprintln!("dictation error: {err}");
                        }
                    }
                }
            }
        });

        let ctx = Box::new(TapContext {
            state: HotkeyStateMachine::new(required_mask),
            debug_keys,
            tap_port: ptr::null_mut(),
            tx,
        });
        let ctx_ptr = Box::into_raw(ctx);

        let mask = (1u64 << K_CG_EVENT_FLAGS_CHANGED) | (1u64 << K_CG_EVENT_KEY_DOWN);
        let tap = unsafe {
            CGEventTapCreate(
                K_CG_SESSION_EVENT_TAP,
                K_CG_HEAD_INSERT_EVENT_TAP,
                K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
                mask,
                event_tap_callback,
                ctx_ptr as *mut c_void,
            )
        };
        if tap.is_null() {
            unsafe {
                drop(Box::from_raw(ctx_ptr));
            }
            return Err(
                "failed creating macOS CGEventTap; grant Accessibility & Input Monitoring permissions in System Settings -> Privacy & Security"
                    .to_string(),
            );
        }

        unsafe {
            (*ctx_ptr).tap_port = tap;
            let source = CFMachPortCreateRunLoopSource(ptr::null_mut(), tap, 0);
            if source.is_null() {
                CFRelease(tap);
                drop(Box::from_raw(ctx_ptr));
                return Err("failed creating CFRunLoopSource for event tap".to_string());
            }
            let run_loop = CFRunLoopGetCurrent();
            CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
            eprintln!("macOS push-to-talk active (hold {hotkey_name} to dictate)");
            CFRunLoopRun();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_terminal_apps() {
        assert!(is_terminal_app("org.kde.konsole"));
        assert!(is_terminal_app("com.mitchellh.ghostty"));
        assert!(is_terminal_app("Ghostty"));
        assert!(is_terminal_app("iTerm2"));
        assert!(!is_terminal_app("Slack"));
        assert!(!is_terminal_app("Visual Studio Code"));
    }

    #[test]
    fn parses_hyprctl_active_window_class() {
        assert_eq!(
            parse_hyprctl_active_window_class(
                r#"{"class":"com.mitchellh.ghostty","initialClass":"com.mitchellh.ghostty"}"#
            ),
            Some("com.mitchellh.ghostty".to_string())
        );
        assert_eq!(
            parse_hyprctl_active_window_class(r#"{"class":"","initialClass":"zen-beta"}"#),
            Some("zen-beta".to_string())
        );
        assert_eq!(parse_hyprctl_active_window_class("{}"), None);
    }

    #[test]
    fn binds_control_socket_with_owner_only_permissions() {
        let dir = PathBuf::from(format!("/tmp/vf-t-{}-{}", std::process::id(), current_uid()));
        let _ = fs::remove_dir_all(&dir);
        let sock = dir.join("untyped.sock");

        let listener = bind_private_socket(&sock).expect("bind private socket");
        let dir_mode = fs::symlink_metadata(&dir)
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        let sock_mode = fs::symlink_metadata(&sock)
            .expect("sock metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(sock_mode, 0o600);

        drop(listener);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_hotkey_does_not_restart_until_released_and_pressed_again() {
        let right_opt = 0x0008_0040_u64;
        let shift = 0x0002_0002_u64;
        let mut sm = HotkeyStateMachine::new(right_opt);

        let mut events = Vec::new();
        if let Some(ev) = sm.on_flags_changed(right_opt) {
            events.push(ev);
        }
        if let Some(ev) = sm.on_key_down() {
            events.push(ev);
        }
        // Additional modifier changes while hotkey stays held must not restart recording.
        if let Some(ev) = sm.on_flags_changed(right_opt | shift) {
            events.push(ev);
        }
        if let Some(ev) = sm.on_flags_changed(right_opt) {
            events.push(ev);
        }
        if let Some(ev) = sm.on_flags_changed(0) {
            events.push(ev);
        }
        assert_eq!(events, vec![HotkeyEvent::Press, HotkeyEvent::Cancel]);

        // After full release, a fresh press starts normally.
        assert_eq!(sm.on_flags_changed(right_opt), Some(HotkeyEvent::Press));
        assert_eq!(sm.on_flags_changed(0), Some(HotkeyEvent::Release));
    }
}
