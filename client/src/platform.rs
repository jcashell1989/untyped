use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::api::{self, DictateOptions};
use crate::audio::Recorder;
use crate::config::ClientConfig;
use crate::wav;

const MIN_RECORDING_MS: u128 = 250;
const RELEASE_TAIL_MS: u64 = 150;
/// Settle delay before restoring the previous clipboard after paste on Wayland/macOS
/// (and non-blocking X11 shims).
const FALLBACK_CLIPBOARD_RESTORE_DELAY_MS: u64 = 1500;
/// Maximum time to wait for X11 `xclip -loops 1` to serve the paste.
#[cfg(target_os = "linux")]
const PASTE_DELIVERY_WAIT_TIMEOUT_MS: u64 = 10_000;
const DAEMON_CONTROL_TIMEOUT_SECS: u64 = 10;
const DAEMON_DICTATE_TIMEOUT_SECS: u64 = 150;
const MAX_DAEMON_REPLY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CONCURRENT_SOCKET_CLIENTS: usize = 16;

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

    let meta = fs::symlink_metadata(dir).map_err(|err| {
        format!(
            "failed inspecting socket directory {}: {err}",
            dir.display()
        )
    })?;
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

#[derive(Debug)]
struct DaemonLock {
    _file: fs::File,
}

fn acquire_daemon_lock(dir: &Path) -> Result<DaemonLock, String> {
    // LOCK_EX (2) | LOCK_NB (4) are identical on Linux and macOS/BSD.
    const LOCK_EX: std::ffi::c_int = 2;
    const LOCK_NB: std::ffi::c_int = 4;
    extern "C" {
        fn flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
    }

    let lock_path = dir.join("untyped.lock");
    if let Ok(meta) = fs::symlink_metadata(&lock_path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "daemon lock path {} must be a regular file",
                lock_path.display()
            ));
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|err| format!("failed opening daemon lock {}: {err}", lock_path.display()))?;
    fs::set_permissions(&lock_path, Permissions::from_mode(0o600)).map_err(|err| {
        format!(
            "failed setting owner-only permissions on daemon lock {}: {err}",
            lock_path.display()
        )
    })?;

    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::WouldBlock {
            return Err(format!(
                "another untyped daemon is already running for this session (lock held at {})",
                lock_path.display()
            ));
        }
        return Err(format!(
            "failed acquiring daemon lock {}: {err}",
            lock_path.display()
        ));
    }
    Ok(DaemonLock { _file: file })
}

fn bind_private_socket(path: &Path) -> Result<(UnixListener, DaemonLock), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("socket path {} has no parent directory", path.display()))?;
    ensure_private_socket_dir(parent)?;
    let lock = acquire_daemon_lock(parent)?;

    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            return Err(format!("refusing to replace non-socket {}", path.display()));
        }
        // A legacy daemon may still own the socket without holding the lock.
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(format!(
                    "another untyped daemon is already listening on {}",
                    path.display()
                ))
            }
            Err(err) if err.kind() == ErrorKind::ConnectionRefused => {}
            Err(err) => return Err(format!("cannot check socket {}: {err}", path.display())),
        }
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
    Ok((listener, lock))
}

#[cfg(any(target_os = "linux", test))]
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

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ActiveWindow {
    pub app_name: Option<String>,
    pub window_id: Option<String>,
    #[cfg(target_os = "macos")]
    ax_window: Option<macos_native::AxWindowRef>,
}

#[cfg(any(target_os = "linux", test))]
impl ActiveWindow {
    fn from_parts(app_name: Option<String>, window_id: Option<String>) -> Self {
        Self {
            app_name,
            window_id,
            #[cfg(target_os = "macos")]
            ax_window: None,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn format_macos_window_id(pid: i64, window_token: u64) -> Option<String> {
    if pid > 0 && window_token > 0 {
        Some(format!("macos:{pid}:{window_token:x}"))
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
pub fn active_window() -> ActiveWindow {
    macos_native::focused_window()
}

#[cfg(any(target_os = "linux", test))]
fn parse_hyprctl_active_window(stdout: &str) -> ActiveWindow {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return ActiveWindow::default();
    };
    let Some(obj) = val.as_object() else {
        return ActiveWindow::default();
    };
    if obj.is_empty() {
        return ActiveWindow::from_parts(None, Some("hypr:none".to_string()));
    }
    let app_name = ["class", "initialClass"].iter().find_map(|key| {
        obj.get(*key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    });
    let window_id = obj
        .get("address")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|addr| format!("hypr:{addr}"));
    ActiveWindow::from_parts(app_name, window_id)
}

#[cfg(any(target_os = "linux", test))]
#[allow(dead_code)]
fn parse_hyprctl_active_window_class(stdout: &str) -> Option<String> {
    parse_hyprctl_active_window(stdout).app_name
}

#[cfg(target_os = "linux")]
fn run_trimmed_cmd(program: &str, args: &[&str]) -> Option<String> {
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
}

/// Fast, single-command active window ID query used for pre-paste focus re-verification.
#[cfg(target_os = "linux")]
fn active_window_id_only() -> Option<String> {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();

    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        if let Some(json) = run_trimmed_cmd("hyprctl", &["activewindow", "-j"]) {
            let parsed = parse_hyprctl_active_window(&json);
            if parsed.window_id.is_some() {
                return parsed.window_id;
            }
        }
    }

    if let Some(id) = run_trimmed_cmd("kdotool", &["getactivewindow"]) {
        return Some(format!("kde:{id}"));
    }

    if !is_wayland {
        if let Some(id) = run_trimmed_cmd("xdotool", &["getactivewindow"]) {
            return Some(format!("x11:{id}"));
        }
    }

    None
}

#[cfg(target_os = "linux")]
pub fn active_window() -> ActiveWindow {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();

    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        if let Some(json) = run_trimmed_cmd("hyprctl", &["activewindow", "-j"]) {
            let parsed = parse_hyprctl_active_window(&json);
            if parsed.window_id.is_some() || parsed.app_name.is_some() {
                return parsed;
            }
        }
    }

    if let Some(id) = run_trimmed_cmd("kdotool", &["getactivewindow"]) {
        // Query class for the exact window ID captured above (not a second getactivewindow call).
        let app_name = run_trimmed_cmd("kdotool", &["getwindowclassname", &id]);
        return ActiveWindow {
            app_name,
            window_id: Some(format!("kde:{id}")),
        };
    }

    // Never trust XWayland `xdotool` window IDs under Wayland: they cannot confirm
    // which native Wayland window currently has input focus.
    if !is_wayland {
        if let Some(id) = run_trimmed_cmd("xdotool", &["getactivewindow"]) {
            let app_name = run_trimmed_cmd("xdotool", &["getwindowclassname", &id]);
            return ActiveWindow {
                app_name,
                window_id: Some(format!("x11:{id}")),
            };
        }
    }

    ActiveWindow::default()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn active_window() -> ActiveWindow {
    ActiveWindow::default()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn active_window_id_only() -> Option<String> {
    None
}

fn verify_paste_destination_id(
    started: &ActiveWindow,
    current_id: Option<&str>,
) -> Result<(), String> {
    let Some(start_id) = started.window_id.as_deref() else {
        return Err("could not confirm destination window before pasting".to_string());
    };
    if start_id == "hypr:none" {
        return Err("no active window was focused when dictation started".to_string());
    }
    match current_id {
        Some(curr_id) if curr_id == start_id => Ok(()),
        Some(_) => Err("active window changed during dictation".to_string()),
        None => Err("could not confirm active window before pasting".to_string()),
    }
}

#[cfg(target_os = "macos")]
fn verify_paste_destination_current(started: &ActiveWindow) -> Result<(), String> {
    let current = active_window();
    verify_paste_destination_id(started, current.window_id.as_deref())?;
    match (&started.ax_window, &current.ax_window) {
        (Some(start_ax), Some(curr_ax)) if start_ax == curr_ax => Ok(()),
        (None, None) => Ok(()),
        _ => Err("active window changed during dictation".to_string()),
    }
}

#[cfg(not(target_os = "macos"))]
fn verify_paste_destination_current(started: &ActiveWindow) -> Result<(), String> {
    let current_id = active_window_id_only();
    verify_paste_destination_id(started, current_id.as_deref())
}

fn format_recovery_error(reason: &str, recovery: Result<(), String>) -> String {
    match recovery {
        Ok(()) => format!("{reason}; transcript copied to clipboard instead"),
        Err(clip_err) => {
            format!("{reason}; also failed copying transcript to clipboard ({clip_err})")
        }
    }
}

#[cfg(test)]
fn verify_paste_destination(started: &ActiveWindow, current: &ActiveWindow) -> Result<(), String> {
    verify_paste_destination_id(started, current.window_id.as_deref())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundCue {
    Start,
    Stop,
    Cancel,
    CopiedFallback,
}

pub fn play_cue(enabled: bool, cue: SoundCue) {
    if !enabled {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        let (sound, volume) = match cue {
            SoundCue::Start => ("/System/Library/Sounds/Tink.aiff", "0.45"),
            SoundCue::Stop => ("/System/Library/Sounds/Pop.aiff", "0.45"),
            SoundCue::Cancel => ("/System/Library/Sounds/Morse.aiff", "0.25"),
            SoundCue::CopiedFallback => ("/System/Library/Sounds/Purr.aiff", "0.30"),
        };
        let _ = Command::new("afplay")
            .args(["-v", volume, sound])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    #[cfg(target_os = "linux")]
    {
        let (rel_candidates, volume): (&[&str], &str) = match cue {
            SoundCue::Start => (
                &[
                    "sounds/freedesktop/stereo/message-new-instant.oga",
                    "sounds/freedesktop/stereo/audio-volume-change.oga",
                ],
                "0.5",
            ),
            SoundCue::Stop => (
                &[
                    "sounds/freedesktop/stereo/complete.oga",
                    "sounds/freedesktop/stereo/bell.oga",
                ],
                "0.5",
            ),
            SoundCue::Cancel => (
                &[
                    "sounds/freedesktop/stereo/device-removed.oga",
                    "sounds/freedesktop/stereo/audio-volume-change.oga",
                ],
                "0.3",
            ),
            SoundCue::CopiedFallback => (
                &[
                    "sounds/freedesktop/stereo/dialog-information.oga",
                    "sounds/freedesktop/stereo/dialog-warning.oga",
                    "sounds/freedesktop/stereo/bell.oga",
                ],
                "0.35",
            ),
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
                .arg("--volume")
                .arg(volume)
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

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClipboardSnapshot {
    Empty,
    Content {
        mime_type: Option<String>,
        bytes: Vec<u8>,
    },
    Unreadable(String),
}

#[cfg(any(target_os = "linux", test))]
fn pick_wayland_mime_type(types_output: &str) -> Option<String> {
    let candidates: Vec<&str> = types_output
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !matches!(
                    *line,
                    "TARGETS" | "TIMESTAMP" | "SAVE_TARGETS" | "MULTIPLE" | "DELETE"
                )
                && !line.starts_with("x-kde-")
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    for preferred in [
        "x-special/gnome-copied-files",
        "text/uri-list",
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "text/html",
        "text/rtf",
        "text/plain;charset=utf-8",
        "text/plain",
        "UTF8_STRING",
    ] {
        if let Some(&found) = candidates
            .iter()
            .find(|&&c| c.eq_ignore_ascii_case(preferred))
        {
            return Some(found.to_string());
        }
    }
    candidates.first().map(|s| (*s).to_string())
}

#[cfg(target_os = "macos")]
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    macos_native::write_pasteboard_text(text).map(|_| ())
}

#[cfg(target_os = "linux")]
fn copy_wayland_text(text: &str, sensitive: bool) -> Result<(), String> {
    if sensitive && write_stdin_command("wl-copy", &["--sensitive"], text.as_bytes()).is_ok() {
        return Ok(());
    }
    write_stdin_command("wl-copy", &[], text.as_bytes())
}

#[cfg(target_os = "linux")]
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    if is_wayland {
        copy_wayland_text(text, true)
    } else {
        write_stdin_command("xclip", &["-i", "-selection", "clipboard"], text.as_bytes())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn copy_to_clipboard(_text: &str) -> Result<(), String> {
    Err("clipboard access is only supported on macOS and Linux".to_string())
}

#[cfg(target_os = "macos")]
pub fn inject_text(
    text: &str,
    expected_window: Option<&ActiveWindow>,
    restore_clipboard: bool,
) -> Result<(), String> {
    let previous = if restore_clipboard {
        Some(macos_native::snapshot_pasteboard())
    } else {
        None
    };

    let written_change_count = macos_native::write_pasteboard_text(text)?;
    thread::sleep(Duration::from_millis(20));

    if let Some(started) = expected_window {
        if let Err(reason) = verify_paste_destination_current(started) {
            return Err(format_recovery_error(&reason, Ok(())));
        }
    }

    if let Err(err) = macos_native::send_cmd_v() {
        return Err(format_recovery_error(
            &format!("macOS Cmd+V paste failed: {err}"),
            Ok(()),
        ));
    }

    if let Some(prev) = previous {
        thread::sleep(Duration::from_millis(FALLBACK_CLIPBOARD_RESTORE_DELAY_MS));
        if macos_native::pasteboard_change_count() == Some(written_change_count) {
            if let Err(err) = macos_native::restore_pasteboard(&prev) {
                eprintln!("warning: failed restoring previous clipboard: {err}");
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn is_empty_wayland_clipboard_stderr(stderr: &[u8]) -> bool {
    let msg = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    msg.contains("nothing is copied") || msg.contains("no selection")
}

#[cfg(target_os = "linux")]
fn is_empty_xclip_stderr(stderr: &[u8]) -> bool {
    let msg = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    msg.contains("target string not available")
        || msg.contains("selection") && msg.contains("empty")
}

#[cfg(target_os = "linux")]
fn snapshot_clipboard(is_wayland: bool) -> ClipboardSnapshot {
    if is_wayland {
        match Command::new("wl-paste").arg("--list-types").output() {
            Ok(types_out) if types_out.status.success() => {
                let types_str = String::from_utf8_lossy(&types_out.stdout);
                let Some(mime) = pick_wayland_mime_type(&types_str) else {
                    return ClipboardSnapshot::Empty;
                };
                match Command::new("wl-paste")
                    .args(["--no-newline", "--type", &mime])
                    .output()
                {
                    Ok(data_out) if data_out.status.success() => {
                        if data_out.stdout.is_empty() {
                            ClipboardSnapshot::Empty
                        } else {
                            ClipboardSnapshot::Content {
                                mime_type: Some(mime),
                                bytes: data_out.stdout,
                            }
                        }
                    }
                    Ok(data_out) => ClipboardSnapshot::Unreadable(format!(
                        "wl-paste --type {mime} exited with {}",
                        data_out.status
                    )),
                    Err(err) => ClipboardSnapshot::Unreadable(format!(
                        "failed launching wl-paste for {mime}: {err}"
                    )),
                }
            }
            Ok(types_out) if is_empty_wayland_clipboard_stderr(&types_out.stderr) => {
                ClipboardSnapshot::Empty
            }
            Ok(types_out) => match Command::new("wl-paste").arg("--no-newline").output() {
                Ok(out) if out.status.success() => {
                    if out.stdout.is_empty() {
                        ClipboardSnapshot::Empty
                    } else {
                        ClipboardSnapshot::Content {
                            mime_type: None,
                            bytes: out.stdout,
                        }
                    }
                }
                Ok(out) if is_empty_wayland_clipboard_stderr(&out.stderr) => {
                    ClipboardSnapshot::Empty
                }
                Ok(out) => ClipboardSnapshot::Unreadable(format!(
                    "wl-paste exited with {} (list-types: {})",
                    out.status, types_out.status
                )),
                Err(err) => {
                    ClipboardSnapshot::Unreadable(format!("failed launching wl-paste: {err}"))
                }
            },
            Err(err) => ClipboardSnapshot::Unreadable(format!("failed launching wl-paste: {err}")),
        }
    } else {
        match Command::new("xclip")
            .args(["-o", "-selection", "clipboard"])
            .output()
        {
            Ok(out) if out.status.success() => {
                if out.stdout.is_empty() {
                    ClipboardSnapshot::Empty
                } else {
                    ClipboardSnapshot::Content {
                        mime_type: None,
                        bytes: out.stdout,
                    }
                }
            }
            Ok(out) if is_empty_xclip_stderr(&out.stderr) => ClipboardSnapshot::Empty,
            Ok(out) => ClipboardSnapshot::Unreadable(format!("xclip exited with {}", out.status)),
            Err(err) => ClipboardSnapshot::Unreadable(format!("failed launching xclip: {err}")),
        }
    }
}

#[cfg(target_os = "linux")]
fn read_current_clipboard_text(is_wayland: bool) -> Option<Vec<u8>> {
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
}

#[cfg(target_os = "linux")]
fn restore_clipboard_snapshot(
    is_wayland: bool,
    snapshot: &ClipboardSnapshot,
) -> Result<(), String> {
    if is_wayland {
        match snapshot {
            ClipboardSnapshot::Empty => {
                let status = Command::new("wl-copy")
                    .arg("--clear")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map_err(|err| format!("failed launching wl-copy --clear: {err}"))?;
                if !status.success() {
                    return Err(format!("wl-copy --clear exited with {status}"));
                }
                Ok(())
            }
            ClipboardSnapshot::Content {
                mime_type: Some(mime),
                bytes,
            } => write_stdin_command("wl-copy", &["--type", mime], bytes),
            ClipboardSnapshot::Content {
                mime_type: None,
                bytes,
            } => write_stdin_command("wl-copy", &[], bytes),
            ClipboardSnapshot::Unreadable(reason) => Err(format!(
                "previous clipboard could not be captured before paste ({reason})"
            )),
        }
    } else {
        match snapshot {
            ClipboardSnapshot::Empty => {
                write_stdin_command("xclip", &["-i", "-selection", "clipboard"], &[])
            }
            ClipboardSnapshot::Content { bytes, .. } => {
                write_stdin_command("xclip", &["-i", "-selection", "clipboard"], bytes)
            }
            ClipboardSnapshot::Unreadable(reason) => Err(format!(
                "previous clipboard could not be captured before paste ({reason})"
            )),
        }
    }
}

#[cfg(target_os = "linux")]
fn spawn_x11_paste_once_clipboard(text: &str) -> Result<std::process::Child, String> {
    let program = "xclip";
    let args = &["-i", "-selection", "clipboard", "-loops", "1"];
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("failed launching {program}: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|err| format!("failed writing stdin to {program}: {err}"))?;
    }
    Ok(child)
}

#[cfg(target_os = "linux")]
fn ensure_persistent_recovery_clipboard(
    paste_once: &mut Option<std::process::Child>,
    text: &str,
) -> Result<(), String> {
    if let Some(mut child) = paste_once.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    copy_to_clipboard(text)
}

#[cfg(target_os = "linux")]
pub fn inject_text(
    text: &str,
    expected_window: Option<&ActiveWindow>,
    restore_clipboard: bool,
) -> Result<(), String> {
    inject_text_with_timeouts(
        text,
        expected_window,
        restore_clipboard,
        PASTE_DELIVERY_WAIT_TIMEOUT_MS,
        FALLBACK_CLIPBOARD_RESTORE_DELAY_MS,
    )
}

#[cfg(target_os = "linux")]
fn inject_text_with_timeouts(
    text: &str,
    expected_window: Option<&ActiveWindow>,
    restore_clipboard: bool,
    paste_delivery_timeout_ms: u64,
    fallback_restore_delay_ms: u64,
) -> Result<(), String> {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let previous = if restore_clipboard {
        Some(snapshot_clipboard(is_wayland))
    } else {
        None
    };

    // On Wayland, clipboard managers such as `wl-paste --watch cliphist store` consume
    // `wl-copy --paste-once` offers within ~175 ms, dropping the selection before slower
    // target apps finish pasting. Prefer persistent `wl-copy --sensitive` (which also keeps
    // dictated text out of clipboard history in wl-clipboard >= 2.3 / cliphist / Klipper)
    // and restore after a settle delay. On X11, use `xclip -loops 1` when restoring.
    let mut paste_once_child = if restore_clipboard && !is_wayland {
        Some(spawn_x11_paste_once_clipboard(text)?)
    } else {
        copy_to_clipboard(text)?;
        None
    };

    thread::sleep(Duration::from_millis(20));

    let blocking_delivery = if let Some(child) = paste_once_child.as_mut() {
        match child.try_wait() {
            Ok(None) => true,
            _ => {
                // Helper already exited (e.g. a clipboard manager consumed the single paste
                // or a non-blocking helper/shim was used): repopulate persistently before paste.
                paste_once_child = None;
                copy_to_clipboard(text)?;
                thread::sleep(Duration::from_millis(20));
                false
            }
        }
    } else {
        false
    };

    // Re-verify destination focus immediately before triggering the paste shortcut
    // using a single atomic window-ID query.
    if let Some(started) = expected_window {
        if let Err(reason) = verify_paste_destination_current(started) {
            let recovery = ensure_persistent_recovery_clipboard(&mut paste_once_child, text);
            return Err(format_recovery_error(&reason, recovery));
        }
    }

    let app_name = expected_window.and_then(|w| w.app_name.as_deref());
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
            // Re-verify focus again right before trying the fallback paste tool.
            if let Some(started) = expected_window {
                if let Err(reason) = verify_paste_destination_current(started) {
                    let recovery =
                        ensure_persistent_recovery_clipboard(&mut paste_once_child, text);
                    return Err(format_recovery_error(&reason, recovery));
                }
            }
            let wtype_args: &[&str] = if terminal {
                &[
                    "-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl",
                ]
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

    if !pasted {
        // Leave dictated text persistently on the clipboard so the user can paste manually.
        let recovery = ensure_persistent_recovery_clipboard(&mut paste_once_child, text);
        return Err(format_recovery_error(
            "paste tool (ydotool/wtype/xdotool) failed",
            recovery,
        ));
    }

    if let Some(prev) = previous {
        if blocking_delivery {
            if let Some(mut child) = paste_once_child.take() {
                let deadline = Instant::now() + Duration::from_millis(paste_delivery_timeout_ms);
                let mut delivery_error: Option<String> = None;
                let mut delivered = false;
                while Instant::now() < deadline {
                    match child.try_wait() {
                        Ok(Some(status)) if status.success() => {
                            delivered = true;
                            break;
                        }
                        Ok(Some(status)) => {
                            delivery_error = Some(format!(
                                "clipboard delivery helper exited unexpectedly ({status})"
                            ));
                            break;
                        }
                        Ok(None) => thread::sleep(Duration::from_millis(20)),
                        Err(err) => {
                            delivery_error =
                                Some(format!("failed monitoring clipboard delivery ({err})"));
                            break;
                        }
                    }
                }
                if !delivered {
                    let _ = child.kill();
                    let _ = child.wait();
                    let reason = delivery_error.unwrap_or_else(|| {
                        format!(
                            "paste delivery was not confirmed within {paste_delivery_timeout_ms} ms"
                        )
                    });
                    // Do NOT restore previous clipboard over an unconfirmed paste; keep transcript
                    // persistently available so a slow destination or manual paste still receives it.
                    return Err(format_recovery_error(&reason, copy_to_clipboard(text)));
                }
            }
            // After `--paste-once` exits, the clipboard is empty unless a user copied something new.
            let current = read_current_clipboard_text(is_wayland);
            let user_replaced = matches!(
                current.as_deref(),
                Some(bytes) if !bytes.is_empty() && bytes != text.as_bytes()
            );
            if !user_replaced {
                if let Err(err) = restore_clipboard_snapshot(is_wayland, &prev) {
                    eprintln!("warning: failed restoring previous clipboard: {err}");
                }
            }
        } else {
            thread::sleep(Duration::from_millis(fallback_restore_delay_ms));
            // Respect newer user clipboard edits made while waiting for the paste to settle.
            if read_current_clipboard_text(is_wayland).as_deref() == Some(text.as_bytes()) {
                if let Err(err) = restore_clipboard_snapshot(is_wayland, &prev) {
                    eprintln!("warning: failed restoring previous clipboard: {err}");
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn inject_text(
    _text: &str,
    _expected_window: Option<&ActiveWindow>,
    _restore_clipboard: bool,
) -> Result<(), String> {
    Err("text injection is only supported on macOS and Linux".to_string())
}

struct ActiveCapture {
    recorder: Recorder,
    started_at: Instant,
    window_handle: thread::JoinHandle<ActiveWindow>,
    cfg: ClientConfig,
}

pub struct DictationController {
    capture: Mutex<Option<ActiveCapture>>,
}

impl DictationController {
    pub fn new(_cfg: ClientConfig) -> Self {
        Self {
            capture: Mutex::new(None),
        }
    }

    fn current_config(&self) -> Result<ClientConfig, String> {
        ClientConfig::load()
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
        // Snapshot the current configuration at recording start so mid-recording
        // config edits cannot redirect an active session's audio or credentials.
        let cfg = self.current_config()?;
        let recorder = Recorder::start()?;
        let window_handle = thread::spawn(active_window);
        let sound_cues = cfg.sound_cues;
        *guard = Some(ActiveCapture {
            recorder,
            started_at: Instant::now(),
            window_handle,
            cfg,
        });
        play_cue(sound_cues, SoundCue::Start);
        Ok(())
    }

    pub fn cancel_recording(&self) {
        let cancelled = self.capture.lock().ok().and_then(|mut guard| guard.take());
        if let Some(active) = cancelled {
            let sound_cues = active.cfg.sound_cues;
            let _ = active.recorder.stop();
            play_cue(sound_cues, SoundCue::Cancel);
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
        let started_window = active.window_handle.join().unwrap_or_default();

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

        let cfg = active.cfg;
        if verify_paste_destination_current(&started_window).is_ok() {
            play_cue(cfg.sound_cues, SoundCue::Stop);
        }

        let started_req = Instant::now();
        let opts = DictateOptions {
            style: cfg.default_style.clone(),
            app_name: started_window.app_name.clone(),
            emphasis: cfg.emphasis,
            preserve_terms: cfg.preserve_terms.clone(),
        };
        let resp = api::dictate_wav(&cfg, &captured.wav_bytes, &opts)?;
        let text = resp.text.trim().to_string();
        if text.is_empty() {
            return Ok(None);
        }

        if let Err(reason) = verify_paste_destination_current(&started_window) {
            play_cue(cfg.sound_cues, SoundCue::CopiedFallback);
            return Err(format_recovery_error(&reason, copy_to_clipboard(&text)));
        }

        if let Err(err) = inject_text(&text, Some(&started_window), cfg.restore_clipboard) {
            play_cue(cfg.sound_cues, SoundCue::CopiedFallback);
            return Err(err);
        }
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
            started_window.app_name.as_deref().unwrap_or("unknown"),
            resp.style.as_deref().unwrap_or("default"),
            stressed_count,
            q_prob,
        );
        Ok(Some(text))
    }
}

fn daemon_read_timeout(cmd: &str) -> Duration {
    match cmd.trim() {
        "stop" | "toggle" => Duration::from_secs(DAEMON_DICTATE_TIMEOUT_SECS),
        _ => Duration::from_secs(DAEMON_CONTROL_TIMEOUT_SECS),
    }
}

fn send_daemon_command_at(path: &Path, cmd: &str) -> Result<String, String> {
    let mut stream = UnixStream::connect(path).map_err(|err| {
        format!(
            "untyped daemon is not running at {} ({err}); start it with `untyped daemon`",
            path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(daemon_read_timeout(cmd)));
    writeln!(stream, "{cmd}").map_err(|err| format!("failed sending command to daemon: {err}"))?;
    let mut reply = String::new();
    (&stream)
        .take(MAX_DAEMON_REPLY_BYTES)
        .read_to_string(&mut reply)
        .map_err(|err| format!("failed reading daemon reply: {err}"))?;
    // Remove only the LF written by writeln!; all earlier bytes belong to the reply.
    let trimmed = reply.strip_suffix('\n').unwrap_or(&reply);
    if let Some(err_msg) = trimmed.strip_prefix("ERR ") {
        Err(err_msg.to_string())
    } else {
        Ok(trimmed.strip_prefix("OK ").unwrap_or(trimmed).to_string())
    }
}

pub fn send_daemon_command(cmd: &str) -> Result<String, String> {
    send_daemon_command_at(&socket_path(), cmd)
}

fn handle_socket_client(mut stream: UnixStream, controller: &DictationController) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut line = String::new();
    let read_ok = {
        let mut reader = BufReader::new((&stream).take(4096));
        reader.read_line(&mut line).is_ok()
    };
    if !read_ok || !line.ends_with('\n') {
        let _ = writeln!(stream, "ERR invalid or unterminated command");
        return;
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
            let state = if controller.is_recording() {
                "recording"
            } else {
                "ready"
            };
            match controller.current_config() {
                Ok(cfg) => format!("OK {state} (gateway={})", cfg.gateway_url),
                Err(err) => format!("OK {state} (config error: {err})"),
            }
        }
        other => format!("ERR unknown command: {other}"),
    };
    let _ = writeln!(stream, "{reply}");
}

fn spawn_socket_server(
    controller: Arc<DictationController>,
) -> Result<(thread::JoinHandle<()>, DaemonLock), String> {
    let path = socket_path();
    let (listener, lock) = bind_private_socket(&path)?;
    let active_clients = Arc::new(AtomicUsize::new(0));

    let handle = thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                continue;
            };
            let prev = active_clients.fetch_add(1, Ordering::AcqRel);
            if prev >= MAX_CONCURRENT_SOCKET_CLIENTS {
                active_clients.fetch_sub(1, Ordering::AcqRel);
                let _ = writeln!(stream, "ERR daemon busy; too many concurrent commands");
                continue;
            }
            let ctrl = Arc::clone(&controller);
            let counter = Arc::clone(&active_clients);
            thread::spawn(move || {
                handle_socket_client(stream, &ctrl);
                counter.fetch_sub(1, Ordering::AcqRel);
            });
        }
    });
    Ok((handle, lock))
}

pub fn run_daemon(cfg: ClientConfig, debug_keys: bool) -> Result<(), String> {
    let controller = Arc::new(DictationController::new(cfg.clone()));
    let (sock_handle, _lock) = spawn_socket_server(Arc::clone(&controller))?;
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
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::ptr;
    use std::sync::{mpsc, Arc};
    use std::thread;

    use super::{
        format_macos_window_id, ActiveWindow, DictationController, HotkeyEvent, HotkeyStateMachine,
    };

    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_SESSION_EVENT_TAP: u32 = 1;
    const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1;
    const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 16;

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
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *mut c_void;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXUIElementCreateSystemWide() -> *mut c_void;
        fn AXUIElementCreateApplication(pid: i32) -> *mut c_void;
        fn AXUIElementCopyAttributeValue(
            element: *mut c_void,
            attribute: *const c_void,
            value: *mut *mut c_void,
        ) -> i32;
        fn AXUIElementGetPid(element: *mut c_void, pid: *mut i32) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopCommonModes: *const c_void;
        fn CFHash(cf: *const c_void) -> usize;
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFEqual(cf1: *const c_void, cf2: *const c_void) -> bool;
        fn CFArrayGetCount(the_array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
        fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void)
            -> bool;
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> bool;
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

    pub struct AxWindowRef(*mut c_void);

    // Safety: CoreFoundation `AXUIElementRef` handles are reference-counted immutable
    // references that may be retained, compared with `CFEqual`, and released across threads.
    unsafe impl Send for AxWindowRef {}
    unsafe impl Sync for AxWindowRef {}

    impl AxWindowRef {
        unsafe fn from_owned(ptr: *mut c_void) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self(ptr))
            }
        }
    }

    impl Clone for AxWindowRef {
        fn clone(&self) -> Self {
            unsafe {
                let _ = CFRetain(self.0 as *const c_void);
            }
            Self(self.0)
        }
    }

    impl PartialEq for AxWindowRef {
        fn eq(&self, other: &Self) -> bool {
            unsafe { CFEqual(self.0 as *const c_void, other.0 as *const c_void) }
        }
    }

    impl Eq for AxWindowRef {}

    impl std::fmt::Debug for AxWindowRef {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_tuple("AxWindowRef").field(&self.0).finish()
        }
    }

    impl Drop for AxWindowRef {
        fn drop(&mut self) {
            unsafe {
                CFRelease(self.0);
            }
        }
    }

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    #[link(name = "Foundation", kind = "framework")]
    extern "C" {}

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    pub enum PasteboardSnapshot {
        Empty,
        Items(Vec<Vec<(String, Vec<u8>)>>),
        Unreadable(String),
    }

    unsafe fn cf_string_to_rust(cf_str: *const c_void) -> Option<String> {
        if cf_str.is_null() {
            return None;
        }
        let mut buf = [0 as c_char; 512];
        if CFStringGetCString(
            cf_str,
            buf.as_mut_ptr(),
            buf.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        ) {
            let s = CStr::from_ptr(buf.as_ptr())
                .to_string_lossy()
                .trim()
                .to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        } else {
            None
        }
    }

    unsafe fn ax_copy_attr_with_err(element: *mut c_void, attr_name: &CStr) -> (*mut c_void, i32) {
        let key =
            CFStringCreateWithCString(ptr::null(), attr_name.as_ptr(), K_CF_STRING_ENCODING_UTF8);
        if key.is_null() {
            return (ptr::null_mut(), -1);
        }
        let mut val: *mut c_void = ptr::null_mut();
        let err = AXUIElementCopyAttributeValue(element, key, &mut val);
        CFRelease(key as *mut c_void);
        if err == 0 {
            (val, 0)
        } else {
            if !val.is_null() {
                CFRelease(val);
            }
            (ptr::null_mut(), err)
        }
    }

    unsafe fn cf_dict_get_i64(dict: *const c_void, key: &CStr) -> Option<i64> {
        let cf_key =
            CFStringCreateWithCString(ptr::null(), key.as_ptr(), K_CF_STRING_ENCODING_UTF8);
        if cf_key.is_null() {
            return None;
        }
        let cf_num = CFDictionaryGetValue(dict, cf_key);
        CFRelease(cf_key as *mut c_void);
        if cf_num.is_null() {
            return None;
        }
        let mut out: i64 = 0;
        if CFNumberGetValue(
            cf_num,
            K_CF_NUMBER_SINT64_TYPE,
            (&mut out as *mut i64).cast::<c_void>(),
        ) {
            Some(out)
        } else {
            None
        }
    }

    unsafe fn frontmost_app_via_workspace() -> Option<(i32, Option<String>)> {
        with_autorelease_pool(|| {
            let ws_cls = objc_getClass(c"NSWorkspace".as_ptr());
            if ws_cls.is_null() {
                return None;
            }
            let ws = msg_ptr_0(ws_cls, sel_registerName(c"sharedWorkspace".as_ptr()));
            if ws.is_null() {
                return None;
            }
            let app = msg_ptr_0(ws, sel_registerName(c"frontmostApplication".as_ptr()));
            if app.is_null() {
                return None;
            }
            let pid = msg_i32_0(app, sel_registerName(c"processIdentifier".as_ptr()));
            if pid <= 0 {
                return None;
            }
            let name_obj = msg_ptr_0(app, sel_registerName(c"localizedName".as_ptr()));
            let app_name = if !name_obj.is_null() {
                let cstr = msg_cstr_0(name_obj, sel_registerName(c"UTF8String".as_ptr()));
                if !cstr.is_null() {
                    let s = CStr::from_ptr(cstr).to_string_lossy().trim().to_string();
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                } else {
                    None
                }
            } else {
                None
            };
            Some((pid, app_name))
        })
    }

    unsafe fn topmost_cg_window_number_for_pid(target_pid: i32) -> Option<i64> {
        let list = CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        );
        if list.is_null() {
            return None;
        }
        let count = CFArrayGetCount(list as *const c_void);
        let mut fallback_non_zero: Option<i64> = None;
        let mut result: Option<i64> = None;
        for idx in 0..count {
            let dict = CFArrayGetValueAtIndex(list as *const c_void, idx);
            if dict.is_null() {
                continue;
            }
            let Some(owner_pid) = cf_dict_get_i64(dict, c"kCGWindowOwnerPID") else {
                continue;
            };
            if owner_pid != i64::from(target_pid) {
                continue;
            }
            let Some(win_num) = cf_dict_get_i64(dict, c"kCGWindowNumber") else {
                continue;
            };
            if win_num <= 0 {
                continue;
            }
            let layer = cf_dict_get_i64(dict, c"kCGWindowLayer").unwrap_or(0);
            if layer == 0 {
                result = Some(win_num);
                break;
            }
            if layer > 0 && fallback_non_zero.is_none() {
                fallback_non_zero = Some(win_num);
            }
        }
        CFRelease(list);
        result.or(fallback_non_zero)
    }

    /// Return the keyboard-focused macOS application and window via Accessibility
    /// (`AXFocusedApplication` / `NSWorkspace.frontmostApplication` + `AXFocusedWindow`,
    /// falling back to `AXFocusedUIElement.AXWindow`, `AXMainWindow`, `AXWindows[0]`, or
    /// the frontmost app's topmost `CGWindowNumber` for apps whose AX tree omits window attributes).
    pub fn focused_window() -> ActiveWindow {
        unsafe {
            let ax_trusted = AXIsProcessTrusted();
            if !ax_trusted {
                return ActiveWindow::default();
            }

            let system_wide = AXUIElementCreateSystemWide();
            let (mut focused_app, app_err) = if !system_wide.is_null() {
                ax_copy_attr_with_err(system_wide, c"AXFocusedApplication")
            } else {
                (ptr::null_mut(), -1)
            };

            let mut pid: i32 = 0;
            let mut app_name: Option<String> = None;

            if !focused_app.is_null() {
                let pid_err = AXUIElementGetPid(focused_app, &mut pid);
                if pid_err != 0 || pid <= 0 {
                    CFRelease(focused_app);
                    focused_app = ptr::null_mut();
                    pid = 0;
                } else {
                    let (title_cf, _) = ax_copy_attr_with_err(focused_app, c"AXTitle");
                    app_name = cf_string_to_rust(title_cf);
                    if !title_cf.is_null() {
                        CFRelease(title_cf);
                    }
                }
            }

            if focused_app.is_null() {
                if let Some((ws_pid, ws_name)) = frontmost_app_via_workspace() {
                    pid = ws_pid;
                    app_name = ws_name;
                    focused_app = AXUIElementCreateApplication(pid);
                }
            }

            if pid <= 0 || pid as u32 == std::process::id() {
                if !focused_app.is_null() {
                    CFRelease(focused_app);
                }
                if !system_wide.is_null() {
                    CFRelease(system_wide);
                }
                eprintln!(
                    "macOS active window lookup failed: no focused application (ax_err={app_err}, pid={pid})"
                );
                return ActiveWindow::default();
            }

            let mut focused_win: *mut c_void = ptr::null_mut();
            let mut win_err: i32 = 0;

            if !focused_app.is_null() {
                let (w, e) = ax_copy_attr_with_err(focused_app, c"AXFocusedWindow");
                focused_win = w;
                win_err = e;

                if focused_win.is_null() {
                    let (el, _) = ax_copy_attr_with_err(focused_app, c"AXFocusedUIElement");
                    let el = if !el.is_null() {
                        el
                    } else if !system_wide.is_null() {
                        ax_copy_attr_with_err(system_wide, c"AXFocusedUIElement").0
                    } else {
                        ptr::null_mut()
                    };
                    if !el.is_null() {
                        let (w2, _) = ax_copy_attr_with_err(el, c"AXWindow");
                        focused_win = w2;
                        CFRelease(el);
                    }
                }

                if focused_win.is_null() {
                    let (w3, _) = ax_copy_attr_with_err(focused_app, c"AXMainWindow");
                    focused_win = w3;
                }

                if focused_win.is_null() {
                    let (wins, _) = ax_copy_attr_with_err(focused_app, c"AXWindows");
                    if !wins.is_null() {
                        if CFArrayGetCount(wins as *const c_void) > 0 {
                            let first = CFArrayGetValueAtIndex(wins as *const c_void, 0);
                            if !first.is_null() {
                                let _ = CFRetain(first);
                                focused_win = first as *mut c_void;
                            }
                        }
                        CFRelease(wins);
                    }
                }

                CFRelease(focused_app);
            }

            if !system_wide.is_null() {
                CFRelease(system_wide);
            }

            if !focused_win.is_null() {
                let win_hash = (CFHash(focused_win as *const c_void) as u64).max(1);
                let ax_window = AxWindowRef::from_owned(focused_win);
                return ActiveWindow {
                    app_name,
                    window_id: format_macos_window_id(i64::from(pid), win_hash),
                    ax_window,
                };
            }

            if let Some(cg_win_num) = topmost_cg_window_number_for_pid(pid) {
                return ActiveWindow {
                    app_name,
                    window_id: Some(format!("macos:{pid}:cg:{cg_win_num}")),
                    ax_window: None,
                };
            }

            eprintln!(
                "macOS active window lookup failed for app={} pid={} (ax_app_err={app_err}, ax_win_err={win_err})",
                app_name.as_deref().unwrap_or("unknown"),
                pid
            );
            ActiveWindow {
                app_name,
                window_id: None,
                ax_window: None,
            }
        }
    }

    // Typed Objective-C message send helpers (non-variadic for ARM64 ABI safety).
    unsafe fn msg_i32_0(obj: *mut c_void, sel: *mut c_void) -> i32 {
        let f: extern "C" fn(*mut c_void, *mut c_void) -> i32 =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel)
    }
    unsafe fn msg_ptr_0(obj: *mut c_void, sel: *mut c_void) -> *mut c_void {
        let f: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel)
    }

    unsafe fn msg_isize_0(obj: *mut c_void, sel: *mut c_void) -> isize {
        let f: extern "C" fn(*mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel)
    }

    unsafe fn msg_usize_0(obj: *mut c_void, sel: *mut c_void) -> usize {
        let f: extern "C" fn(*mut c_void, *mut c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel)
    }

    unsafe fn msg_cstr_0(obj: *mut c_void, sel: *mut c_void) -> *const c_char {
        let f: extern "C" fn(*mut c_void, *mut c_void) -> *const c_char =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel)
    }

    unsafe fn msg_bytes_0(obj: *mut c_void, sel: *mut c_void) -> *const u8 {
        let f: extern "C" fn(*mut c_void, *mut c_void) -> *const u8 =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel)
    }

    unsafe fn msg_ptr_usize(obj: *mut c_void, sel: *mut c_void, arg: usize) -> *mut c_void {
        let f: extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel, arg)
    }

    unsafe fn msg_ptr_ptr(obj: *mut c_void, sel: *mut c_void, arg: *mut c_void) -> *mut c_void {
        let f: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel, arg)
    }

    unsafe fn msg_ptr_cstr(obj: *mut c_void, sel: *mut c_void, arg: *const c_char) -> *mut c_void {
        let f: extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel, arg)
    }

    unsafe fn msg_ptr_bytes_len(
        obj: *mut c_void,
        sel: *mut c_void,
        bytes: *const u8,
        len: usize,
    ) -> *mut c_void {
        let f: extern "C" fn(*mut c_void, *mut c_void, *const u8, usize) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel, bytes, len)
    }

    unsafe fn msg_bool_ptr(obj: *mut c_void, sel: *mut c_void, arg: *mut c_void) -> bool {
        let f: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> bool =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel, arg)
    }

    unsafe fn msg_bool_ptr_ptr(
        obj: *mut c_void,
        sel: *mut c_void,
        a: *mut c_void,
        b: *mut c_void,
    ) -> bool {
        let f: extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> bool =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel, a, b)
    }

    unsafe fn msg_void_ptr(obj: *mut c_void, sel: *mut c_void, arg: *mut c_void) {
        let f: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel, arg);
    }

    unsafe fn msg_void_0(obj: *mut c_void, sel: *mut c_void) {
        let f: extern "C" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel);
    }

    unsafe fn with_autorelease_pool<T>(f: impl FnOnce() -> T) -> T {
        let pool_cls = objc_getClass(c"NSAutoreleasePool".as_ptr());
        let pool = if !pool_cls.is_null() {
            let alloc = msg_ptr_0(pool_cls, sel_registerName(c"alloc".as_ptr()));
            if !alloc.is_null() {
                msg_ptr_0(alloc, sel_registerName(c"init".as_ptr()))
            } else {
                ptr::null_mut()
            }
        } else {
            ptr::null_mut()
        };
        let out = f();
        if !pool.is_null() {
            msg_void_0(pool, sel_registerName(c"drain".as_ptr()));
        }
        out
    }

    unsafe fn general_pasteboard() -> *mut c_void {
        let cls = objc_getClass(c"NSPasteboard".as_ptr());
        if cls.is_null() {
            return ptr::null_mut();
        }
        msg_ptr_0(cls, sel_registerName(c"generalPasteboard".as_ptr()))
    }

    unsafe fn ns_string_from_rust(s: &str) -> *mut c_void {
        let Ok(cstr) = CString::new(s) else {
            return ptr::null_mut();
        };
        let cls = objc_getClass(c"NSString".as_ptr());
        if cls.is_null() {
            return ptr::null_mut();
        }
        msg_ptr_cstr(
            cls,
            sel_registerName(c"stringWithUTF8String:".as_ptr()),
            cstr.as_ptr(),
        )
    }

    pub fn pasteboard_change_count() -> Option<isize> {
        unsafe {
            with_autorelease_pool(|| {
                let pb = general_pasteboard();
                if pb.is_null() {
                    return None;
                }
                Some(msg_isize_0(pb, sel_registerName(c"changeCount".as_ptr())))
            })
        }
    }

    /// Snapshot all NSPasteboard items and all UTI representations (text, images, RTF, files).
    pub fn snapshot_pasteboard() -> PasteboardSnapshot {
        unsafe {
            with_autorelease_pool(|| {
                let pb = general_pasteboard();
                if pb.is_null() {
                    return PasteboardSnapshot::Unreadable(
                        "NSPasteboard.generalPasteboard unavailable".to_string(),
                    );
                }
                let items = msg_ptr_0(pb, sel_registerName(c"pasteboardItems".as_ptr()));
                if items.is_null() {
                    return PasteboardSnapshot::Empty;
                }
                let sel_count = sel_registerName(c"count".as_ptr());
                let sel_obj_at = sel_registerName(c"objectAtIndex:".as_ptr());
                let sel_types = sel_registerName(c"types".as_ptr());
                let sel_data_for = sel_registerName(c"dataForType:".as_ptr());
                let sel_utf8 = sel_registerName(c"UTF8String".as_ptr());
                let sel_len = sel_registerName(c"length".as_ptr());
                let sel_bytes = sel_registerName(c"bytes".as_ptr());

                let item_count = msg_usize_0(items, sel_count);
                if item_count == 0 {
                    return PasteboardSnapshot::Empty;
                }
                let mut saved_items = Vec::with_capacity(item_count);
                for i in 0..item_count {
                    let item = msg_ptr_usize(items, sel_obj_at, i);
                    if item.is_null() {
                        return PasteboardSnapshot::Unreadable(
                            "pasteboard returned a null item".to_string(),
                        );
                    }
                    let types = msg_ptr_0(item, sel_types);
                    if types.is_null() {
                        return PasteboardSnapshot::Unreadable(
                            "pasteboard item returned null types".to_string(),
                        );
                    }
                    let type_count = msg_usize_0(types, sel_count);
                    if type_count == 0 {
                        return PasteboardSnapshot::Unreadable(
                            "pasteboard item declared no representations".to_string(),
                        );
                    }
                    let mut reps = Vec::with_capacity(type_count);
                    for j in 0..type_count {
                        let uti_obj = msg_ptr_usize(types, sel_obj_at, j);
                        if uti_obj.is_null() {
                            return PasteboardSnapshot::Unreadable(
                                "pasteboard item contained a null UTI".to_string(),
                            );
                        }
                        let uti_cstr = msg_cstr_0(uti_obj, sel_utf8);
                        if uti_cstr.is_null() {
                            return PasteboardSnapshot::Unreadable(
                                "pasteboard item contained an unreadable UTI string".to_string(),
                            );
                        }
                        let uti = CStr::from_ptr(uti_cstr).to_string_lossy().into_owned();
                        let ns_data = msg_ptr_ptr(item, sel_data_for, uti_obj);
                        if ns_data.is_null() {
                            return PasteboardSnapshot::Unreadable(format!(
                                "pasteboard representation '{uti}' could not be read"
                            ));
                        }
                        let len = msg_usize_0(ns_data, sel_len);
                        let ptr = msg_bytes_0(ns_data, sel_bytes);
                        if len > 0 && ptr.is_null() {
                            return PasteboardSnapshot::Unreadable(format!(
                                "pasteboard representation '{uti}' had null byte buffer"
                            ));
                        }
                        let bytes = if len > 0 {
                            std::slice::from_raw_parts(ptr, len).to_vec()
                        } else {
                            Vec::new()
                        };
                        reps.push((uti, bytes));
                    }
                    saved_items.push(reps);
                }
                PasteboardSnapshot::Items(saved_items)
            })
        }
    }

    pub fn write_pasteboard_text(text: &str) -> Result<isize, String> {
        unsafe {
            with_autorelease_pool(|| {
                let pb = general_pasteboard();
                if pb.is_null() {
                    return Err("NSPasteboard.generalPasteboard unavailable".to_string());
                }
                let _ = msg_isize_0(pb, sel_registerName(c"clearContents".as_ptr()));
                let ns_text = ns_string_from_rust(text);
                let ns_uti = ns_string_from_rust("public.utf8-plain-text");
                if ns_text.is_null() || ns_uti.is_null() {
                    return Err("failed allocating NSString for macOS pasteboard".to_string());
                }
                let ok = msg_bool_ptr_ptr(
                    pb,
                    sel_registerName(c"setString:forType:".as_ptr()),
                    ns_text,
                    ns_uti,
                );
                if !ok {
                    return Err("NSPasteboard.setString:forType: failed".to_string());
                }
                Ok(msg_isize_0(pb, sel_registerName(c"changeCount".as_ptr())))
            })
        }
    }

    pub fn restore_pasteboard(snapshot: &PasteboardSnapshot) -> Result<(), String> {
        unsafe {
            with_autorelease_pool(|| {
                let pb = general_pasteboard();
                if pb.is_null() {
                    return Err("NSPasteboard.generalPasteboard unavailable".to_string());
                }
                match snapshot {
                    PasteboardSnapshot::Empty => {
                        let _ = msg_isize_0(pb, sel_registerName(c"clearContents".as_ptr()));
                        Ok(())
                    }
                    PasteboardSnapshot::Unreadable(reason) => Err(format!(
                        "previous clipboard could not be captured before paste ({reason})"
                    )),
                    PasteboardSnapshot::Items(saved_items) => {
                        let arr_cls = objc_getClass(c"NSMutableArray".as_ptr());
                        let item_cls = objc_getClass(c"NSPasteboardItem".as_ptr());
                        let data_cls = objc_getClass(c"NSData".as_ptr());
                        if arr_cls.is_null() || item_cls.is_null() || data_cls.is_null() {
                            return Err(
                                "AppKit/Foundation pasteboard classes unavailable".to_string()
                            );
                        }
                        let ns_arr = msg_ptr_usize(
                            arr_cls,
                            sel_registerName(c"arrayWithCapacity:".as_ptr()),
                            saved_items.len(),
                        );
                        if ns_arr.is_null() {
                            return Err("failed allocating NSMutableArray for pasteboard restore"
                                .to_string());
                        }
                        let sel_alloc = sel_registerName(c"alloc".as_ptr());
                        let sel_init = sel_registerName(c"init".as_ptr());
                        let sel_autorelease = sel_registerName(c"autorelease".as_ptr());
                        let sel_data_bytes = sel_registerName(c"dataWithBytes:length:".as_ptr());
                        let sel_set_data = sel_registerName(c"setData:forType:".as_ptr());
                        let sel_add_obj = sel_registerName(c"addObject:".as_ptr());

                        for reps in saved_items {
                            let raw_item = msg_ptr_0(item_cls, sel_alloc);
                            if raw_item.is_null() {
                                return Err(
                                    "failed allocating NSPasteboardItem for pasteboard restore"
                                        .to_string(),
                                );
                            }
                            let item = msg_ptr_0(raw_item, sel_init);
                            if item.is_null() {
                                return Err(
                                    "failed initializing NSPasteboardItem for pasteboard restore"
                                        .to_string(),
                                );
                            }
                            let item = msg_ptr_0(item, sel_autorelease);
                            for (uti, bytes) in reps {
                                let ns_uti = ns_string_from_rust(uti);
                                if ns_uti.is_null() {
                                    return Err(format!(
                                        "failed allocating NSString for pasteboard UTI '{uti}'"
                                    ));
                                }
                                let ns_data = msg_ptr_bytes_len(
                                    data_cls,
                                    sel_data_bytes,
                                    bytes.as_ptr(),
                                    bytes.len(),
                                );
                                if ns_data.is_null() {
                                    return Err(format!(
                                        "failed allocating NSData for pasteboard UTI '{uti}'"
                                    ));
                                }
                                if !msg_bool_ptr_ptr(item, sel_set_data, ns_data, ns_uti) {
                                    return Err(format!(
                                        "NSPasteboardItem.setData:forType: failed for '{uti}'"
                                    ));
                                }
                            }
                            msg_void_ptr(ns_arr, sel_add_obj, item);
                        }
                        let _ = msg_isize_0(pb, sel_registerName(c"clearContents".as_ptr()));
                        let ok =
                            msg_bool_ptr(pb, sel_registerName(c"writeObjects:".as_ptr()), ns_arr);
                        if !ok {
                            return Err("NSPasteboard.writeObjects: failed".to_string());
                        }
                        Ok(())
                    }
                }
            })
        }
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

    pub fn send_cmd_v() -> Result<(), String> {
        unsafe {
            if !AXIsProcessTrusted() {
                return Err("Accessibility permission is not granted for Untyped.app".to_string());
            }
            let down = CGEventCreateKeyboardEvent(ptr::null_mut(), K_VK_ANSI_V, true);
            if down.is_null() {
                return Err("failed creating Cmd+V key-down event".to_string());
            }
            let up = CGEventCreateKeyboardEvent(ptr::null_mut(), K_VK_ANSI_V, false);
            if up.is_null() {
                CFRelease(down);
                return Err("failed creating Cmd+V key-up event".to_string());
            }
            CGEventSetFlags(down, K_CG_EVENT_FLAG_MASK_COMMAND);
            CGEventPost(K_CG_HID_EVENT_TAP, down);
            CFRelease(down);

            CGEventSetFlags(up, K_CG_EVENT_FLAG_MASK_COMMAND);
            CGEventPost(K_CG_HID_EVENT_TAP, up);
            CFRelease(up);
        }
        Ok(())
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
                "warning: Accessibility is not granted for this process; Cmd+V auto-paste requires System Settings -> Privacy & Security -> Device Control and Data Access (Accessibility on macOS 15 and earlier)"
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
        let dir = PathBuf::from(format!(
            "/tmp/vf-t-{}-{}",
            std::process::id(),
            current_uid()
        ));
        let _ = fs::remove_dir_all(&dir);
        let sock = dir.join("untyped.sock");

        let (listener, lock) = bind_private_socket(&sock).expect("bind private socket");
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
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_preserves_legacy_listener_and_unrelated_files() {
        let dir = PathBuf::from(format!("/tmp/untyped-legacy-{}", std::process::id()));
        ensure_private_socket_dir(&dir).unwrap();
        let sock = dir.join("untyped.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let inode = fs::metadata(&sock).unwrap().ino();
        assert!(bind_private_socket(&sock)
            .unwrap_err()
            .contains("listening"));
        assert_eq!(fs::metadata(&sock).unwrap().ino(), inode);
        drop(listener);
        fs::remove_file(&sock).unwrap();

        fs::write(&sock, b"keep").unwrap();
        assert!(bind_private_socket(&sock).is_err());
        assert_eq!(fs::read(&sock).unwrap(), b"keep");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_second_daemon_and_recovers_after_stale_socket() {
        let dir = PathBuf::from(format!(
            "/tmp/vf-lock-{}-{}",
            std::process::id(),
            current_uid()
        ));
        let _ = fs::remove_dir_all(&dir);
        let sock = dir.join("untyped.sock");

        let (listener, lock) = bind_private_socket(&sock).expect("first daemon binds");

        // Second daemon start must fail without unlinking or replacing the active socket.
        let err = bind_private_socket(&sock).expect_err("second daemon must fail");
        assert!(err.contains("already running"));
        assert!(UnixStream::connect(&sock).is_ok());

        // Simulate a crash: listener and lock drop while the stale socket file remains on disk.
        drop(listener);
        drop(lock);
        assert!(fs::symlink_metadata(&sock).is_ok());

        let (recovered_listener, recovered_lock) =
            bind_private_socket(&sock).expect("daemon must recover from stale socket");
        assert!(UnixStream::connect(&sock).is_ok());

        drop(recovered_listener);
        drop(recovered_lock);

        // An active legacy daemon without untyped.lock must also prevent stealing its socket.
        let legacy_sock = dir.join("untyped.sock");
        let _ = fs::remove_file(&legacy_sock);
        let _legacy_listener = UnixListener::bind(&legacy_sock).expect("bind legacy socket");
        let legacy_err = bind_private_socket(&legacy_sock)
            .expect_err("must not unlink an actively listening legacy socket");
        assert!(legacy_err.contains("already listening"));
        drop(_legacy_listener);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn socket_round_trip_preserves_multiline_transcripts_and_errors() {
        let dir = PathBuf::from(format!(
            "/tmp/vf-ml-{}-{}",
            std::process::id(),
            current_uid()
        ));
        let _ = fs::remove_dir_all(&dir);
        let sock = dir.join("untyped.sock");
        let (listener, _lock) = bind_private_socket(&sock).expect("bind test socket");

        let server = thread::spawn(move || {
            for reply in [
                "OK First paragraph.\n\nSecond paragraph.\nThird line",
                "OK café\r\n\r\n2. finish\n\n",
                "ERR line one error\nline two detail",
            ] {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut req = String::new();
                let mut reader = BufReader::new(&stream);
                let _ = reader.read_line(&mut req);
                let _ = writeln!(stream, "{reply}");
            }
        });

        let ok = send_daemon_command_at(&sock, "stop").expect("multiline ok");
        assert_eq!(ok, "First paragraph.\n\nSecond paragraph.\nThird line");

        let toggled = send_daemon_command_at(&sock, "toggle").expect("multiline toggle");
        assert_eq!(toggled, "café\r\n\r\n2. finish\n\n");

        let err = send_daemon_command_at(&sock, "stop").expect_err("multiline err");
        assert_eq!(err, "line one error\nline two detail");

        server.join().expect("server thread");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_timeouts_match_dictation_window() {
        assert!(daemon_read_timeout("stop") > api::DICTATE_HTTP_TIMEOUT);
        assert!(daemon_read_timeout("toggle") > api::DICTATE_HTTP_TIMEOUT);
        assert!(daemon_read_timeout("status") <= Duration::from_secs(10));
    }

    #[test]
    fn verifies_paste_destination_across_window_and_focus_changes() {
        let win_a = parse_hyprctl_active_window(
            r#"{"address":"0x111","class":"Slack","initialClass":"Slack"}"#,
        );
        let win_a_same = parse_hyprctl_active_window(
            r#"{"address":"0x111","class":"Slack","initialClass":"Slack"}"#,
        );
        let win_b_same_app = parse_hyprctl_active_window(
            r#"{"address":"0x222","class":"Slack","initialClass":"Slack"}"#,
        );
        let terminal =
            parse_hyprctl_active_window(r#"{"address":"0x333","class":"com.mitchellh.ghostty"}"#);
        let empty = parse_hyprctl_active_window("{}");
        let unknown = ActiveWindow::default();

        assert!(verify_paste_destination(&win_a, &win_a_same).is_ok());
        assert!(verify_paste_destination(&win_a, &win_b_same_app).is_err());
        assert!(verify_paste_destination(&win_a, &terminal).is_err());
        assert!(verify_paste_destination(&win_a, &empty).is_err());
        assert!(verify_paste_destination(&win_a, &unknown).is_err());
        assert!(verify_paste_destination(&unknown, &unknown).is_err());
        assert!(verify_paste_destination(&empty, &empty).is_err());
    }

    #[test]
    fn formats_stable_macos_window_ids() {
        assert_eq!(
            format_macos_window_id(4242, 0x2329).as_deref(),
            Some("macos:4242:2329")
        );
        assert_ne!(
            format_macos_window_id(4242, 0x2329),
            format_macos_window_id(4242, 0x232a)
        );
        assert_eq!(format_macos_window_id(0, 0x2329), None);
        assert_eq!(format_macos_window_id(4242, 0), None);
    }

    #[test]
    fn picks_wayland_mime_type_preserving_non_text_clipboards() {
        assert_eq!(
            pick_wayland_mime_type("text/plain\ntext/uri-list\nx-special/gnome-copied-files\n"),
            Some("x-special/gnome-copied-files".to_string())
        );
        assert_eq!(
            pick_wayland_mime_type("text/plain;charset=utf-8\ntext/uri-list\n"),
            Some("text/uri-list".to_string())
        );
        assert_eq!(
            pick_wayland_mime_type("TARGETS\nimage/png\ntext/plain\n"),
            Some("image/png".to_string())
        );
        assert_eq!(
            pick_wayland_mime_type("text/html\ntext/plain;charset=utf-8\n"),
            Some("text/html".to_string())
        );
        assert_eq!(
            pick_wayland_mime_type("TARGETS\nx-kde-passwordManagerHint\n"),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inject_text_preserves_clipboards_and_blocks_late_focus_changes() {
        use std::os::unix::fs::PermissionsExt;

        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().expect("env lock");

        let root = PathBuf::from(format!(
            "/tmp/vf-clip-{}-{}",
            std::process::id(),
            current_uid()
        ));
        let _ = fs::remove_dir_all(&root);
        let bin_dir = root.join("bin");
        let state_dir = root.join("state");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        fs::create_dir_all(&state_dir).expect("state dir");

        let write_script = |name: &str, body: &str| {
            let path = bin_dir.join(name);
            fs::write(&path, body).expect("write script");
            fs::set_permissions(&path, Permissions::from_mode(0o755)).expect("chmod");
        };

        let state_str = state_dir.display().to_string();
        write_script(
            "hyprctl",
            &format!(
                r#"#!/bin/sh
STATE="{state_str}"
[ -f "$STATE/window_json" ] || exit 1
cat "$STATE/window_json"
"#
            ),
        );
        write_script(
            "xdotool",
            r#"#!/bin/sh
echo "999999"
"#,
        );
        write_script(
            "wl-paste",
            &format!(
                r#"#!/bin/sh
STATE="{state_str}"
if [ -f "$STATE/fail_snapshot" ]; then
  echo "compositor error" >&2
  exit 1
fi
if [ "$1" = "--list-types" ]; then
  if [ ! -f "$STATE/mime" ]; then
    echo "Nothing is copied" >&2
    exit 1
  fi
  cat "$STATE/mime"
  exit 0
fi
if [ ! -f "$STATE/data" ]; then
  echo "Nothing is copied" >&2
  exit 1
fi
cat "$STATE/data"
"#
            ),
        );
        write_script(
            "wl-copy",
            &format!(
                r#"#!/bin/sh
STATE="{state_str}"
if [ "$1" = "--clear" ]; then
  rm -f "$STATE/data" "$STATE/mime"
  exit 0
fi
MIME="text/plain;charset=utf-8"
SENSITIVE=0
while [ $# -gt 0 ]; do
  case "$1" in
    --sensitive) SENSITIVE=1 ;;
    --type) MIME="$2"; shift ;;
  esac
  shift
done
if [ "$SENSITIVE" = "1" ] && [ -f "$STATE/reject_sensitive" ]; then
  exit 1
fi
if [ -f "$STATE/fail_recovery_copy" ]; then
  if [ -f "$STATE/allow_first_copy" ]; then
    rm -f "$STATE/allow_first_copy"
  else
    exit 1
  fi
fi
echo "$SENSITIVE" > "$STATE/last_sensitive"
cat > "$STATE/data"
printf '%s\n' "$MIME" > "$STATE/mime"
if [ -f "$STATE/switch_focus_on_copy" ]; then
  printf '{{"address":"0xBBB","class":"Slack"}}\n' > "$STATE/window_json"
  rm -f "$STATE/switch_focus_on_copy"
fi
"#
            ),
        );
        write_script(
            "xclip",
            &format!(
                r#"#!/bin/sh
STATE="{state_str}"
OUT=0
LOOPS=0
while [ $# -gt 0 ]; do
  case "$1" in
    -o) OUT=1 ;;
    -loops) LOOPS="$2"; shift ;;
  esac
  shift
done
if [ "$OUT" = "1" ]; then
  if [ ! -f "$STATE/data" ]; then
    echo "target STRING not available" >&2
    exit 1
  fi
  cat "$STATE/data"
  exit 0
fi
cat > "$STATE/data"
if [ "$LOOPS" = "1" ]; then
  while [ ! -f "$STATE/paste_consumed" ]; do
    sleep 0.02
  done
  rm -f "$STATE/data" "$STATE/paste_consumed"
  if [ -f "$STATE/paste_once_exit_error" ]; then
    exit 2
  fi
fi
"#
            ),
        );
        write_script(
            "ydotool",
            &format!(
                r#"#!/bin/sh
STATE="{state_str}"
echo "ydotool" >> "$STATE/paste_calls"
if [ -f "$STATE/switch_focus_on_ydotool_fail" ]; then
  printf '{{"address":"0xCCC","class":"Slack"}}\n' > "$STATE/window_json"
  rm -f "$STATE/switch_focus_on_ydotool_fail"
  exit 1
fi
if [ -f "$STATE/fail_paste" ]; then
  exit 1
fi
if [ -f "$STATE/slow_reader_700ms" ]; then
  (
    # Simulate a clipboard manager reading at 150ms and a slow destination at 700ms.
    sleep 0.15
    cat "$STATE/data" >/dev/null 2>&1
    sleep 0.55
    cat "$STATE/data" > "$STATE/slow_received"
  ) >/dev/null 2>&1 &
  exit 0
fi
if [ -f "$STATE/user_copy_during_paste" ]; then
  printf 'user-new-copy' > "$STATE/data"
  printf 'text/plain;charset=utf-8\n' > "$STATE/mime"
  exit 0
fi
exit 0
"#
            ),
        );
        write_script(
            "wtype",
            &format!(
                r#"#!/bin/sh
STATE="{state_str}"
echo "wtype" >> "$STATE/paste_calls"
[ ! -f "$STATE/fail_paste" ]
"#
            ),
        );

        let orig_path = std::env::var_os("PATH");
        let orig_wayland = std::env::var_os("WAYLAND_DISPLAY");
        let orig_hypr = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE");
        let new_path = format!(
            "{}:{}",
            bin_dir.display(),
            orig_path
                .as_deref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        std::env::set_var("PATH", &new_path);
        std::env::set_var("WAYLAND_DISPLAY", "wayland-test");
        std::env::set_var("HYPRLAND_INSTANCE_SIGNATURE", "test-sig");

        let win_a_json = r#"{"address":"0xAAA","class":"Notes"}"#;
        fs::write(state_dir.join("window_json"), win_a_json).expect("write win_a");
        let win_a = parse_hyprctl_active_window(win_a_json);

        // 1. Empty clipboard must be cleared after paste and use `--sensitive` on Wayland.
        inject_text_with_timeouts("secret dictation", Some(&win_a), true, 500, 80)
            .expect("empty clipboard paste");
        assert!(!state_dir.join("data").exists());
        assert_eq!(
            fs::read_to_string(state_dir.join("last_sensitive"))
                .expect("sensitive flag")
                .trim(),
            "1"
        );

        // 1b. Older wl-clipboard rejecting `--sensitive` falls back cleanly to plain `wl-copy`.
        fs::write(state_dir.join("reject_sensitive"), b"1").expect("reject sensitive");
        inject_text_with_timeouts("compat dictation", Some(&win_a), true, 500, 80)
            .expect("compat fallback paste");
        assert_eq!(
            fs::read_to_string(state_dir.join("last_sensitive"))
                .expect("fallback flag")
                .trim(),
            "0"
        );
        let _ = fs::remove_file(state_dir.join("reject_sensitive"));

        // 2. Binary PNG clipboard must be restored with its MIME type.
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-image-bytes";
        fs::write(state_dir.join("data"), png_bytes).expect("write png");
        fs::write(state_dir.join("mime"), "image/png\n").expect("write mime");
        inject_text_with_timeouts("hello world", Some(&win_a), true, 500, 80)
            .expect("binary clipboard paste");
        assert_eq!(
            fs::read(state_dir.join("data")).expect("png data"),
            png_bytes
        );
        assert_eq!(
            fs::read_to_string(state_dir.join("mime"))
                .expect("png mime")
                .trim(),
            "image/png"
        );

        // 3. Slow destination reading at 700 ms (after a 150 ms clipboard manager read)
        //    must receive transcript, not old clipboard.
        let _ = fs::remove_file(state_dir.join("slow_received"));
        fs::write(state_dir.join("data"), b"previous clipboard").expect("prev");
        fs::write(state_dir.join("mime"), "text/plain;charset=utf-8\n").expect("mime");
        fs::write(state_dir.join("slow_reader_700ms"), b"1").expect("slow flag");
        inject_text("slow target transcript", Some(&win_a), true).expect("slow paste");
        assert_eq!(
            fs::read_to_string(state_dir.join("slow_received")).expect("slow received"),
            "slow target transcript"
        );
        assert_eq!(
            fs::read_to_string(state_dir.join("data")).expect("restored after slow read"),
            "previous clipboard"
        );
        let _ = fs::remove_file(state_dir.join("slow_reader_700ms"));

        // 4. User copy during paste wait must not be overwritten by old clipboard.
        fs::write(state_dir.join("data"), b"old clipboard").expect("old clip");
        fs::write(state_dir.join("mime"), "text/plain;charset=utf-8\n").expect("mime");
        fs::write(state_dir.join("user_copy_during_paste"), b"1").expect("flag");
        inject_text_with_timeouts("dictated text", Some(&win_a), true, 500, 80)
            .expect("user copy paste");
        assert_eq!(
            fs::read_to_string(state_dir.join("data")).expect("kept user copy"),
            "user-new-copy"
        );
        let _ = fs::remove_file(state_dir.join("user_copy_during_paste"));

        // 5. Failed paste must NOT restore old clipboard over the transcript.
        fs::write(state_dir.join("data"), b"previous text").expect("prev text");
        fs::write(state_dir.join("mime"), "text/plain;charset=utf-8\n").expect("mime");
        fs::write(state_dir.join("fail_paste"), b"1").expect("fail flag");
        let err = inject_text("recoverable transcript", Some(&win_a), true)
            .expect_err("failed paste must return error");
        assert!(err.contains("transcript copied to clipboard"));
        assert_eq!(
            fs::read_to_string(state_dir.join("data")).expect("transcript preserved"),
            "recoverable transcript"
        );

        // 5b. Failed paste + failed recovery copy must NOT claim transcript was copied.
        fs::write(state_dir.join("fail_recovery_copy"), b"1").expect("fail recovery");
        fs::write(state_dir.join("allow_first_copy"), b"1").expect("allow first");
        let err = inject_text("lost transcript", Some(&win_a), true)
            .expect_err("failed paste + recovery must return error");
        assert!(
            !err.contains("transcript copied to clipboard"),
            "unexpected false copy claim: {err}"
        );
        assert!(err.contains("also failed copying transcript to clipboard"));
        let _ = fs::remove_file(state_dir.join("fail_recovery_copy"));
        let _ = fs::remove_file(state_dir.join("allow_first_copy"));
        let _ = fs::remove_file(state_dir.join("fail_paste"));

        // 6. Focus change during clipboard write must block paste completely.
        let _ = fs::remove_file(state_dir.join("paste_calls"));
        fs::write(state_dir.join("window_json"), win_a_json).expect("reset win_a");
        fs::write(state_dir.join("switch_focus_on_copy"), b"1").expect("switch flag");
        let err = inject_text("private message", Some(&win_a), true)
            .expect_err("late focus change must abort paste");
        assert!(err.contains("active window changed"));
        assert!(err.contains("transcript copied to clipboard"));
        assert!(!state_dir.join("paste_calls").exists());
        assert_eq!(
            fs::read_to_string(state_dir.join("data")).expect("transcript kept on clipboard"),
            "private message"
        );

        // 6b. Late focus change + failed recovery copy must report clipboard failure accurately.
        let _ = fs::remove_file(state_dir.join("paste_calls"));
        fs::write(state_dir.join("window_json"), win_a_json).expect("reset win_a");
        fs::write(state_dir.join("switch_focus_on_copy"), b"1").expect("switch flag");
        fs::write(state_dir.join("fail_recovery_copy"), b"1").expect("fail recovery");
        fs::write(state_dir.join("allow_first_copy"), b"1").expect("allow first");
        let err = inject_text("private message 2", Some(&win_a), true)
            .expect_err("late focus change + failed recovery must error");
        assert!(err.contains("active window changed"));
        assert!(
            !err.contains("transcript copied to clipboard"),
            "unexpected false copy claim: {err}"
        );
        assert!(err.contains("also failed copying transcript to clipboard"));
        let _ = fs::remove_file(state_dir.join("fail_recovery_copy"));
        let _ = fs::remove_file(state_dir.join("allow_first_copy"));

        // 7. Focus change between failed ydotool and fallback wtype must abort wtype.
        let _ = fs::remove_file(state_dir.join("paste_calls"));
        fs::write(state_dir.join("window_json"), win_a_json).expect("reset win_a");
        fs::write(state_dir.join("switch_focus_on_ydotool_fail"), b"1").expect("switch fallback");
        let err = inject_text("fallback guard", Some(&win_a), true)
            .expect_err("focus change before fallback paste must abort");
        assert!(err.contains("active window changed"));
        assert_eq!(
            fs::read_to_string(state_dir.join("paste_calls"))
                .expect("only ydotool attempted")
                .trim(),
            "ydotool"
        );

        // 8. Failed clipboard snapshot must NOT be treated as empty (must not clear).
        fs::write(state_dir.join("window_json"), win_a_json).expect("reset win_a");
        fs::write(state_dir.join("fail_snapshot"), b"1").expect("fail snapshot");
        assert!(matches!(
            snapshot_clipboard(true),
            ClipboardSnapshot::Unreadable(_)
        ));
        let _ = fs::remove_file(state_dir.join("fail_snapshot"));

        // 8b & 8c. X11 `xclip -loops 1`: unconfirmed timeout and unexpected non-zero helper exit
        //          must NOT restore old clipboard over the transcript.
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("HYPRLAND_INSTANCE_SIGNATURE");
        write_script(
            "xdotool",
            &format!(
                r#"#!/bin/sh
STATE="{state_str}"
if [ "$1" = "getactivewindow" ]; then
  echo "999999"
  exit 0
fi
if [ "$1" = "key" ] && [ -f "$STATE/x11_consume" ]; then
  touch "$STATE/paste_consumed"
fi
exit 0
"#
            ),
        );
        let x11_win = ActiveWindow::from_parts(Some("Notes".into()), Some("x11:999999".into()));
        let _ = fs::remove_file(state_dir.join("paste_consumed"));
        let _ = fs::remove_file(state_dir.join("x11_consume"));
        fs::write(state_dir.join("data"), b"previous secret").expect("prev secret");
        let err =
            inject_text_with_timeouts("unconfirmed transcript", Some(&x11_win), true, 120, 80)
                .expect_err("X11 timeout must return error");
        assert!(err.contains("paste delivery was not confirmed"));
        assert!(err.contains("transcript copied to clipboard"));
        assert_eq!(
            fs::read_to_string(state_dir.join("data")).expect("transcript kept after timeout"),
            "unconfirmed transcript"
        );

        let _ = fs::remove_file(state_dir.join("paste_consumed"));
        fs::write(state_dir.join("data"), b"previous secret 2").expect("prev secret 2");
        fs::write(state_dir.join("x11_consume"), b"1").expect("x11 consume");
        fs::write(state_dir.join("paste_once_exit_error"), b"1").expect("exit error flag");
        let err = inject_text("helper crash transcript", Some(&x11_win), true)
            .expect_err("non-zero helper exit must return error");
        assert!(err.contains("exited unexpectedly"));
        assert!(err.contains("transcript copied to clipboard"));
        assert_eq!(
            fs::read_to_string(state_dir.join("data")).expect("transcript kept after helper crash"),
            "helper crash transcript"
        );
        let _ = fs::remove_file(state_dir.join("x11_consume"));
        let _ = fs::remove_file(state_dir.join("paste_once_exit_error"));
        std::env::set_var("WAYLAND_DISPLAY", "wayland-test");

        // 9. KDE window query uses single getactivewindow + explicit window-ID classname lookup,
        //    and pre-paste recheck uses only a single getactivewindow command.
        std::env::remove_var("HYPRLAND_INSTANCE_SIGNATURE");
        write_script(
            "kdotool",
            &format!(
                r#"#!/bin/sh
STATE="{state_str}"
echo "$*" >> "$STATE/kdotool_calls"
if [ "$1" = "getactivewindow" ] && [ "$#" -eq 1 ]; then
  echo "kde-win-1"
  exit 0
fi
if [ "$1" = "getwindowclassname" ] && [ "$2" = "kde-win-1" ]; then
  echo "org.kde.kate"
  exit 0
fi
exit 1
"#
            ),
        );
        let kde_win = active_window();
        assert_eq!(kde_win.window_id.as_deref(), Some("kde:kde-win-1"));
        assert_eq!(kde_win.app_name.as_deref(), Some("org.kde.kate"));
        let _ = fs::remove_file(state_dir.join("kdotool_calls"));
        assert_eq!(active_window_id_only().as_deref(), Some("kde:kde-win-1"));
        assert_eq!(
            fs::read_to_string(state_dir.join("kdotool_calls"))
                .expect("kdotool log")
                .trim(),
            "getactivewindow"
        );
        let _ = fs::remove_file(bin_dir.join("kdotool"));

        // 10. Wayland must NOT fall back to X11 xdotool when compositor tools fail.
        let wayland_unknown = active_window();
        assert_eq!(wayland_unknown.window_id, None);

        match orig_path {
            Some(p) => std::env::set_var("PATH", p),
            None => std::env::remove_var("PATH"),
        }
        match orig_wayland {
            Some(w) => std::env::set_var("WAYLAND_DISPLAY", w),
            None => std::env::remove_var("WAYLAND_DISPLAY"),
        }
        match orig_hypr {
            Some(h) => std::env::set_var("HYPRLAND_INSTANCE_SIGNATURE", h),
            None => std::env::remove_var("HYPRLAND_INSTANCE_SIGNATURE"),
        }
        let _ = fs::remove_dir_all(&root);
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
