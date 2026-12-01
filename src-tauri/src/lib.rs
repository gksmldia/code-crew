pub mod codex_monitor;
pub mod events;
pub mod hook_install;
pub mod project_key;
pub mod server;
pub mod storage;
pub mod transcript;

use server::{AppState, PermissionDecision};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{Emitter, LogicalPosition, LogicalSize, Manager, WindowEvent};
use tokio::sync::{mpsc, Mutex};

#[cfg(target_os = "windows")]
const HOOK_BINARY_NAME: &str = "code-crew-hook.exe";
#[cfg(not(target_os = "windows"))]
const HOOK_BINARY_NAME: &str = "code-crew-hook";

fn normalize_hook_path(s: String) -> String {
    // Tauri returns Windows resource paths in verbatim form (`\\?\C:\…`).
    // Hook registration uses Claude Code's exec form, so the executable path
    // is passed as one value without shell parsing. Strip the verbatim prefix
    // and keep a stable forward-slash form that Windows accepts directly.
    #[cfg(target_os = "windows")]
    {
        let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
        stripped.replace('\\', "/")
    }
    #[cfg(not(target_os = "windows"))]
    {
        s
    }
}

#[cfg(target_os = "macos")]
const CODEX_BUNDLE_ID: &str = "com.openai.codex";

#[cfg(any(target_os = "macos", test))]
fn codex_thread_url(session_id: &str) -> Result<String, String> {
    let is_uuid = session_id.len() == 36
        && session_id.bytes().enumerate().all(|(idx, byte)| match idx {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        });
    if !is_uuid {
        return Err("invalid Codex session id".into());
    }
    // session_id is restricted to canonical UUID characters, so it is safe to
    // interpolate without accepting a different URL path or query.
    Ok(format!("codex://threads/{session_id}"))
}

pub struct AppCtx {
    pub state: AppState,
    pub permission_decisions: Arc<Mutex<HashMap<String, PermissionDecision>>>,
}

fn append_hook_runtime_diagnostics(out: &mut String, exe: &std::path::Path) -> bool {
    use std::fmt::Write;
    use std::io::Write as IoWrite;

    let mut ok = true;
    let _ = writeln!(out);
    let _ = writeln!(out, "runtime diagnostics:");

    let port = std::fs::read_to_string(storage::port_file_path())
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(19876);
    let health_url = format!("http://127.0.0.1:{}/health", port);
    let _ = writeln!(out, "health url: {}", health_url);
    match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_millis(800))
        .build()
        .and_then(|client| client.get(&health_url).send())
    {
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            let passed = status.is_success() && body.trim() == "ok";
            ok &= passed;
            let _ = writeln!(
                out,
                "health: {} status={} body={:?}",
                if passed { "ok" } else { "FAILED" },
                status,
                body.trim()
            );
        }
        Err(e) => {
            ok = false;
            let _ = writeln!(out, "health: FAILED — {}", e);
        }
    }

    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| String::new());
    let payload = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": format!("code-crew-hook-test-{}", chrono::Utc::now().timestamp_millis()),
        "cwd": cwd,
    })
    .to_string();

    let _ = writeln!(out, "direct hook command: {:?} event", exe);
    let _ = writeln!(out, "direct hook payload: {}", payload);
    let mut child = match std::process::Command::new(exe)
        .arg("event")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            let _ = writeln!(out, "direct hook: FAILED to spawn — {}", e);
            return false;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.as_bytes());
    }
    match child.wait_with_output() {
        Ok(output) => {
            let passed = output.status.success();
            ok &= passed;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let _ = writeln!(
                out,
                "direct hook: {} status={}",
                if passed { "ok" } else { "FAILED" },
                output.status
            );
            if !stdout.trim().is_empty() {
                let _ = writeln!(out, "direct hook stdout: {}", stdout.trim());
            }
            if !stderr.trim().is_empty() {
                let _ = writeln!(out, "direct hook stderr: {}", stderr.trim());
            }
        }
        Err(e) => {
            ok = false;
            let _ = writeln!(out, "direct hook: FAILED to wait — {}", e);
        }
    }

    ok
}

fn install_hooks_report(
    app: &tauri::AppHandle,
    run_runtime_diagnostics: bool,
) -> Result<String, String> {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "binary name: {}", HOOK_BINARY_NAME);
    // macOS: the hook ships next to the main exe as a Cargo [[bin]] output
    // (Contents/MacOS/), where the bundler preserves the exec bit. Earlier we
    // resolved via BaseDirectory::Resource, which silently dropped the +x and
    // every hook call EACCES'd. Windows still uses Resource because the NSIS
    // bundler doesn't place secondary [[bin]] outputs next to the main exe,
    // and Windows has no unix exec bit to lose.
    let resolved: Result<std::path::PathBuf, String>;
    #[cfg(target_os = "macos")]
    {
        let _ = app;
        resolved = std::env::current_exe()
            .map_err(|e| format!("current_exe failed: {}", e))
            .and_then(|p| {
                p.parent()
                    .map(|d| d.join(HOOK_BINARY_NAME))
                    .ok_or_else(|| "current_exe has no parent".to_string())
            });
    }
    #[cfg(not(target_os = "macos"))]
    {
        resolved = app
            .path()
            .resolve(HOOK_BINARY_NAME, tauri::path::BaseDirectory::Resource)
            .map_err(|e| e.to_string());
    }
    let exe = match resolved {
        Ok(p) => {
            let _ = writeln!(out, "resolve: ok\nresolved: {}", p.display());
            p
        }
        Err(e) => {
            let _ = writeln!(out, "resolve: FAILED — {}", e);
            return Err(out);
        }
    };
    let metadata = match std::fs::metadata(&exe) {
        Ok(meta) => {
            let _ = writeln!(out, "exists: true");
            let _ = writeln!(out, "size: {} bytes", meta.len());
            meta
        }
        Err(e) => {
            let _ = writeln!(out, "exists: false");
            let _ = writeln!(out, "binary validation: FAILED — {}", e);
            return Err(out);
        }
    };
    if !metadata.is_file() || metadata.len() == 0 {
        let _ = writeln!(
            out,
            "binary validation: FAILED — hook binary is not a non-empty file"
        );
        return Err(out);
    }
    let _ = writeln!(out, "binary validation: ok");
    let path_str = normalize_hook_path(exe.to_string_lossy().into_owned());
    let _ = writeln!(out, "normalized: {}", path_str);
    let _ = writeln!(out, "settings: {:?}", hook_install::settings_path());
    let install_ok = match hook_install::install(&path_str) {
        Ok(()) => {
            let _ = writeln!(out, "install: ok");
            true
        }
        Err(e) => {
            let _ = writeln!(out, "install: FAILED — {}", e);
            false
        }
    };
    let diagnostics_ok =
        !run_runtime_diagnostics || append_hook_runtime_diagnostics(&mut out, &exe);
    if install_ok && diagnostics_ok {
        Ok(out)
    } else {
        Err(out)
    }
}

#[tauri::command]
async fn install_hooks(app: tauri::AppHandle) -> Result<String, String> {
    install_hooks_report(&app, true)
}

#[tauri::command]
async fn respond_permission(
    state: tauri::State<'_, AppCtx>,
    request_id: String,
    behavior: String,
    remember: bool,
    update_permissions: Option<serde_json::Value>,
) -> Result<(), String> {
    let decision = PermissionDecision { behavior, remember, update_permissions };
    if let Some(tx) = state.state.pending_permissions.lock().await.remove(&request_id) {
        if tx.send(decision).is_err() {
            tracing::debug!("permission decision for {} arrived after receiver dropped (likely timed out)", request_id);
        }
    }
    Ok(())
}

#[tauri::command]
async fn load_project_history(project_key: String) -> Result<Option<storage::ProjectFile>, String> {
    Ok(storage::load(&project_key))
}

#[tauri::command]
async fn append_project_message(
    project_key: String,
    display_name: String,
    msg: storage::StoredMessage,
) -> Result<(), String> {
    storage::append_message(&project_key, &display_name, msg).map_err(|e| e.to_string())
}

#[tauri::command]
fn derive_project_key(cwd: String) -> Result<String, String> {
    Ok(project_key::derive(std::path::Path::new(&cwd)))
}

#[tauri::command]
fn derive_display_name(cwd: String) -> Result<String, String> {
    Ok(project_key::display_name(std::path::Path::new(&cwd)))
}

/// Windows Win32 API FFI — used by focus_pid/focus_app to raise windows directly
/// from the Tauri process (which holds foreground permission after the click)
/// without spawning PowerShell. Spawning powershell.exe + Add-Type JIT takes
/// 1-3 s, long past the ~200 ms Windows foreground-lock window.
#[cfg(target_os = "windows")]
mod win_focus {
    #[link(name = "user32")]
    extern "system" {
        pub fn EnumWindows(
            lpEnumFunc: unsafe extern "system" fn(isize, isize) -> i32,
            lParam: isize,
        ) -> i32;
        pub fn GetWindowThreadProcessId(hWnd: isize, lpdwProcessId: *mut u32) -> u32;
        pub fn IsWindowVisible(hWnd: isize) -> i32;
        pub fn SetForegroundWindow(hWnd: isize) -> i32;
        pub fn ShowWindow(hWnd: isize, nCmdShow: i32) -> i32;
        pub fn GetForegroundWindow() -> isize;
        pub fn AttachThreadInput(idAttach: u32, idAttachTo: u32, fAttach: i32) -> i32;
        pub fn IsIconic(hWnd: isize) -> i32;
        pub fn GetWindowTextW(hWnd: isize, lpString: *mut u16, nMaxCount: i32) -> i32;
    }

    pub unsafe fn hwnd_title(hwnd: isize) -> String {
        let mut buf = [0u16; 512];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 { String::from_utf16_lossy(&buf[..len as usize]) } else { String::new() }
    }

    pub struct CollectData {
        pub pids: std::collections::HashSet<u32>,
        /// pid → windows in Z-order (topmost first), each with title.
        /// Collecting ALL windows per PID lets us pick the correct one by
        /// title when a process owns multiple windows (VS Code, IntelliJ).
        pub windows: std::collections::HashMap<u32, Vec<(isize, String)>>,
    }

    pub unsafe extern "system" fn collect_windows_proc(hwnd: isize, lparam: isize) -> i32 {
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let data = &mut *(lparam as *mut CollectData);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if data.pids.contains(&pid) {
            data.windows.entry(pid).or_default().push((hwnd, hwnd_title(hwnd)));
        }
        1
    }

    /// EnumWindows callback for focus_app: first visible window whose title
    /// (lowercased) contains the search pattern.
    pub struct AppSearch {
        pub pattern: String,
        pub hwnd: isize,
    }

    pub unsafe extern "system" fn find_app_proc(hwnd: isize, lparam: isize) -> i32 {
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let s = &mut *(lparam as *mut AppSearch);
        if s.hwnd != 0 {
            return 0;
        }
        if hwnd_title(hwnd).to_lowercase().contains(s.pattern.as_str()) {
            s.hwnd = hwnd;
            return 0;
        }
        1
    }
}

/// Debug-trace `focus_pid`/`focus_app` calls into a flat log so we can see,
/// in release builds, whether a double-click reached Rust and what the OS
/// returned. Best-effort — silent on I/O failure.
fn focus_log(msg: &str) {
    use std::io::Write;
    let path = if cfg!(target_os = "windows") {
        std::env::temp_dir().join("code-crew-focus.log")
    } else {
        std::path::PathBuf::from("/tmp/code-crew-focus.log")
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "[{}] {}", chrono::Local::now().format("%H:%M:%S%.3f"), msg);
    }
}

/// 체인의 각 PID에서 부모를 따라 올라가 조상 PID를 뒤에 덧붙인다.
/// Codex TUI처럼 GUI가 아닌 프로세스 하나만 아는 경우(`lsof`로 찾은 rollout
/// 보유 PID), 그 세션을 실제로 띄우고 있는 터미널·IDE의 GUI 프로세스까지
/// 도달해야 창을 포커스할 수 있다. macOS System Events는 GUI 프로세스만
/// 보이므로 조상까지 올라가지 않으면 항상 no-match가 난다.
/// 기존 순서를 유지한 채 뒤에만 추가하므로 hook이 준 Claude 체인은 그대로다.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn expand_pid_chain(pid_chain: &[u32]) -> Vec<u32> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let mut expanded: Vec<u32> = Vec::new();
    for &start in pid_chain {
        let mut cur = start;
        for _ in 0..16 {
            if !expanded.contains(&cur) {
                expanded.push(cur);
            }
            let parent = sys
                .process(Pid::from_u32(cur))
                .and_then(|p| p.parent())
                .map(|p| p.as_u32());
            match parent {
                // launchd(1)·고아(0)·자기 자신에 닿으면 멈춘다.
                Some(ppid) if ppid > 1 && ppid != cur => cur = ppid,
                _ => break,
            }
        }
    }
    expanded
}

/// 창 제목 매칭에 쓸 폴더명 후보를 좁은 것부터 반환한다.
/// VS Code·IntelliJ는 창 제목에 세션의 cwd가 아니라 **워크스페이스 루트**를
/// 넣는다. 모노레포 하위 폴더에서 띄운 세션은 마지막 폴더명만으로는 못 잡으므로
/// 상위 폴더까지 후보에 넣는다. 홈·루트 같은 일반적인 이름까지 내려가면
/// 엉뚱한 창을 잡을 수 있어 2단계로 제한한다.
#[cfg(any(target_os = "macos", test))]
fn cwd_folder_candidates(cwd: &str) -> Vec<String> {
    cwd.split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
        .rev()
        .take(2)
        .map(|segment| segment.to_string())
        .collect()
}

/// 세션이 시작된 창을 세션 ID로 기억해 두는 맵.
/// PID로는 같은 앱의 창을 구분할 수 없다 — IntelliJ 터미널은 창이 몇 개든
/// 전부 `idea` 프로세스의 직속 자식이라 체인이 한 PID로 수렴한다. cwd도
/// 두 세션이 같은 폴더면 똑같은 창을 가리킨다. 그래서 세션이 열린 순간의
/// 창 자체를 붙잡아 둔다. 앱을 재시작하면 비지만 그때는 카드도 함께
/// 사라지므로 동작이 어긋나지 않는다.
#[cfg(target_os = "macos")]
static SESSION_WINDOWS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, u32>>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
fn session_windows() -> &'static std::sync::Mutex<HashMap<String, u32>> {
    SESSION_WINDOWS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(target_os = "macos")]
fn remembered_window(session_id: &str) -> Option<u32> {
    session_windows().lock().ok()?.get(session_id).copied()
}

/// JXA(`osascript -l JavaScript`)를 돌린다. 이미 osascript를 쓰고 있으므로
/// 새 의존성 없이 CoreGraphics 창 목록(창 ID·z-order·bounds)에 닿을 수 있다.
#[cfg(target_os = "macos")]
fn run_jxa(script: &str) -> Result<String, String> {
    let out = std::process::Command::new("osascript")
        .args(["-l", "JavaScript", "-e", script])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("osascript failed: {}", out.status)
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// 주어진 GUI 프로세스의 최전면 창 CGWindowID.
/// onScreenOnly 목록은 z-order(앞→뒤)라 그 프로세스의 첫 일반 창(layer 0)이
/// 최전면 창이다. 창이 없는 프로세스(셸·헬퍼)면 None이 나오므로 호출부가
/// 조상 체인을 계속 올라갈 수 있다.
#[cfg(target_os = "macos")]
fn capture_frontmost_window_id(gui_pid: u32) -> Option<u32> {
    // 17 = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements
    let script = format!(
        r#"ObjC.import('CoreGraphics');
function main() {{
  var l = ObjC.deepUnwrap(ObjC.castRefToObject($.CGWindowListCopyWindowInfo(17, 0)));
  for (var i = 0; i < l.length; i++) {{
    var w = l[i], b = w.kCGWindowBounds;
    if (w.kCGWindowOwnerPID !== {pid} || w.kCGWindowLayer !== 0) continue;
    if (!b || b.Height < 120 || b.Width < 120) continue;
    return String(w.kCGWindowNumber);
  }}
  return "";
}}
main();"#,
        pid = gui_pid
    );
    run_jxa(&script).ok().and_then(|s| s.parse::<u32>().ok())
}

/// 기억해 둔 창을 직접 끌어올린다.
/// CGWindowID로 그 창의 현재 위치·크기를 찾고, 같은 위치·크기의 접근성 창을
/// AXRaise한다. 접근성 API에는 CGWindowID로 창을 찾는 공개 방법이 없어
/// bounds로 잇는다. 창을 닫았으면 "gone"이 돌아오고 호출부가 폴백한다.
#[cfg(target_os = "macos")]
fn raise_window_by_id(window_id: u32) -> Result<String, String> {
    // 16 = kCGWindowListExcludeDesktopElements. 다른 Space에 있는 창도 찾도록
    // onScreenOnly는 빼고 조회한다.
    let script = format!(
        r#"ObjC.import('CoreGraphics');
function main() {{
  var l = ObjC.deepUnwrap(ObjC.castRefToObject($.CGWindowListCopyWindowInfo(16, 0)));
  var t = null;
  for (var i = 0; i < l.length; i++) {{ if (l[i].kCGWindowNumber === {id}) {{ t = l[i]; break; }} }}
  if (!t) return "gone";
  var b = t.kCGWindowBounds;
  var procs = Application('System Events').processes.whose({{ unixId: t.kCGWindowOwnerPID }})();
  if (procs.length === 0) return "no-proc";
  var proc = procs[0], wins = proc.windows(), best = null;
  for (var j = 0; j < wins.length; j++) {{
    var p = wins[j].position(), s = wins[j].size();
    if (Math.abs(p[0] - b.X) <= 2 && Math.abs(p[1] - b.Y) <= 2 &&
        Math.abs(s[0] - b.Width) <= 2 && Math.abs(s[1] - b.Height) <= 2) {{ best = wins[j]; break; }}
  }}
  if (!best) return "no-ax-window";
  var nm = best.name();
  best.actions.byName("AXRaise").perform();
  try {{ proc.frontmost = true; }} catch (e) {{}}
  return "raised: " + nm;
}}
main();"#,
        id = window_id
    );
    let out = run_jxa(&script)?;
    match out.strip_prefix("raised: ") {
        Some(name) => Ok(name.to_string()),
        None => Err(out),
    }
}

/// 세션이 열린 창을 기억한다. `pid_chain`은 셸처럼 창이 없는 PID일 수 있으므로
/// 조상까지 넓힌 뒤 창을 가진 첫 프로세스의 최전면 창을 붙잡는다.
/// osascript 왕복이 있어 별도 스레드에서 돌린다 — hook 응답을 막으면 Claude
/// Code 시작이 그만큼 느려진다.
pub fn remember_session_window(session_id: &str, pid_chain: &[u32]) {
    #[cfg(target_os = "macos")]
    {
        let sid = session_id.to_string();
        let chain = pid_chain.to_vec();
        std::thread::spawn(move || {
            for pid in expand_pid_chain(&chain) {
                if let Some(window_id) = capture_frontmost_window_id(pid) {
                    focus_log(&format!(
                        "remember_session_window sid={sid} pid={pid} window={window_id}"
                    ));
                    if let Ok(mut map) = session_windows().lock() {
                        map.insert(sid, window_id);
                    }
                    return;
                }
            }
            focus_log(&format!(
                "remember_session_window sid={sid} chain={chain:?} → 창을 가진 조상이 없음"
            ));
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (session_id, pid_chain);
    }
}

/// 세션이 끝나면 기억을 지운다. 창 ID는 재사용되므로 남겨두면 나중에 엉뚱한
/// 창을 올릴 수 있다.
pub fn forget_session_window(session_id: &str) {
    #[cfg(target_os = "macos")]
    {
        if let Ok(mut map) = session_windows().lock() {
            map.remove(session_id);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = session_id;
    }
}

/// Bring the OS window owning the given Claude session (identified by its
/// terminal/IDE PID) to the foreground. On macOS we ask System Events to
/// activate the process with that `unix id`. Walks the chain in `pid_chain`
/// in order so an inner Helper PID falls back to its outer GUI app.
#[tauri::command]
fn focus_pid(
    pid_chain: Vec<u32>,
    cwd: Option<String>,
    session_id: Option<String>,
) -> Result<(), String> {
    focus_log(&format!(
        "focus_pid chain={:?} cwd={:?} sid={:?}",
        pid_chain, cwd, session_id
    ));
    if pid_chain.is_empty() {
        return Err("empty pid chain".into());
    }
    // 세션이 시작된 창을 기억해 뒀으면 그걸 먼저 쓴다. 같은 앱에 창이 여러 개
    // 열려 있어도 정확히 그 세션의 창이 올라온다. 창을 닫았거나 앱을 재시작해
    // 기억이 없으면 아래 cwd 매칭으로 폴백한다.
    #[cfg(target_os = "macos")]
    if let Some(window_id) = session_id.as_deref().and_then(remembered_window) {
        match raise_window_by_id(window_id) {
            Ok(name) => {
                focus_log(&format!("  raised window={window_id} name={name:?}"));
                return Ok(());
            }
            Err(reason) => focus_log(&format!(
                "  window={window_id} 실패({reason}) → cwd 매칭으로 폴백"
            )),
        }
    }
    // 비-GUI PID만 온 경우를 위해 조상까지 넓힌다.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let pid_chain = {
        let expanded = expand_pid_chain(&pid_chain);
        focus_log(&format!("  expanded chain={:?}", expanded));
        expanded
    };
    #[cfg(target_os = "macos")]
    {
        let pid_list = pid_chain
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        // 앱을 전면으로 올린 뒤, 창 제목에 폴더명이 들어간 창을 AXRaise로
        // 끌어올린다. VS Code 창이 여러 개 열려 있어도 해당 세션의 창이 잡힌다.
        // 접근성 권한이 없거나 창 목록을 못 읽어도 앱 활성화까지는 유지하되,
        // 실패 사유를 그대로 돌려받아 로그에 남긴다.
        let folder_list = cwd
            .as_deref()
            .map(cwd_folder_candidates)
            .unwrap_or_default()
            .iter()
            .map(|folder| format!("\"{}\"", folder.replace(['"', '\\'], "")))
            .collect::<Vec<_>>()
            .join(", ");
        let script = format!(
            r#"set folderNames to {{{folders}}}
tell application "System Events"
    repeat with targetPid in {{{pids}}}
        set pidValue to contents of targetPid
        set pList to every process whose unix id is pidValue
        if (count of pList) > 0 then
            set targetProc to item 1 of pList
            set frontmost of targetProc to true
            set raiseResult to "no-window-match"
            try
                repeat with folderName in folderNames
                    if raiseResult is "no-window-match" then
                        repeat with w in windows of targetProc
                            if name of w contains (contents of folderName) then
                                -- AXRaise 뒤에는 창 목록 순서가 바뀌어 w가 다른
                                -- 창을 가리키므로 이름을 먼저 잡아 둔다.
                                set winName to name of w
                                perform action "AXRaise" of w
                                set raiseResult to "raised " & winName
                                exit repeat
                            end if
                        end repeat
                    end if
                end repeat
            on error errMsg
                set raiseResult to "error " & errMsg
            end try
            return (pidValue as string) & " raise=" & raiseResult
        end if
    end repeat
    return "no-match"
end tell"#,
            folders = folder_list,
            pids = pid_list
        );
        let out = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()
            .map_err(|e| e.to_string())?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        // AXRaise 결과를 따로 남긴다. 예전에는 try가 실패를 통째로 삼켜서 접근성
        // 권한이 없어도 성공처럼 보였고, "앱은 전환되는데 창은 안 올라온다"의
        // 원인을 로그만으로는 알 수 없었다.
        let (matched, raise) = match stdout.split_once(" raise=") {
            Some((pid, raise)) => (pid, Some(raise)),
            None => (stdout.as_str(), None),
        };
        focus_log(&format!(
            "  → status={} pid={:?} raise={:?} stderr={:?}",
            out.status, matched, raise, stderr,
        ));
        if !out.status.success() {
            return Err(if stderr.is_empty() {
                format!("osascript failed: {}", out.status)
            } else {
                stderr
            });
        }
        if matched == "no-match" {
            return Err("no matching process in pid chain".into());
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::collections::{HashMap, HashSet};
        use win_focus::*;

        focus_log(&format!("focus_pid windows: chain={:?} cwd={:?}", pid_chain, cwd));

        let mut data = CollectData {
            pids: pid_chain.iter().copied().collect::<HashSet<_>>(),
            windows: HashMap::new(),
        };

        unsafe {
            EnumWindows(collect_windows_proc, &mut data as *mut CollectData as isize);
        }

        // Log all collected windows for diagnosis.
        for (pid, wins) in &data.windows {
            for (hwnd, title) in wins {
                focus_log(&format!("  pid={} hwnd=0x{:x} title={:?}", pid, hwnd, title));
            }
        }

        // Extract cwd folder name for window-title matching. VS Code and
        // IntelliJ show the workspace folder in their title bar, letting us
        // pick the correct window when the shared ptyHost PID is the same
        // across all windows of the same IDE instance.
        let folder = cwd.as_deref().map(|c| {
            let c = c.trim_end_matches(['/', '\\']);
            let i = c.rfind(['/', '\\']).map(|i| i + 1).unwrap_or(0);
            c[i..].to_lowercase()
        });
        focus_log(&format!("  matching folder={:?}", folder));

        // Try PIDs in chain order. For each PID prefer the window whose title
        // contains the project folder; fall back to the topmost (Z-order first).
        let hwnd = pid_chain.iter().find_map(|pid| {
            let wins = data.windows.get(pid)?;
            if let Some(ref f) = folder {
                if let Some((hwnd, _)) = wins.iter().find(|(_, t)| t.to_lowercase().contains(f.as_str())) {
                    return Some(*hwnd);
                }
            }
            wins.first().map(|(hwnd, _)| *hwnd)
        });

        let Some(hwnd) = hwnd else {
            focus_log("focus_pid windows: no matching window found");
            return Err("no focusable window found in pid chain".into());
        };

        focus_log(&format!("focus_pid windows: raising hwnd=0x{:x}", hwnd));

        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, 9); // SW_RESTORE
            }
            let fg_hwnd = GetForegroundWindow();
            let fg_tid = GetWindowThreadProcessId(fg_hwnd, std::ptr::null_mut());
            let tgt_tid = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
            if fg_tid != 0 && fg_tid != tgt_tid {
                AttachThreadInput(tgt_tid, fg_tid, 1);
                SetForegroundWindow(hwnd);
                AttachThreadInput(tgt_tid, fg_tid, 0);
            } else {
                SetForegroundWindow(hwnd);
            }
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err("focus_pid not implemented on this platform".into())
    }
}

/// Activate a macOS app by its display name (e.g. "Codex"). Used for Codex
/// sessions where we never see a hook fire, so we have no PID — but the
/// agent always lives in a single GUI app.
#[tauri::command]
fn focus_app(app_name: String) -> Result<(), String> {
    focus_log(&format!("focus_app name={:?}", app_name));
    #[cfg(target_os = "macos")]
    {
        let script = format!(r#"tell application "{}" to activate"#, app_name.replace('"', ""));
        let out = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()
            .map_err(|e| e.to_string())?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        focus_log(&format!(
            "  → status={} stdout={:?} stderr={:?}",
            out.status,
            stdout,
            stderr,
        ));
        if !out.status.success() {
            return Err(if stderr.is_empty() {
                format!("osascript failed: {}", out.status)
            } else {
                stderr
            });
        }
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        use std::collections::{HashMap, HashSet};
        use win_focus::*;

        let pattern = app_name.to_lowercase();
        focus_log(&format!("focus_app windows: searching pattern={:?}", pattern));

        // Step 1: find by window title (fast path — works when the app has its own window)
        let mut search = AppSearch { pattern: pattern.clone(), hwnd: 0 };
        unsafe { EnumWindows(find_app_proc, &mut search as *mut AppSearch as isize); }

        let hwnd = if search.hwnd != 0 {
            focus_log(&format!("focus_app windows: title match hwnd=0x{:x}", search.hwnd));
            Some(search.hwnd)
        } else {
            // Step 2: app has no own window (runs inside IntelliJ/VS Code/terminal).
            // Find a process whose exe/name contains the pattern, walk up to its
            // GUI host (IntelliJ, VS Code, Windows Terminal, …) and focus that.
            focus_log("focus_app windows: no title match, trying process-based lookup");
            'find: {
                use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
                let mut sys = System::new();
                sys.refresh_processes_specifics(
                    ProcessesToUpdate::All,
                    true,
                    ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
                );
                let app_pid = sys.processes().values()
                    .find(|p| {
                        let by_exe = p.exe()
                            .and_then(|e| e.file_stem())
                            .and_then(|s| s.to_str())
                            .map(|s| s.to_lowercase().contains(pattern.as_str()))
                            .unwrap_or(false);
                        let by_name = p.name().to_string_lossy().to_lowercase().contains(pattern.as_str());
                        by_exe || by_name
                    })
                    .map(|p| p.pid().as_u32());
                let Some(start_pid) = app_pid else {
                    focus_log("focus_app windows: no matching process found");
                    break 'find None;
                };
                focus_log(&format!("focus_app windows: found process pid={}", start_pid));
                let parent_of = |pid: u32| -> Option<u32> {
                    let ppid = sys.process(Pid::from_u32(pid))?.parent()?.as_u32();
                    if ppid == 0 || ppid == pid { None } else { Some(ppid) }
                };
                let mut chain = vec![start_pid];
                let mut cur = start_pid;
                for _ in 0..8 {
                    if let Some(ppid) = parent_of(cur) { chain.push(ppid); cur = ppid; } else { break; }
                }
                focus_log(&format!("focus_app windows: chain={:?}", chain));
                let mut data = CollectData {
                    pids: chain.iter().copied().collect::<HashSet<_>>(),
                    windows: HashMap::new(),
                };
                unsafe { EnumWindows(collect_windows_proc, &mut data as *mut CollectData as isize); }
                let result = chain.iter().find_map(|pid| data.windows.get(pid)?.first().map(|(h, _)| *h));
                if result.is_none() { focus_log("focus_app windows: process chain has no GUI window"); }
                result
            }
        };

        if let Some(h) = hwnd {
            focus_log(&format!("focus_app windows: raising hwnd=0x{:x}", h));
            unsafe {
                if IsIconic(h) != 0 { ShowWindow(h, 9); }
                let fg = GetForegroundWindow();
                let fg_tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
                let tgt_tid = GetWindowThreadProcessId(h, std::ptr::null_mut());
                if fg_tid != 0 && fg_tid != tgt_tid {
                    AttachThreadInput(tgt_tid, fg_tid, 1);
                    SetForegroundWindow(h);
                    AttachThreadInput(tgt_tid, fg_tid, 0);
                } else {
                    SetForegroundWindow(h);
                }
            }
        }
        return Ok(());
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = app_name;
        Err("focus_app not implemented on this platform".into())
    }
}

/// Best-effort Codex thread focus. The deep link was observed in the local
/// app bundle but is not part of a documented public contract, so failure
/// falls back to activating that exact app bundle.
#[tauri::command]
fn focus_codex_session(session_id: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let deep_error = match codex_thread_url(&session_id) {
            Ok(thread_url) => {
                focus_log(&format!("focus_codex_session url={:?}", thread_url));
                match std::process::Command::new("open")
                    .args(["-b", CODEX_BUNDLE_ID, &thread_url])
                    .output()
                {
                    Ok(output) => {
                        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                        focus_log(&format!(
                            "  → deep-link status={} stdout={:?} stderr={:?}",
                            output.status, stdout, stderr,
                        ));
                        if output.status.success() {
                            return Ok(());
                        }
                        if stderr.is_empty() {
                            format!("open Codex thread failed: {}", output.status)
                        } else {
                            format!("open Codex thread failed: {stderr}")
                        }
                    }
                    Err(error) => format!("open Codex thread failed to start: {error}"),
                }
            }
            Err(error) => {
                focus_log(&format!("focus_codex_session deep link skipped: {error}"));
                error
            }
        };
        let fallback = std::process::Command::new("open")
            .args(["-b", CODEX_BUNDLE_ID])
            .output();
        match fallback {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                focus_log(&format!(
                    "  → bundle-fallback status={} stdout={:?} stderr={:?}",
                    output.status, stdout, stderr,
                ));
                if output.status.success() {
                    Ok(())
                } else if stderr.is_empty() {
                    Err(format!("{deep_error}; open Codex bundle failed: {}", output.status))
                } else {
                    Err(format!("{deep_error}; open Codex bundle failed: {stderr}"))
                }
            }
            Err(error) => Err(format!("{deep_error}; open Codex bundle failed to start: {error}")),
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = session_id;
        focus_app("Codex".to_string())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = session_id;
        Err("focus_codex_session not implemented on this platform".into())
    }
}

#[tauri::command]
fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    process_alive(pid)
}

/// idle sweep이 working 세션의 transcript 활동을 판정할 때 사용.
/// 사고(Musing) 구간엔 hook 이벤트가 없어 mtime·중단 마커로 보완한다.
#[tauri::command]
fn transcript_status(path: String) -> transcript::TranscriptStatus {
    transcript::status(std::path::Path::new(&path))
}

/// 카드 메뉴 "세션 명 & 아이디 복사"용. Claude Code `/status`의 Session name과 같은 값.
#[tauri::command]
fn session_title(session_id: String, transcript_path: Option<String>) -> Option<String> {
    let path = transcript_path
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| transcript::find_claude_transcript(&session_id))?;
    transcript::session_title(&path)
}

/// Claude 데스크톱 앱 화면(주 창 + 분할 창)에 떠 있는 로컬 세션 ID(`local_…`).
/// `claude_desktop_config.json`의 paneStore만 읽는다. 구조를 모르면 None.
fn desktop_pane_session_ids(cfg: &serde_json::Value) -> Option<Vec<String>> {
    let state = cfg.pointer("/preferences/epitaxyPrefs/desktop-frame.paneStore.v1/state")?;
    let mut ids: Vec<String> = Vec::new();
    if let Some(id) = state.pointer("/lastPrimaryCodeSession/id").and_then(|v| v.as_str()) {
        ids.push(id.to_string());
    }
    if let Some(panes) = state.pointer("/extraPanesByMode/code").and_then(|v| v.as_array()) {
        for pane in panes {
            if let Some(id) = pane.pointer("/ref/id").and_then(|v| v.as_str()) {
                ids.push(id.to_string());
            }
        }
    }
    // 클라우드 세션(session_…)은 로컬 hook이 없으므로 제외
    ids.retain(|id| id.starts_with("local_"));
    Some(ids)
}

/// 앱 세션 메타데이터(`claude-code-sessions/<계정>/<조직>/<id>.json`)에서 cliSessionId를 찾는다.
fn desktop_cli_session_id(root: &std::path::Path, local_id: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Meta {
        #[serde(rename = "cliSessionId")]
        cli_session_id: Option<String>,
    }
    let file_name = format!("{local_id}.json");
    for account in std::fs::read_dir(root).ok()?.flatten() {
        let Ok(orgs) = std::fs::read_dir(account.path()) else { continue };
        for org in orgs.flatten() {
            let path = org.path().join(&file_name);
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(meta) = serde_json::from_slice::<Meta>(&bytes) {
                    return meta.cli_session_id;
                }
            }
        }
    }
    None
}

/// Claude 데스크톱 앱 화면에 지금 떠 있는 세션의 Claude Code 세션 ID 목록.
/// None이면 판단 불가 — 프론트는 아무 카드도 숨기지 않는다.
#[tauri::command]
fn desktop_visible_sessions() -> Option<Vec<String>> {
    let base = dirs::config_dir()?.join("Claude");
    let bytes = std::fs::read(base.join("claude_desktop_config.json")).ok()?;
    let cfg: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let root = base.join("claude-code-sessions");
    Some(
        desktop_pane_session_ids(&cfg)?
            .iter()
            .filter_map(|id| desktop_cli_session_id(&root, id))
            .collect(),
    )
}

/// 인앱 업데이트 후 재실행. Tauri의 `relaunch()`를 쓰지 않는 이유가 있다.
///
/// `tauri::process::restart()`는 새 프로세스를 그냥 `spawn()`하고 부모가 바로 종료한다.
/// 그러면 새 프로세스가 LaunchAgent 잡과 **같은 프로세스 그룹의 자식**이 되는데,
/// launchd는 잡의 주 프로세스가 죽으면 같은 그룹을 통째로 죽인다
/// (`launchd.plist(5)`의 `AbandonProcessGroup`, 기본 false). 그래서 새 인스턴스도 같이 사라진다.
///
/// 그래서 unix에서는 ① 새 프로세스 그룹으로 띄우고 ② 현재 프로세스가 완전히 끝난 뒤에
/// 실행되게 한다. ②가 필요한 건 single-instance 소켓 정리가 종료 시점(`RunEvent::Exit`)에
/// 일어나기 때문 — 먼저 뜨면 새 인스턴스가 기존 소켓에 붙어 스스로 종료해버린다.
#[tauri::command]
fn restart_app(app: tauri::AppHandle) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let Ok(exe) = std::env::current_exe() else {
            return;
        };

        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(r#"while kill -0 "$1" 2>/dev/null; do sleep 0.1; done; exec "$2""#)
            .arg("sh")
            .arg(std::process::id().to_string())
            .arg(&exe)
            .process_group(0);

        // spawn이 실패하면 종료하지 않는다 — 앱이 사라지는 것보다 낫다.
        if command.spawn().is_err() {
            return;
        }

        app.exit(0);
    }

    // Windows는 launchd가 없어 프로세스 그룹 문제가 없다. 기본 경로를 그대로 쓴다.
    #[cfg(not(unix))]
    app.request_restart();
}

#[cfg(target_os = "windows")]
fn process_alive(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let target = Pid::from_u32(pid);
    let mut sys = System::new();
    let refreshed = sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing(),
    );
    if refreshed == 0 {
        return true;
    }
    sys.process(target).is_some()
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(true)
}

#[cfg(not(any(unix, target_os = "windows")))]
fn process_alive(_pid: u32) -> bool {
    true
}

// 높이 264px = 카드 min-h 200 + 헤더 40 + 스크롤러 p-3 24. 이보다 작으면 카드가
// overflow-y-hidden 스크롤러를 넘어가 펫이 잘린다.
const MIN_W: f64 = 240.0;
const MIN_H: f64 = 264.0;

/// 논리 픽셀 사각형 (x, y, 너비, 높이).
type ScreenRect = (f64, f64, f64, f64);

fn rects_overlap(a: ScreenRect, b: ScreenRect) -> bool {
    a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
}

/// 창이 어느 모니터에도 걸치지 않으면 true. 모니터 정보를 못 얻으면
/// 판정할 수 없으므로 false(그대로 둔다).
fn window_is_offscreen(window: ScreenRect, monitors: &[ScreenRect]) -> bool {
    !monitors.is_empty() && !monitors.iter().any(|m| rects_overlap(window, *m))
}

/// 창에 적용할 논리 좌표를 정한다. 저장값이 있으면 그것을, 없으면 현재값을 쓰고
/// 최소 크기와 화면 밖 여부를 보정한다. macOS는 창 조작이 곧바로 반영되지 않아
/// 쓰고 다시 읽으면 이전 값이 나오므로, 한 번의 측정으로 목표값을 다 정한다.
fn target_geometry(
    saved: Option<ScreenRect>,
    current: ScreenRect,
    monitors: &[ScreenRect],
    primary: Option<ScreenRect>,
) -> ScreenRect {
    let (x, y, w, h) = saved.unwrap_or(current);
    let w = w.max(MIN_W);
    let h = h.max(MIN_H);
    if !window_is_offscreen((x, y, w, h), monitors) {
        return (x, y, w, h);
    }
    // 주 모니터 안쪽으로 끌어온다. 위젯이므로 화면 위쪽 1/3 지점에 둔다.
    match primary {
        Some((mx, my, mw, mh)) => (
            mx + ((mw - w) / 2.0).max(0.0),
            my + ((mh - h) / 3.0).max(0.0),
            w,
            h,
        ),
        None => (x, y, w, h),
    }
}

// 위치·크기는 tauri-plugin-window-state 대신 직접 저장한다. 그 플러그인은 물리
// 픽셀로 저장하고 복원할 때는 창이 붙어 있는 화면의 배율로 되돌리기 때문에, 배율이
// 다른 모니터를 오가면(외장 1x ↔ 내장 2x) 좌표와 크기가 배율만큼 어긋난다. 실제로
// macOS가 메뉴바 위로 올라간 y만 끌어내려서 어느 화면에도 없는 좌표(x<0, y>0)에
// 창이 남았다 — 앱은 켜져 있는데 화면에 안 보이는 상태. 논리 픽셀은 배율과 무관해
// 왕복이 깨지지 않는다.
static GEOMETRY_RESTORED: AtomicBool = AtomicBool::new(false);

fn monitor_rect(m: &tauri::Monitor) -> ScreenRect {
    let s = m.scale_factor();
    let p = m.position().to_logical::<f64>(s);
    let sz = m.size().to_logical::<f64>(s);
    (p.x, p.y, sz.width, sz.height)
}

/// 현재 창의 논리 좌표. 위치는 outer, 크기는 inner — set_position·set_size와 짝이 맞는 값.
fn current_geometry<R: tauri::Runtime>(window: &tauri::Window<R>) -> Option<ScreenRect> {
    let scale = window.scale_factor().ok()?;
    let pos = window.outer_position().ok()?.to_logical::<f64>(scale);
    let size = window.inner_size().ok()?.to_logical::<f64>(scale);
    Some((pos.x, pos.y, size.width, size.height))
}

/// 저장된 위치·크기를 창에 적용한다. on_page_load는 새로고침마다 불리므로 한 번만 한다.
fn restore_window_geometry<R: tauri::Runtime>(window: &tauri::Window<R>) {
    if GEOMETRY_RESTORED.load(Ordering::SeqCst) {
        return;
    }
    let Some(current) = current_geometry(window) else {
        return;
    };
    let saved = storage::load_window_geometry().map(|g| (g.x, g.y, g.width, g.height));
    let monitors: Vec<ScreenRect> = window
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(monitor_rect)
        .collect();
    let primary = window
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| monitor_rect(&m));

    let (x, y, w, h) = target_geometry(saved, current, &monitors, primary);
    let _ = window.set_size(LogicalSize::new(w, h));
    let _ = window.set_position(LogicalPosition::new(x, y));
    match saved {
        Some(s) if (s.0, s.1) != (x, y) => tracing::warn!(
            "saved window position ({}, {}) is offscreen; moved to ({}, {})",
            s.0,
            s.1,
            x,
            y
        ),
        _ => tracing::info!("window geometry applied: ({}, {}) {}x{}", x, y, w, h),
    }
    GEOMETRY_RESTORED.store(true, Ordering::SeqCst);
}

/// 창을 옮기거나 크기를 바꿀 때마다 논리 좌표로 기록한다. 파일이 100바이트도
/// 안 되니 드래그 중 매 프레임 써도 부담이 없고, 강제 종료·재부팅에도 위치가 남는다.
fn record_window_geometry<R: tauri::Runtime>(window: &tauri::Window<R>) {
    // 복원 전 좌표는 tauri.conf.json 기본값이다. 저장하면 사용자 위치를 덮는다.
    if !GEOMETRY_RESTORED.load(Ordering::SeqCst) {
        return;
    }
    let Some((x, y, width, height)) = current_geometry(window) else {
        return;
    };
    let _ = storage::save_window_geometry(&storage::WindowGeometry {
        x,
        y,
        width,
        height,
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt::try_init();

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let app_state = AppState {
        event_tx,
        pending_permissions: Arc::new(Mutex::new(HashMap::new())),
    };
    let ctx = AppCtx {
        state: app_state.clone(),
        permission_decisions: Arc::new(Mutex::new(HashMap::new())),
    };

    tauri::Builder::default()
        // 중복 실행 차단. LaunchAgent 자동 시작과 macOS 앱 복원이 동시에
        // 앱을 띄워도 두 번째 인스턴스는 기존 창만 꺼내고 즉시 끝난다.
        // (플러그인 문서상 반드시 첫 번째로 등록해야 한다)
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .manage(ctx)
        .invoke_handler(tauri::generate_handler![
            install_hooks,
            respond_permission,
            load_project_history,
            append_project_message,
            derive_project_key,
            derive_display_name,
            focus_pid,
            focus_app,
            focus_codex_session,
            is_process_alive,
            transcript_status,
            session_title,
            desktop_visible_sessions,
            restart_app,
        ])
        // Intercept window close so the app survives any code path that
        // calls `getCurrentWindow().close()` (header × button, devtools,
        // Cmd+W on macOS, …). Without this guard the single `main` window
        // is the only window, so its destruction triggers Tauri's default
        // ExitRequested → `app.exit(0)` — and the LaunchAgent treats a
        // clean exit as "user wanted to quit" and never relaunches.
        // True quit still happens via the tray menu (`app.exit(0)` below).
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            match event {
                WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = window.hide();
                }
                // 옮기거나 크기를 바꿀 때마다 저장한다. 종료 시점에만 쓰면
                // 재부팅이나 강제 종료로 위치가 날아간다.
                WindowEvent::Moved(_) | WindowEvent::Resized(_) => record_window_geometry(window),
                _ => {}
            }
        })
        // 위치·크기 복원 시점. setup·on_window_ready·RunEvent::Ready 시점에는 창 조작이
        // 아직 반영되지 않아 다시 읽으면 conf 기본값이 나온다 — 실측(2026-08-24)으로
        // 프론트 로드 시점(+132ms)에 비로소 반영된 값이 읽혔다. 그래서 여기서 한다.
        .on_page_load(|webview, _| {
            let window = webview.window();
            if window.label() == "main" {
                restore_window_geometry(&window);
            }
        })
        .setup(move |app| {
            let _ = storage::ensure_data_dir();
            let _ = storage::cleanup_old(30);

            let report = match install_hooks_report(app.handle(), false) {
                Ok(s) => format!("[ok] {}\n{}", chrono::Local::now(), s),
                Err(s) => format!("[FAIL] {}\n{}", chrono::Local::now(), s),
            };
            if let Ok(dir) = storage::ensure_data_dir() {
                let log_path = dir.parent().unwrap_or(&dir).join("hook-install.log");
                let _ = std::fs::write(&log_path, &report);
            }
            tracing::info!("hook auto-install report:\n{}", report);

            // set_min_size는 이후 사용자 리사이즈만 막는다. 저장값 복원과 최소 크기
            // 보정은 on_page_load의 restore_window_geometry가 한다 — 이 setup 시점의
            // 크기 조작은 아직 반영되지 않아 곧 덮인다.
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.set_min_size(Some(LogicalSize::new(MIN_W, MIN_H)));
            }

            use tauri::menu::{CheckMenuItem, Menu, MenuItem};
            use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
            use tauri_plugin_autostart::ManagerExt;

            // 첫 실행 시 자동 시작 기본 ON
            if let Ok(data_dir) = app.path().app_data_dir() {
                let flag = data_dir.join("autostart-initialized");
                if !flag.exists() {
                    let _ = app.autolaunch().enable();
                    let _ = std::fs::write(&flag, "1");
                }
            }

            let show_item = MenuItem::with_id(app, "show", "Show", true, None::<&str>)?;
            let hide_item = MenuItem::with_id(app, "hide", "Hide", true, None::<&str>)?;
            let is_autostart = app.autolaunch().is_enabled().unwrap_or(false);
            let autostart_item = CheckMenuItem::with_id(app, "autostart", "Launch at login", true, is_autostart, None::<&str>)?;
            let autostart_item_clone = autostart_item.clone();
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &hide_item, &autostart_item, &quit_item])?;
            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") { let _ = w.show(); let _ = w.set_focus(); }
                    }
                    "hide" => {
                        if let Some(w) = app.get_webview_window("main") { let _ = w.hide(); }
                    }
                    "autostart" => {
                        let enabled = app.autolaunch().is_enabled().unwrap_or(false);
                        if enabled {
                            let _ = app.autolaunch().disable();
                            let _ = autostart_item_clone.set_checked(false);
                        } else {
                            let _ = app.autolaunch().enable();
                            let _ = autostart_item_clone.set_checked(true);
                        }
                    }
                    "quit" => {
                        let _ = std::fs::remove_file(storage::port_file_path());
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(w) = app.get_webview_window("main") {
                            let visible = w.is_visible().unwrap_or(false);
                            if visible {
                                let _ = w.hide();
                            } else {
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                    }
                })
                .build(app)?;

            let handle = app.handle().clone();
            let state_clone = app_state.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = server::serve(state_clone).await {
                    tracing::error!("server failed: {}", e);
                }
            });

            let event_tx_codex = app_state.event_tx.clone();
            tauri::async_runtime::spawn(async move {
                codex_monitor::run(event_tx_codex).await;
            });

            tauri::async_runtime::spawn(async move {
                while let Some(ev) = event_rx.recv().await {
                    let _ = handle.emit("event", &ev);
                }
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::codex_thread_url;

    #[test]
    fn builds_codex_thread_url_for_canonical_uuid() {
        assert_eq!(
            codex_thread_url("019fd04b-70c5-7900-a4f7-0347905be8db").as_deref(),
            Ok("codex://threads/019fd04b-70c5-7900-a4f7-0347905be8db"),
        );
    }

    #[test]
    fn rejects_non_uuid_codex_thread_id() {
        assert!(codex_thread_url("../not-a-session").is_err());
    }

    // VS Code 창 제목이 워크스페이스 루트("… — clawd-work")라서, 세션 cwd가
    // 그 하위 폴더면 상위 후보로 잡혀야 한다.
    #[test]
    fn lists_cwd_folder_candidates_narrowest_first() {
        assert_eq!(
            super::cwd_folder_candidates("/Users/dorothy/clawd-work/code-crew"),
            vec!["code-crew", "clawd-work"],
        );
        assert_eq!(
            super::cwd_folder_candidates("/Users/dorothy/clawd-work/code-crew/"),
            vec!["code-crew", "clawd-work"],
        );
        assert_eq!(
            super::cwd_folder_candidates(r"C:\Work\code-crew\"),
            vec!["code-crew", "Work"],
        );
        assert!(super::cwd_folder_candidates("").is_empty());
        assert!(super::cwd_folder_candidates("/").is_empty());
    }

    // 2026-08-24 실측한 모니터 배치. 외장 2대가 내장 위쪽에 붙어 있어서
    // x<0 && y>0은 세 화면 어디에도 속하지 않는 사각지대가 된다.
    fn three_monitors() -> [super::ScreenRect; 3] {
        [
            (0.0, 0.0, 1728.0, 1117.0),
            (-1080.0, -1080.0, 1920.0, 1080.0),
            (840.0, -1152.0, 2048.0, 1152.0),
        ]
    }

    // 외장(1x)에 있던 창이 재부팅 뒤 내장(2x) 배율로 복원돼 (-255, 33) 128x77로
    // 떨어졌다 — 앱은 켜져 있는데 화면에 안 보였던 좌표.
    #[test]
    fn detects_window_dropped_into_display_blind_spot() {
        let monitors = three_monitors();
        assert!(super::window_is_offscreen(
            (-255.0, 33.0, 128.0, 77.0),
            &monitors
        ));
        // 사용자가 옮겨 놓은 정상 위치는 위쪽 모니터 안이다.
        assert!(!super::window_is_offscreen(
            (302.0, -326.0, 488.0, 300.0),
            &monitors
        ));
        // 모서리만 걸쳐도 보이므로 옮기지 않는다.
        assert!(!super::window_is_offscreen(
            (-100.0, -50.0, 128.0, 77.0),
            &monitors
        ));
        // 모니터 정보를 못 얻으면 판정하지 않는다.
        assert!(!super::window_is_offscreen((-255.0, 33.0, 128.0, 77.0), &[]));
    }

    // conf 기본값. 저장값이 있으면 이 값은 쓰이지 않아야 한다.
    const CONF_DEFAULT: super::ScreenRect = (0.0, 600.0, 500.0, 320.0);

    #[test]
    fn restores_saved_geometry_as_is() {
        let m = three_monitors();
        assert_eq!(
            super::target_geometry(
                Some((302.0, -326.0, 488.0, 300.0)),
                CONF_DEFAULT,
                &m,
                Some(m[0])
            ),
            (302.0, -326.0, 488.0, 300.0),
        );
    }

    // 첫 실행처럼 저장값이 없으면 현재 창 상태를 그대로 둔다.
    #[test]
    fn keeps_current_geometry_without_saved_value() {
        let m = three_monitors();
        assert_eq!(
            super::target_geometry(None, CONF_DEFAULT, &m, Some(m[0])),
            CONF_DEFAULT,
        );
    }

    // 배율이 어긋나 반토막 난 크기로 저장돼 있어도 카드가 잘리지 않는 크기로 키운다.
    #[test]
    fn grows_geometry_below_minimum_size() {
        let m = three_monitors();
        assert_eq!(
            super::target_geometry(
                Some((300.0, 100.0, 244.0, 150.0)),
                CONF_DEFAULT,
                &m,
                Some(m[0])
            ),
            (300.0, 100.0, 244.0, 264.0),
        );
    }

    // 모니터를 뽑아서 저장값이 화면 밖이 된 경우 주 모니터 안으로 끌어온다.
    #[test]
    fn pulls_offscreen_geometry_into_primary_monitor() {
        let m = three_monitors();
        let placed = super::target_geometry(
            Some((-255.0, 33.0, 128.0, 77.0)),
            CONF_DEFAULT,
            &m,
            Some(m[0]),
        );
        assert_eq!((placed.2, placed.3), (super::MIN_W, super::MIN_H));
        assert_eq!(placed.0, 744.0, "주 모니터 가로 중앙");
        assert!(
            !super::window_is_offscreen(placed, &m),
            "옮긴 자리는 화면 안이어야 한다: {placed:?}"
        );
    }

    // 주 모니터를 못 얻으면 옮길 기준이 없다. 크기만 보정하고 좌표는 둔다.
    #[test]
    fn leaves_offscreen_geometry_without_primary_monitor() {
        assert_eq!(
            super::target_geometry(
                Some((-255.0, 33.0, 300.0, 300.0)),
                CONF_DEFAULT,
                &three_monitors(),
                None
            ),
            (-255.0, 33.0, 300.0, 300.0),
        );
    }

    // Codex 카드는 GUI가 아닌 PID 하나만 들고 있다. 조상까지 넓혀야 창을
    // 가진 프로세스에 닿는다는 전제를 실제 프로세스 트리로 확인한다.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn expands_pid_chain_up_to_ancestors() {
        let me = std::process::id();
        let expanded = super::expand_pid_chain(&[me]);
        assert_eq!(expanded[0], me, "원래 PID가 맨 앞에 유지돼야 한다");
        assert!(expanded.len() > 1, "부모까지 올라가야 한다: {expanded:?}");
        assert!(!expanded.contains(&1), "launchd(1)까지 올라가면 안 된다");
        let mut sorted = expanded.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), expanded.len(), "중복 PID가 없어야 한다");
    }

    // 이미 GUI 조상이 들어있는 Claude hook 체인은 순서가 보존돼야 한다.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn keeps_existing_chain_order_when_expanding() {
        let me = std::process::id();
        let expanded = super::expand_pid_chain(&[me]);
        assert!(expanded.len() >= 2);
        let parent = expanded[1];
        // [자식, 부모] 를 그대로 주면 앞 두 자리가 유지돼야 한다.
        let re_expanded = super::expand_pid_chain(&[me, parent]);
        assert_eq!(&re_expanded[..2], &[me, parent]);
    }

    // 세션→창 기억은 세션 ID로만 구분된다. 같은 앱의 다른 창을 각각 들고
    // 있어야 하고, 세션이 끝나면 지워져야 한다(창 ID는 재사용되므로 남으면
    // 나중에 엉뚱한 창을 올린다).
    #[cfg(target_os = "macos")]
    #[test]
    fn remembers_and_forgets_window_per_session() {
        let a = format!("test-a-{}", std::process::id());
        let b = format!("test-b-{}", std::process::id());
        {
            let mut map = super::session_windows().lock().unwrap();
            map.insert(a.clone(), 111);
            map.insert(b.clone(), 222);
        }
        assert_eq!(super::remembered_window(&a), Some(111));
        assert_eq!(super::remembered_window(&b), Some(222));
        assert_eq!(super::remembered_window("test-unknown"), None);

        super::forget_session_window(&a);
        assert_eq!(super::remembered_window(&a), None, "끝난 세션은 지워진다");
        assert_eq!(
            super::remembered_window(&b),
            Some(222),
            "다른 세션 기억은 남아야 한다"
        );
        super::forget_session_window(&b);
    }

    // 주 창 + 분할 창의 로컬 세션만 남고 클라우드 세션은 빠져야 한다.
    #[test]
    fn desktop_pane_session_ids_reads_primary_and_split_panes() {
        let cfg = serde_json::json!({"preferences": {"epitaxyPrefs": {"desktop-frame.paneStore.v1": {"state": {
            "lastPrimaryCodeSession": {"id": "local_a", "type": "local"},
            "extraPanesByMode": {"code": [
                {"ref": {"kind": "code", "id": "session_01cloud"}, "pos": {"col": 1, "row": 0}},
                {"ref": {"kind": "code", "id": "local_b"}, "pos": {"col": 2, "row": 0}}
            ]}
        }}}}});
        assert_eq!(
            super::desktop_pane_session_ids(&cfg),
            Some(vec!["local_a".to_string(), "local_b".to_string()])
        );
        // 구조를 모르면 None — 프론트가 숨기지 않게 한다.
        assert_eq!(super::desktop_pane_session_ids(&serde_json::json!({})), None);
    }

    #[test]
    fn desktop_cli_session_id_finds_meta_under_account_and_org() {
        let root = std::env::temp_dir().join(format!("cc-desktop-meta-{}", std::process::id()));
        let dir = root.join("acct").join("org");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("local_a.json"), r#"{"sessionId":"local_a","cliSessionId":"cli-1"}"#).unwrap();
        assert_eq!(super::desktop_cli_session_id(&root, "local_a"), Some("cli-1".to_string()));
        assert_eq!(super::desktop_cli_session_id(&root, "local_x"), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
