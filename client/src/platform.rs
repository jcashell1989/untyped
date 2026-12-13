use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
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
const CLIPBOARD_RESTORE_DELAY_MS: u64 = 500;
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
    Ok((listener, lock))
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

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ActiveWindow {
    pub app_name: Option<String>,
    pub window_id: Option<String>,
}

#[cfg(any(target_os = "macos", test))]
fn format_macos_window_id(pid: i64, window_number: i64) -> Option<String> {
    if pid > 0 && window_number > 0 {
        Some(format!("macos:{pid}:{window_number}"))
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
pub fn active_window() -> ActiveWindow {
    macos_native::frontmost_window()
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
        return ActiveWindow {
            app_name: None,
            window_id: Some("hypr:none".to_string()),
        };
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
    ActiveWindow {
        app_name,
        window_id,
    }
}

#[cfg(any(target_os = "linux", test))]
#[allow(dead_code)]
fn parse_hyprctl_active_window_class(stdout: &str) -> Option<String> {
    parse_hyprctl_active_window(stdout).app_name
}

#[cfg(target_os = "linux")]
pub fn active_window() -> ActiveWindow {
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

    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();

    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        if let Some(json) = try_cmd("hyprctl", &["activewindow", "-j"]) {
            let parsed = parse_hyprctl_active_window(&json);
            if parsed.window_id.is_some() || parsed.app_name.is_some() {
                return parsed;
            }
        }
    }

    if let Some(id) = try_cmd("kdotool", &["getactivewindow"]) {
        let app_name = try_cmd("kdotool", &["getactivewindow", "getwindowclassname"]);
        return ActiveWindow {
            app_name,
            window_id: Some(format!("kde:{id}")),
        };
    }

    // Never trust XWayland `xdotool` window IDs under Wayland: they cannot confirm
    // which native Wayland window currently has input focus.
    if !is_wayland {
        if let Some(id) = try_cmd("xdotool", &["getactivewindow"]) {
            let app_name = try_cmd("xdotool", &["getactivewindow", "getwindowclassname"]);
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

fn verify_paste_destination(started: &ActiveWindow, current: &ActiveWindow) -> Result<(), String> {
    let Some(start_id) = started.window_id.as_deref() else {
        return Err(
            "could not confirm destination window before pasting; transcript copied to clipboard instead"
                .to_string(),
        );
    };
    if start_id == "hypr:none" {
        return Err(
            "no active window was focused when dictation started; transcript copied to clipboard instead"
                .to_string(),
        );
    }
    match current.window_id.as_deref() {
        Some(curr_id) if curr_id == start_id => Ok(()),
        Some(_) => Err(
            "active window changed during dictation; transcript copied to clipboard instead of pasting"
                .to_string(),
        ),
        None => Err(
            "could not confirm active window before pasting; transcript copied to clipboard instead of pasting"
                .to_string(),
        ),
    }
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
    write_stdin_command("pbcopy", &[], text.as_bytes())
}

#[cfg(target_os = "linux")]
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    if is_wayland {
        write_stdin_command("wl-copy", &[], text.as_bytes())
    } else {
        write_stdin_command("xclip", &["-i", "-selection", "clipboard"], text.as_bytes())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn copy_to_clipboard(_text: &str) -> Result<(), String> {
    Err("clipboard access is only supported on macOS and Linux".to_string())
}

#[cfg(target_os = "macos")]
fn snapshot_clipboard() -> ClipboardSnapshot {
    match Command::new("pbpaste").output() {
        Ok(o) if o.status.success() => {
            if o.stdout.is_empty() {
                ClipboardSnapshot::Empty
            } else {
                ClipboardSnapshot::Content {
                    mime_type: None,
                    bytes: o.stdout,
                }
            }
        }
        Ok(o) => ClipboardSnapshot::Unreadable(format!("pbpaste exited with {}", o.status)),
        Err(err) => ClipboardSnapshot::Unreadable(format!("failed launching pbpaste: {err}")),
    }
}

#[cfg(target_os = "macos")]
fn read_current_clipboard_text() -> Option<Vec<u8>> {
    Command::new("pbpaste")
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| out.stdout)
}

#[cfg(target_os = "macos")]
fn restore_clipboard_snapshot(snapshot: &ClipboardSnapshot) -> Result<(), String> {
    match snapshot {
        ClipboardSnapshot::Empty => write_stdin_command("pbcopy", &[], &[]),
        ClipboardSnapshot::Content { bytes, .. } => write_stdin_command("pbcopy", &[], bytes),
        ClipboardSnapshot::Unreadable(reason) => Err(format!(
            "previous clipboard could not be captured before paste ({reason})"
        )),
    }
}

#[cfg(target_os = "macos")]
pub fn inject_text(
    text: &str,
    expected_window: Option<&ActiveWindow>,
    restore_clipboard: bool,
) -> Result<(), String> {
    let previous = if restore_clipboard {
        Some(snapshot_clipboard())
    } else {
        None
    };

    copy_to_clipboard(text)?;
    thread::sleep(Duration::from_millis(20));

    if let Some(started) = expected_window {
        let current = active_window();
        verify_paste_destination(started, &current)?;
    }

    if let Err(err) = macos_native::send_cmd_v() {
        return Err(format!(
            "copied transcript to clipboard, but macOS Cmd+V paste failed: {err}"
        ));
    }

    if let Some(prev) = previous {
        thread::sleep(Duration::from_millis(CLIPBOARD_RESTORE_DELAY_MS));
        if read_current_clipboard_text().as_deref() == Some(text.as_bytes()) {
            if let Err(err) = restore_clipboard_snapshot(&prev) {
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
pub fn inject_text(
    text: &str,
    expected_window: Option<&ActiveWindow>,
    restore_clipboard: bool,
) -> Result<(), String> {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let previous = if restore_clipboard {
        Some(snapshot_clipboard(is_wayland))
    } else {
        None
    };

    copy_to_clipboard(text)?;
    thread::sleep(Duration::from_millis(20));

    // Re-verify destination focus immediately before triggering the paste shortcut.
    if let Some(started) = expected_window {
        let current = active_window();
        verify_paste_destination(started, &current)?;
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
                let current = active_window();
                verify_paste_destination(started, &current)?;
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
        // Leave dictated text on the clipboard so the user can paste manually without re-recording.
        return Err(
            "copied transcript to clipboard, but paste tool (ydotool/wtype/xdotool) failed"
                .to_string(),
        );
    }

    if let Some(prev) = previous {
        thread::sleep(Duration::from_millis(CLIPBOARD_RESTORE_DELAY_MS));
        // Respect newer user clipboard edits made while waiting for the paste to settle.
        if read_current_clipboard_text(is_wayland).as_deref() == Some(text.as_bytes()) {
            if let Err(err) = restore_clipboard_snapshot(is_wayland, &prev) {
                eprintln!("warning: failed restoring previous clipboard: {err}");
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
        play_cue(sound_cues, true);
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
        play_cue(cfg.sound_cues, false);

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

        let current_window = active_window();
        if let Err(reason) = verify_paste_destination(&started_window, &current_window) {
            if let Err(clip_err) = copy_to_clipboard(&text) {
                return Err(format!(
                    "{reason} (also failed copying to clipboard: {clip_err})"
                ));
            }
            return Err(reason);
        }

        inject_text(&text, Some(&started_window), cfg.restore_clipboard)?;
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
    let trimmed = reply.trim_end_matches(['\r', '\n']);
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
    use std::ffi::{c_char, c_void, CStr};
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
    const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1;
    const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 16;
    const K_CG_NULL_WINDOW_ID: u32 = 0;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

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
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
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

    unsafe fn dict_i64(dict: *const c_void, key: *const c_void) -> Option<i64> {
        let val = CFDictionaryGetValue(dict, key);
        if val.is_null() {
            return None;
        }
        let mut out: i64 = 0;
        if CFNumberGetValue(
            val,
            K_CF_NUMBER_SINT64_TYPE,
            (&mut out as *mut i64).cast::<c_void>(),
        ) {
            Some(out)
        } else {
            None
        }
    }

    unsafe fn dict_string(dict: *const c_void, key: *const c_void) -> Option<String> {
        let val = CFDictionaryGetValue(dict, key);
        if val.is_null() {
            return None;
        }
        let mut buf = [0 as c_char; 512];
        if CFStringGetCString(
            val,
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

    /// Return the frontmost normal (layer 0) macOS window with its unique CGWindowNumber.
    pub fn frontmost_window() -> ActiveWindow {
        unsafe {
            let list = CGWindowListCopyWindowInfo(
                K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
                K_CG_NULL_WINDOW_ID,
            );
            if list.is_null() {
                return ActiveWindow::default();
            }

            let k_layer = CFStringCreateWithCString(
                ptr::null(),
                b"kCGWindowLayer\0".as_ptr().cast::<c_char>(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let k_number = CFStringCreateWithCString(
                ptr::null(),
                b"kCGWindowNumber\0".as_ptr().cast::<c_char>(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let k_pid = CFStringCreateWithCString(
                ptr::null(),
                b"kCGWindowOwnerPID\0".as_ptr().cast::<c_char>(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let k_owner = CFStringCreateWithCString(
                ptr::null(),
                b"kCGWindowOwnerName\0".as_ptr().cast::<c_char>(),
                K_CF_STRING_ENCODING_UTF8,
            );

            let mut result = ActiveWindow::default();
            if !k_layer.is_null() && !k_number.is_null() && !k_pid.is_null() && !k_owner.is_null() {
                let self_pid = i64::from(std::process::id());
                let count = CFArrayGetCount(list);
                for idx in 0..count {
                    let dict = CFArrayGetValueAtIndex(list, idx);
                    if dict.is_null() {
                        continue;
                    }
                    let layer = dict_i64(dict, k_layer).unwrap_or(-1);
                    if layer != 0 {
                        continue;
                    }
                    let pid = dict_i64(dict, k_pid).unwrap_or(0);
                    let win_num = dict_i64(dict, k_number).unwrap_or(0);
                    if pid <= 0 || pid == self_pid || win_num <= 0 {
                        continue;
                    }
                    let app_name = dict_string(dict, k_owner);
                    result = ActiveWindow {
                        app_name,
                        window_id: format_macos_window_id(pid, win_num),
                    };
                    break;
                }
            }

            if !k_layer.is_null() {
                CFRelease(k_layer as *mut c_void);
            }
            if !k_number.is_null() {
                CFRelease(k_number as *mut c_void);
            }
            if !k_pid.is_null() {
                CFRelease(k_pid as *mut c_void);
            }
            if !k_owner.is_null() {
                CFRelease(k_owner as *mut c_void);
            }
            CFRelease(list as *mut c_void);
            result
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
            format_macos_window_id(4242, 9001).as_deref(),
            Some("macos:4242:9001")
        );
        assert_ne!(
            format_macos_window_id(4242, 9001),
            format_macos_window_id(4242, 9002)
        );
        assert_eq!(format_macos_window_id(0, 9001), None);
        assert_eq!(format_macos_window_id(4242, 0), None);
    }

    #[test]
    fn picks_wayland_mime_type_preserving_non_text_clipboards() {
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
if [ "$1" = "--type" ]; then
  MIME="$2"
fi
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
if [ -f "$STATE/user_copy_during_paste" ]; then
  printf 'user-new-copy' > "$STATE/data"
  printf 'text/plain;charset=utf-8\n' > "$STATE/mime"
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

        // 1. Empty clipboard must be cleared after paste (no lingering dictated text).
        inject_text("secret dictation", Some(&win_a), true).expect("empty clipboard paste");
        assert!(!state_dir.join("data").exists());

        // 2. Binary PNG clipboard must be restored with its MIME type.
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-image-bytes";
        fs::write(state_dir.join("data"), png_bytes).expect("write png");
        fs::write(state_dir.join("mime"), "image/png\n").expect("write mime");
        inject_text("hello world", Some(&win_a), true).expect("binary clipboard paste");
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

        // 3. User copy during paste wait must not be overwritten by old clipboard.
        fs::write(state_dir.join("data"), b"old clipboard").expect("old clip");
        fs::write(state_dir.join("mime"), "text/plain;charset=utf-8\n").expect("mime");
        fs::write(state_dir.join("user_copy_during_paste"), b"1").expect("flag");
        inject_text("dictated text", Some(&win_a), true).expect("user copy paste");
        assert_eq!(
            fs::read_to_string(state_dir.join("data")).expect("kept user copy"),
            "user-new-copy"
        );
        let _ = fs::remove_file(state_dir.join("user_copy_during_paste"));

        // 4. Failed paste must NOT restore old clipboard over the transcript.
        fs::write(state_dir.join("data"), b"previous text").expect("prev text");
        fs::write(state_dir.join("mime"), "text/plain;charset=utf-8\n").expect("mime");
        fs::write(state_dir.join("fail_paste"), b"1").expect("fail flag");
        let err = inject_text("recoverable transcript", Some(&win_a), true)
            .expect_err("failed paste must return error");
        assert!(err.contains("copied transcript to clipboard"));
        assert_eq!(
            fs::read_to_string(state_dir.join("data")).expect("transcript preserved"),
            "recoverable transcript"
        );
        let _ = fs::remove_file(state_dir.join("fail_paste"));

        // 5. Focus change during clipboard write must block paste completely.
        let _ = fs::remove_file(state_dir.join("paste_calls"));
        fs::write(state_dir.join("window_json"), win_a_json).expect("reset win_a");
        fs::write(state_dir.join("switch_focus_on_copy"), b"1").expect("switch flag");
        let err = inject_text("private message", Some(&win_a), true)
            .expect_err("late focus change must abort paste");
        assert!(err.contains("active window changed"));
        assert!(!state_dir.join("paste_calls").exists());
        assert_eq!(
            fs::read_to_string(state_dir.join("data")).expect("transcript kept on clipboard"),
            "private message"
        );

        // 6. Focus change between failed ydotool and fallback wtype must abort wtype.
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

        // 7. Failed clipboard snapshot must NOT be treated as empty (must not clear).
        fs::write(state_dir.join("window_json"), win_a_json).expect("reset win_a");
        fs::write(state_dir.join("fail_snapshot"), b"1").expect("fail snapshot");
        assert!(matches!(
            snapshot_clipboard(true),
            ClipboardSnapshot::Unreadable(_)
        ));
        let _ = fs::remove_file(state_dir.join("fail_snapshot"));

        // 8. Wayland must NOT fall back to X11 xdotool when compositor tools fail.
        std::env::remove_var("HYPRLAND_INSTANCE_SIGNATURE");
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
