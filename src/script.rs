//! 脚本支持：用 Windows 自带的 WSH（cscript.exe）执行 js / vbs / wsf 脚本。
//!
//! 通信方式：ATerm 在本机回环地址起一个临时 HTTP 服务（随机端口 + 随机令牌），
//! 脚本启动前注入一段预置代码（定义全局对象 `ATerm`），其方法通过
//! `MSXML2.ServerXMLHTTP` 同步请求该服务，ATerm 主线程在每帧轮询并处理请求。
//! 字符串统一用 `\uXXXX` 转义成 ASCII 传输，避免 WSH 与 Rust 之间的编码歧义。

use crate::config::Site;
use crate::gui::App;
use crate::net::{Cmd, Phase};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 脚本线程 → UI 线程的事件。
pub enum ScriptEvent {
    /// 脚本调用 ATerm 对象的方法，UI 处理完后通过 reply 回传结果。
    Call {
        win: i32,
        method: String,
        arg: String,
        reply: Sender<Result<String, String>>,
    },
    /// 脚本进程结束，携带要显示在状态栏的消息与输出/错误文本。
    Done {
        msg: String,
        output: String,
        error: String,
        /// 是否被用户手动停止（停止时不再弹输出框）
        stopped: bool,
    },
}

/// 脚本宿主：App 持有，负责与运行中的脚本通信。
pub struct Host {
    pub tx: Sender<ScriptEvent>,
    pub rx: Receiver<ScriptEvent>,
    /// 本次脚本运行是否设置过 StatusText（设置了则结束时不再用「脚本执行结束」覆盖）
    pub status_touched: bool,
    /// 运行中的子进程（用于退出 ATerm 时结束脚本）。
    runs: Arc<Mutex<Vec<(Arc<AtomicBool>, Arc<Mutex<Child>>)>>>,
}

impl Host {
    pub fn new() -> Host {
        let (tx, rx) = mpsc::channel();
        Host {
            tx,
            rx,
            status_touched: false,
            runs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 是否有脚本正在运行。
    pub fn is_running(&self) -> bool {
        self.runs
            .lock()
            .map(|r| r.iter().any(|(stop, _)| !stop.load(Ordering::SeqCst)))
            .unwrap_or(false)
    }
}

/// 停止所有运行中的脚本（菜单「脚本 → 停止脚本」）。
pub fn stop_all(app: &mut App) {
    let mut stopped = 0;
    if let Ok(runs) = app.script.runs.lock() {
        for (stop, child) in runs.iter() {
            if !stop.load(Ordering::SeqCst) {
                stop.store(true, Ordering::SeqCst);
                if let Ok(mut c) = child.lock() {
                    let _ = c.kill();
                }
                stopped += 1;
            }
        }
    }
    if stopped > 0 {
        app.status_line = "已停止运行中的脚本".into();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Ok(runs) = self.runs.lock() {
            for (stop, child) in runs.iter() {
                stop.store(true, Ordering::SeqCst);
                if let Ok(mut c) = child.lock() {
                    let _ = c.kill();
                }
            }
        }
    }
}

// ------------------------------------------------------------ 菜单入口

/// 弹出系统「打开文件」对话框，选择要执行的脚本。
pub fn pick_script_file() -> Option<String> {
    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: *mut std::ffi::c_void,
        h_instance: *mut std::ffi::c_void,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: *mut std::ffi::c_void,
        lp_template_name: *const u16,
        pv_reserved: *mut std::ffi::c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }
    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> i32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> *mut std::ffi::c_void;
    }
    const OFN_HIDEREADONLY: u32 = 0x4;
    const OFN_NOCHANGEDIR: u32 = 0x8;
    const OFN_PATHMUSTEXIST: u32 = 0x800;
    const OFN_FILEMUSTEXIST: u32 = 0x1000;
    const OFN_EXPLORER: u32 = 0x80000;

    let filter: Vec<u16> =
        "脚本文件 (*.js;*.vbs;*.wsf)\0*.js;*.vbs;*.wsf\0所有文件 (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect();
    let title: Vec<u16> = "选择要执行的脚本"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut file = vec![0u16; 4096];
    let mut ofn: OpenFileNameW = unsafe { std::mem::zeroed() };
    ofn.l_struct_size = std::mem::size_of::<OpenFileNameW>() as u32;
    ofn.hwnd_owner = unsafe { GetForegroundWindow() };
    ofn.lpstr_filter = filter.as_ptr();
    ofn.n_filter_index = 1;
    ofn.lpstr_file = file.as_mut_ptr();
    ofn.n_max_file = file.len() as u32;
    ofn.lpstr_title = title.as_ptr();
    ofn.flags =
        OFN_HIDEREADONLY | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST | OFN_FILEMUSTEXIST | OFN_EXPLORER;
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let len = file.iter().position(|&c| c == 0).unwrap_or(0);
    if len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&file[..len]))
}

/// 启动脚本执行（菜单「执行脚本」选中文件后调用）。
pub fn run_script(app: &mut App, path: &str) {
    let p = PathBuf::from(path);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "js" | "vbs" | "wsf") {
        app.status_line = format!("不支持的脚本类型：.{ext}（仅支持 js / vbs / wsf）");
        return;
    }
    app.script.status_touched = false;
    match start_run(app, &p, &ext) {
        Ok(()) => {
            app.status_line = format!(
                "正在执行脚本：{}",
                p.file_name().unwrap_or_default().to_string_lossy()
            );
        }
        Err(e) => app.status_line = format!("脚本执行失败：{e}"),
    }
}

static RUN_SEQ: AtomicU32 = AtomicU32::new(1);

/// 脚本临时运行根目录：exe 同目录下的固定子目录 `script_run`（避免 %TEMP% 随机目录，
/// 便于用户把该目录加入杀软信任区）；exe 目录不可写时回退 `%TEMP%\aterm_script`。
fn script_run_base() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let base = exe_dir.join("script_run");
    if std::fs::create_dir_all(&base).is_ok() {
        base
    } else {
        std::env::temp_dir().join("aterm_script")
    }
}

fn gen_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h = RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    h.write_u32(RUN_SEQ.load(Ordering::Relaxed));
    if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        h.write_u128(d.as_nanos());
    }
    format!("{:016x}{:016x}", h.finish(), h.finish().rotate_left(17))
}

fn start_run(app: &App, src: &Path, ext: &str) -> Result<(), String> {
    let token = gen_token();
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("无法启动脚本服务：{e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = script_run_base().join(format!("{}_{}", std::process::id(), seq));
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建临时目录：{e}"))?;

    let prelude = prelude_vbs(port, &token);
    let (run_file, cleanup_file) = match prepare_run(&dir, src, ext, &prelude) {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let tx = app.script.tx.clone();
    let ctx = app.ctx.clone();
    {
        let token = token.clone();
        let tx2 = tx.clone();
        let ctx2 = ctx.clone();
        let stop2 = stop.clone();
        std::thread::spawn(move || serve(listener, token, tx2, ctx2, stop2));
    }

    let cscript = std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join("System32").join("cscript.exe"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("cscript.exe"));
    let mut cmd = Command::new(&cscript);
    // 不能用 //B：批处理模式会抑制 MsgBox 等弹窗，脚本看起来「没有反应」
    cmd.arg("//nologo").arg(&run_file);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(parent) = src.parent() {
        cmd.current_dir(parent);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            stop.store(true, Ordering::SeqCst);
            let _ = std::fs::remove_dir_all(&dir);
            return Err(format!("无法启动 WSH（cscript）：{e}"));
        }
    };
    // 持续读取输出管道（防止缓冲区满导致脚本阻塞），各保留最多 64KB
    let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let err_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let out_reader = spawn_reader(child.stdout.take(), out_buf.clone());
    let err_reader = spawn_reader(child.stderr.take(), err_buf.clone());
    let child = Arc::new(Mutex::new(child));
    if let Ok(mut runs) = app.script.runs.lock() {
        runs.retain(|(stop, _)| !stop.load(Ordering::SeqCst));
        runs.push((stop.clone(), child.clone()));
    }

    // 监控进程结束：停止 HTTP 服务、清理临时文件、通知 UI
    let stop3 = stop.clone();
    let tx3 = tx;
    let ctx3 = ctx;
    let name = src
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let dir3 = dir.clone();
    std::thread::spawn(move || {
        let code = loop {
            if stop3.load(Ordering::SeqCst) {
                break None;
            }
            let mut c = match child.lock() {
                Ok(c) => c,
                Err(_) => break None,
            };
            match c.try_wait() {
                Ok(Some(st)) => break Some(st.code()),
                Ok(None) => {
                    drop(c);
                    std::thread::sleep(Duration::from_millis(40));
                }
                Err(_) => break None,
            }
        };
        stop3.store(true, Ordering::SeqCst);
        // 等输出读取线程收尾（进程已退出，管道随即关闭）
        let _ = out_reader.join();
        let _ = err_reader.join();
        let output = encoding_rs::GBK
            .decode(&out_buf.lock().map(|b| b.clone()).unwrap_or_default())
            .0
            .to_string();
        let error = encoding_rs::GBK
            .decode(&err_buf.lock().map(|b| b.clone()).unwrap_or_default())
            .0
            .trim()
            .to_string();
        let _ = std::fs::remove_dir_all(&dir3);
        if let Some(cf) = cleanup_file {
            let _ = std::fs::remove_file(cf);
        }
        let msg = match code {
            Some(Some(0)) => format!("脚本执行结束：{name}"),
            Some(Some(c)) => {
                let detail = error.lines().next().unwrap_or("").trim();
                if detail.is_empty() {
                    format!("脚本执行结束（退出码 {c}）：{name}")
                } else {
                    let short: String = detail.chars().take(120).collect();
                    format!("脚本出错（退出码 {c}）：{short}")
                }
            }
            Some(None) => format!("脚本执行结束：{name}"),
            None => format!("脚本已停止：{name}"),
        };
        let stopped = code.is_none();
        let _ = tx3.send(ScriptEvent::Done {
            msg,
            output,
            error,
            stopped,
        });
        ctx3.request_repaint();
    });
    Ok(())
}

/// 持续读取子进程管道到缓冲（上限 64KB，超出部分丢弃但继续读，避免脚本阻塞）。
fn spawn_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    dst: Arc<Mutex<Vec<u8>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let Some(mut p) = pipe else { return };
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match p.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() < 65536 {
                        let take = n.min(65536 - buf.len());
                        buf.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
        if let Ok(mut d) = dst.lock() {
            *d = buf;
        }
    })
}

// ------------------------------------------------------------ UI 侧事件处理

/// 每帧调用：取出脚本请求并在 UI 线程执行，把结果回传给脚本线程。
pub fn pump(app: &mut App) {
    loop {
        let ev = match app.script.rx.try_recv() {
            Ok(e) => e,
            Err(_) => break,
        };
        match ev {
            ScriptEvent::Done {
                msg,
                output,
                error,
                stopped,
            } => {
                // 脚本自己设置过 StatusText 时保留，不被结束提示覆盖
                if !app.script.status_touched {
                    app.status_line = msg;
                }
                if stopped {
                    continue;
                }
                let mut text = String::new();
                if !output.trim().is_empty() {
                    text.push_str(output.trim_end());
                }
                if !error.trim().is_empty() {
                    if !text.is_empty() {
                        text.push_str("\r\n\r\n");
                    }
                    text.push_str(error.trim());
                }
                if !text.is_empty() {
                    let total = text.chars().count();
                    let mut shown: String = text.chars().take(8000).collect();
                    if total > 8000 {
                        shown.push_str("\r\n…（输出过长，已截断）");
                    }
                    show_message_box("脚本输出", &shown, !error.trim().is_empty());
                }
            }
            ScriptEvent::Call {
                win,
                method,
                arg,
                reply,
            } => {
                let r = dispatch(app, win, &method, &arg);
                let _ = reply.send(r);
            }
        }
    }
}

/// 用系统消息框显示脚本输出/错误（cscript 的 WScript.Echo 输出没有控制台可看）。
fn show_message_box(title: &str, text: &str, is_err: bool) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(
            hwnd: *mut std::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            utype: u32,
        ) -> i32;
        fn GetForegroundWindow() -> *mut std::ffi::c_void;
    }
    let cap: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let body: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let flags = if is_err { 0x10 } else { 0x40 }; // MB_ICONERROR / MB_ICONINFORMATION
    unsafe {
        MessageBoxW(GetForegroundWindow(), body.as_ptr(), cap.as_ptr(), flags);
    }
}

fn win_idx(app: &App, win: i32) -> Result<usize, String> {
    let idx = if win < 0 { app.active } else { win as usize };
    if idx < app.tabs.len() {
        Ok(idx)
    } else {
        Err(format!("窗口不存在：{win}"))
    }
}

fn fmt_num(v: f32) -> String {
    if (v - v.round()).abs() < 0.001 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v}")
    }
}

/// 把 `^C`、`^[` 等 FTerm 记法转换成待发送字节（普通文字按站点编码处理）。
fn converted_bytes(app: &App, site: &Site, src: &str) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut text = String::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '^' && i + 1 < chars.len() {
            let c = chars[i + 1];
            let ctrl = match c {
                '^' => Some(b'^'),
                '@' => Some(0u8),
                '[' => Some(0x1B),
                '\\' => Some(0x1C),
                ']' => Some(0x1D),
                '?' => Some(0x7F),
                'M' | 'm' => Some(0x0D),
                'J' | 'j' => Some(0x0A),
                'H' | 'h' => Some(0x08),
                'I' | 'i' => Some(0x09),
                _ if c.is_ascii_alphabetic() => Some(c.to_ascii_lowercase() as u8 - b'a' + 1),
                _ if c.is_ascii_punctuation() => {
                    let up = c.to_ascii_uppercase();
                    if up == '_' {
                        Some(0x1F)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(b) = ctrl {
                if !text.is_empty() {
                    out.extend_from_slice(&app.input_bytes(site, &text));
                    text.clear();
                }
                out.push(b);
                i += 2;
                continue;
            }
        }
        text.push(ch);
        i += 1;
    }
    if !text.is_empty() {
        out.extend_from_slice(&app.input_bytes(site, &text));
    }
    out
}

fn dispatch(app: &mut App, win: i32, method: &str, arg: &str) -> Result<String, String> {
    match method {
        "count" => Ok(app.tabs.len().to_string()),
        "status_get" => Ok(app.status_line.clone()),
        "status_set" => {
            app.status_line = arg.to_string();
            app.script.status_touched = true;
            Ok(String::new())
        }
        "get_dir" => Ok(std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .map(|d| d.display().to_string())
            .unwrap_or_default()),
        "win_id" => Ok(win_idx(app, win)?.to_string()),
        "win_bbs_type" => {
            win_idx(app, win)?;
            Ok("-1".into())
        }
        "win_font_size" => {
            let i = win_idx(app, win)?;
            Ok(fmt_num(app.tabs[i].font_size))
        }
        "win_set_font_size" => {
            let i = win_idx(app, win)?;
            let v: f32 = arg.trim().parse().map_err(|_| "字号无效".to_string())?;
            app.tabs[i].font_size = v.clamp(6.0, 72.0);
            Ok(String::new())
        }
        "win_session_name" => {
            let i = win_idx(app, win)?;
            Ok(app.tabs[i].name.clone())
        }
        "win_host_address" => {
            let i = win_idx(app, win)?;
            Ok(app.tabs[i].site.host.clone())
        }
        "win_host_port" => {
            let i = win_idx(app, win)?;
            Ok(app.tabs[i].site.port.to_string())
        }
        "win_host_protocol" => {
            let i = win_idx(app, win)?;
            Ok(match app.tabs[i].site.proto {
                crate::config::Protocol::Telnet => "0",
                crate::config::Protocol::Ssh => "2",
            }
            .into())
        }
        "win_get_buffer" => {
            let i = win_idx(app, win)?;
            let n: usize = arg.trim().parse().map_err(|_| "行号无效".to_string())?;
            let Some(c) = &app.tabs[i].conn else {
                return Ok(String::new());
            };
            let t = c.term.lock().map_err(|_| "终端不可用".to_string())?;
            let total = t.doc_len();
            let start = total.saturating_sub(t.rows as usize);
            let row = start.saturating_add(n);
            if row >= total {
                return Ok(String::new());
            }
            let line = t.doc_line(row);
            let s: String = line.iter().filter(|c| !c.cont).map(|c| c.ch).collect();
            Ok(s.trim_end_matches(' ').to_string())
        }
        "win_send_data" => {
            let i = win_idx(app, win)?;
            let Some(c) = app.tabs[i].conn.clone() else {
                return Err("窗口未连接".into());
            };
            let site = app.tabs[i].site.clone();
            let bytes = app.input_bytes(&site, arg);
            c.send(Cmd::Bytes(bytes));
            Ok(String::new())
        }
        "win_send_converted_data" => {
            let i = win_idx(app, win)?;
            let Some(c) = app.tabs[i].conn.clone() else {
                return Err("窗口未连接".into());
            };
            let site = app.tabs[i].site.clone();
            let bytes = converted_bytes(app, &site, arg);
            c.send(Cmd::Bytes(bytes));
            Ok(String::new())
        }
        "win_is_connected" => {
            let i = win_idx(app, win)?;
            let ok = app.tabs[i]
                .conn
                .as_ref()
                .map(|c| matches!(c.status().phase, Phase::Connected))
                .unwrap_or(false);
            Ok(if ok { "1".into() } else { "0".into() })
        }
        "win_reconnect" => {
            let i = win_idx(app, win)?;
            app.reconnect_at(i);
            Ok(String::new())
        }
        "win_disconnect" => {
            let i = win_idx(app, win)?;
            if let Some(c) = &app.tabs[i].conn {
                c.send(Cmd::Close);
            }
            Ok(String::new())
        }
        "win_cursor_x" | "win_cursor_y" => {
            let i = win_idx(app, win)?;
            let Some(c) = &app.tabs[i].conn else {
                return Ok("0".into());
            };
            let t = c.term.lock().map_err(|_| "终端不可用".to_string())?;
            Ok(if method == "win_cursor_x" {
                t.cx.to_string()
            } else {
                t.cy.to_string()
            })
        }
        "win_get_select_text" => {
            let i = win_idx(app, win)?;
            Ok(app.sel_text_of(&app.tabs[i]).unwrap_or_default())
        }
        _ => Err(format!("未知方法：{method}")),
    }
}

// ------------------------------------------------------------ HTTP 服务

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn serve(
    listener: TcpListener,
    token: String,
    tx: Sender<ScriptEvent>,
    ctx: egui::Context,
    stop: Arc<AtomicBool>,
) {
    let _ = listener.set_nonblocking(true);
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => handle_http(stream, &token, &tx, &ctx),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(3));
            }
            Err(_) => break,
        }
    }
}

fn handle_http(mut stream: TcpStream, token: &str, tx: &Sender<ScriptEvent>, ctx: &egui::Context) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = find_subslice(&buf, b"\r\n\r\n") {
            break p + 4;
        }
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > (1 << 20) {
                    return;
                }
            }
            Err(_) => return,
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut content_len = 0usize;
    let mut token_ok = false;
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "content-length" {
                content_len = v.parse().unwrap_or(0);
            }
            if k == "x-aterm-token" && v == token {
                token_ok = true;
            }
        }
    }
    if content_len > (1 << 20) {
        return;
    }
    while buf.len() < head_end + content_len {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let end = (head_end + content_len).min(buf.len());
    let body = String::from_utf8_lossy(&buf[head_end..end]).to_string();

    let result: Result<String, String> = if !token_ok {
        Err("无效的访问令牌".into())
    } else {
        let mut parts = body.splitn(3, '\n');
        let method = parts.next().unwrap_or("").to_string();
        let win: i32 = parts
            .next()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(-1);
        let arg = decode_esc(parts.next().unwrap_or(""));
        let (reply_tx, reply_rx) = mpsc::channel();
        if tx
            .send(ScriptEvent::Call {
                win,
                method,
                arg,
                reply: reply_tx,
            })
            .is_err()
        {
            Err("ATerm 已退出".into())
        } else {
            ctx.request_repaint();
            match reply_rx.recv_timeout(Duration::from_secs(30)) {
                Ok(r) => r,
                Err(_) => Err("ATerm 无响应".into()),
            }
        }
    };

    let payload = match result {
        Ok(s) => format!("OK\n{}", encode_esc(&s)),
        Err(e) => format!("ERR\n{}", encode_esc(&e)),
    };
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=us-ascii\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// 把 Unicode 字符串编码成纯 ASCII：可打印 ASCII 原样，`\` 写成 `\\`，其余写成 `\uXXXX`。
pub fn encode_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for u in s.encode_utf16() {
        if u == b'\\' as u16 {
            out.push_str("\\\\");
        } else if (0x20..0x7f).contains(&u) {
            out.push(u as u8 as char);
        } else {
            out.push_str(&format!("\\u{u:04x}"));
        }
    }
    out
}

/// `encode_esc` 的逆过程。
pub fn decode_esc(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut units: Vec<u16> = Vec::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                'u' if i + 5 < chars.len() => {
                    let hex: String = chars[i + 2..i + 6].iter().collect();
                    if let Ok(v) = u16::from_str_radix(&hex, 16) {
                        units.push(v);
                        i += 6;
                        continue;
                    }
                }
                '\\' => {
                    units.push(b'\\' as u16);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let mut buf = [0u16; 2];
        units.extend_from_slice(chars[i].encode_utf16(&mut buf));
        i += 1;
    }
    String::from_utf16_lossy(&units)
}

// ------------------------------------------------------------ 脚本准备

/// 把 Unicode 文本编码为 UTF-16 LE（带 BOM）。WSH 读取无 BOM 文件一律按系统 ANSI，
/// 含中文的 UTF-8 脚本会被读成乱码，需转成 UTF-16 LE 再交给 WSH。
fn to_utf16le(s: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// 无 BOM 字节若是含非 ASCII 的合法 UTF-8，则按 UTF-8 解码返回（用于转 UTF-16）。
fn utf8_plain(raw: &[u8]) -> Option<String> {
    if raw.iter().all(|b| b.is_ascii()) {
        return None;
    }
    std::str::from_utf8(raw).ok().map(|s| s.to_string())
}

/// VBScript 脚本与预置代码合并（保留原文件编码；预置代码为纯 ASCII）。
fn combine_script(raw: &[u8], prelude: &str) -> Vec<u8> {
    if raw.starts_with(&[0xFF, 0xFE]) {
        // UTF-16 LE：解码后与预置代码合并，再写回 UTF-16 LE
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let text = String::from_utf16_lossy(&units);
        let combined = format!("{}\r\n{}", insert_vbs_text(&text, prelude), VBS_DRIVER);
        to_utf16le(&combined)
    } else if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        // UTF-8 BOM：WSH 对 UTF-8 BOM 支持不稳定，统一转 UTF-16 LE
        let text = String::from_utf8_lossy(&raw[3..]).to_string();
        let combined = format!("{}\r\n{}", insert_vbs_text(&text, prelude), VBS_DRIVER);
        to_utf16le(&combined)
    } else if let Some(text) = utf8_plain(raw) {
        // 无 BOM 的 UTF-8（含中文）：转 UTF-16 LE，避免 WSH 按 ANSI 读成乱码
        let combined = format!("{}\r\n{}", insert_vbs_text(&text, prelude), VBS_DRIVER);
        to_utf16le(&combined)
    } else {
        // ANSI（GBK 等）：原样保留脚本字节，只在开头插入 ASCII 预置代码、末尾追加心跳驱动
        let mut out = insert_after_option_explicit(raw, prelude.as_bytes());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(VBS_DRIVER.as_bytes());
        out
    }
}

/// VBScript 要求 `Option Explicit` 必须是第一条语句，因此预置代码插在它之后。
fn insert_after_option_explicit(src: &[u8], prelude: &[u8]) -> Vec<u8> {
    let mut pos = 0usize;
    let mut insert_at = 0usize;
    let mut lines = 0;
    while pos < src.len() && lines < 20 {
        let end = src[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| pos + i + 1)
            .unwrap_or(src.len());
        let line = String::from_utf8_lossy(&src[pos..end]);
        let t = line.trim();
        let lower = t.to_ascii_lowercase();
        if lower.starts_with("option explicit") {
            insert_at = end;
            break;
        }
        // 空行与注释可出现在 Option Explicit 之前；遇到真正的语句就停止查找
        if !t.is_empty()
            && !t.starts_with('\'')
            && lower != "rem"
            && !lower.starts_with("rem ")
            && !lower.starts_with("rem\t")
        {
            break;
        }
        pos = end;
        lines += 1;
    }
    let mut out = Vec::with_capacity(prelude.len() + src.len() + 4);
    out.extend_from_slice(&src[..insert_at]);
    if insert_at > 0 && !out.ends_with(b"\n") {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(prelude);
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(&src[insert_at..]);
    out
}

fn insert_vbs_text(text: &str, prelude: &str) -> String {
    let mut pos = 0usize;
    let mut insert_at = 0usize;
    let mut lines = 0;
    while pos < text.len() && lines < 20 {
        let rest = &text[pos..];
        let end = rest.find('\n').map(|i| pos + i + 1).unwrap_or(text.len());
        let line = &text[pos..end];
        let t = line.trim();
        let lower = t.to_ascii_lowercase();
        if lower.starts_with("option explicit") {
            insert_at = end;
            break;
        }
        if !t.is_empty()
            && !t.starts_with('\'')
            && lower != "rem"
            && !lower.starts_with("rem ")
            && !lower.starts_with("rem\t")
        {
            break;
        }
        pos = end;
        lines += 1;
    }
    let mut out = String::with_capacity(text.len() + prelude.len() + 4);
    out.push_str(&text[..insert_at]);
    if insert_at > 0 && !out.ends_with('\n') {
        out.push_str("\r\n");
    }
    out.push_str(prelude);
    out.push_str("\r\n");
    out.push_str(&text[insert_at..]);
    out
}

/// 在 WSF 的每个 `<job>` 标签后注入预置脚本引用、`</job>` 前注入心跳驱动脚本
/// （保留原文件编码与相对路径）。
fn inject_wsf(raw: &[u8], open_snippet: &str, close_snippet: &str) -> Result<Vec<u8>, String> {
    if raw.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let text = String::from_utf16_lossy(&units);
        let injected = inject_wsf_bytes(text.as_bytes(), open_snippet, close_snippet)?;
        let text2 = String::from_utf8_lossy(&injected).to_string();
        let mut out = vec![0xFF, 0xFE];
        for u in text2.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        Ok(out)
    } else {
        inject_wsf_bytes(raw, open_snippet, close_snippet)
    }
}

fn inject_wsf_bytes(
    raw: &[u8],
    open_snippet: &str,
    close_snippet: &str,
) -> Result<Vec<u8>, String> {
    let after_open = inject_wsf_open(raw, open_snippet)?;
    Ok(inject_wsf_close(&after_open, close_snippet))
}

/// 在每个 `<job ...>` 开始标签后插入预置脚本。
fn inject_wsf_open(raw: &[u8], snippet: &str) -> Result<Vec<u8>, String> {
    let lower: Vec<u8> = raw.iter().map(|b| b.to_ascii_lowercase()).collect();
    let snip = snippet.as_bytes();
    let mut out = Vec::with_capacity(raw.len() + 128);
    let mut pos = 0usize;
    let mut idx = 0usize;
    let mut injected = 0usize;
    while let Some(rel) = find_subslice(&lower[idx..], b"<job") {
        let start = idx + rel;
        let after = raw.get(start + 4).copied();
        if !matches!(
            after,
            Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') | Some(b'>')
        ) {
            idx = start + 4;
            continue;
        }
        let Some(gt_rel) = raw[start..].iter().position(|&b| b == b'>') else {
            break;
        };
        let gt = start + gt_rel;
        let self_closing = gt >= 1 && raw[gt - 1] == b'/';
        out.extend_from_slice(&raw[pos..=gt]);
        pos = gt + 1;
        if !self_closing {
            out.extend_from_slice(snip);
            injected += 1;
        }
        idx = gt + 1;
    }
    if injected == 0 {
        return Err("WSF 中没有可注入的 <job> 任务".into());
    }
    out.extend_from_slice(&raw[pos..]);
    Ok(out)
}

/// 在每个 `</job>` 结束标签前插入脚本（心跳驱动）。
fn inject_wsf_close(raw: &[u8], snippet: &str) -> Vec<u8> {
    let lower: Vec<u8> = raw.iter().map(|b| b.to_ascii_lowercase()).collect();
    let snip = snippet.as_bytes();
    let mut out = Vec::with_capacity(raw.len() + 256);
    let mut pos = 0usize;
    let mut idx = 0usize;
    while let Some(rel) = find_subslice(&lower[idx..], b"</job") {
        let start = idx + rel;
        let after = raw.get(start + 5).copied();
        if !matches!(
            after,
            Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') | Some(b'>')
        ) {
            idx = start + 5;
            continue;
        }
        out.extend_from_slice(&raw[pos..start]);
        out.extend_from_slice(snip);
        pos = start;
        idx = start + 5;
    }
    out.extend_from_slice(&raw[pos..]);
    out
}

fn prepare_run(
    dir: &Path,
    src: &Path,
    ext: &str,
    prelude: &str,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let raw = std::fs::read(src).map_err(|e| format!("无法读取脚本：{e}"))?;
    match ext {
        "js" => {
            // JScript 不支持属性访问器：用 WSF 任务把 VBScript 实现的 ATerm 对象
            // 与原始 .js 脚本放进同一全局命名空间，ATerm 的属性/方法由 IDispatch 提供。
            let prelude_path = dir.join("aterm_prelude.vbs");
            // WSH 对外部脚本文件的编码探测按内容/长度启发式判断，纯 ASCII 偶数字节会被误判成
            // UTF-16 导致 "无效字符"：统一写成带 BOM 的 UTF-16 LE。
            std::fs::write(&prelude_path, to_utf16le(prelude))
                .map_err(|e| format!("无法写入预置脚本：{e}"))?;
            let abs = std::fs::canonicalize(src)
                .map_err(|e| format!("无法定位脚本文件：{e}"))?;
            // canonicalize 在 Windows 上带 \\?\ 前缀，WSH 不认
            let abs = PathBuf::from(
                abs.to_string_lossy()
                    .strip_prefix(r"\\?\")
                    .unwrap_or(&abs.to_string_lossy())
                    .to_string(),
            );
            // 是否定义了心跳事件处理函数（名字是 ASCII，按字节检测；UTF-16 需先解码）
            let has_hb = if raw.starts_with(&[0xFF, 0xFE]) {
                let units: Vec<u16> = raw[2..]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&units).contains("ATerm_OnHeartbeat")
            } else {
                find_subslice(&raw, b"ATerm_OnHeartbeat").is_some()
            };
            // WSH 读无 BOM 文件按 ANSI：含中文的 UTF-8/UTF-8 BOM 脚本转成 UTF-16 LE 临时副本；
            // 定义心跳事件时还要追加驱动循环，同样写到临时副本。
            let script_path = if raw.starts_with(&[0xFF, 0xFE]) {
                if has_hb {
                    let units: Vec<u16> = raw[2..]
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect();
                    let mut text = String::from_utf16_lossy(&units);
                    text.push_str("\r\n");
                    text.push_str(JS_DRIVER);
                    let copy = dir.join("user_copy.js");
                    std::fs::write(&copy, to_utf16le(&text))
                        .map_err(|e| format!("无法写入临时脚本：{e}"))?;
                    copy
                } else {
                    abs
                }
            } else {
                let had_bom = raw.starts_with(&[0xEF, 0xBB, 0xBF]);
                let body = if had_bom { &raw[3..] } else { &raw[..] };
                let text = if had_bom {
                    Some(String::from_utf8_lossy(body).to_string())
                } else {
                    utf8_plain(body)
                };
                if let Some(mut text) = text {
                    if has_hb {
                        text.push_str("\r\n");
                        text.push_str(JS_DRIVER);
                    }
                    let copy = dir.join("user_utf16.js");
                    std::fs::write(&copy, to_utf16le(&text))
                        .map_err(|e| format!("无法写入临时脚本：{e}"))?;
                    copy
                } else if has_hb {
                    let mut data = raw.clone();
                    data.extend_from_slice(b"\r\n");
                    data.extend_from_slice(JS_DRIVER.as_bytes());
                    let copy = dir.join("user_copy.js");
                    std::fs::write(&copy, data)
                        .map_err(|e| format!("无法写入临时脚本：{e}"))?;
                    copy
                } else {
                    abs
                }
            };
            let wsf = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<package>\r\n<job id=\"main\">\r\n<script language=\"VBScript\" src=\"{}\"></script>\r\n<script language=\"JScript\" src=\"{}\"></script>\r\n</job>\r\n</package>\r\n",
                xml_attr(&prelude_path),
                xml_attr(&script_path)
            );
            let out = dir.join("run.wsf");
            std::fs::write(&out, wsf).map_err(|e| format!("无法写入临时脚本：{e}"))?;
            Ok((out, None))
        }
        "vbs" => {
            let out = dir.join("run.vbs");
            let data = combine_script(&raw, prelude);
            std::fs::write(&out, data).map_err(|e| format!("无法写入临时脚本：{e}"))?;
            Ok((out, None))
        }
        "wsf" => {
            let prelude_path = dir.join("aterm_prelude.vbs");
            // WSH 对外部脚本文件的编码探测按内容/长度启发式判断，纯 ASCII 偶数字节会被误判成
            // UTF-16 导致 "无效字符"：统一写成带 BOM 的 UTF-16 LE。
            std::fs::write(&prelude_path, to_utf16le(prelude))
                .map_err(|e| format!("无法写入预置脚本：{e}"))?;
            let snippet = format!(
                "<script language=\"VBScript\" src=\"{}\"></script>",
                xml_attr(&prelude_path)
            );
            // 心跳驱动放在 job 末尾：JScript 驱动先跑，找到 JScript 处理函数则常驻循环；
            // 否则交给 VBScript 驱动用 GetRef 找 VBScript 处理函数。
            let close_snippet = format!(
                "<script language=\"JScript\">\r\n{}\r\n</script>\r\n<script language=\"VBScript\">\r\n{}\r\n</script>\r\n",
                JS_DRIVER, VBS_DRIVER
            );
            let data = inject_wsf(&raw, &snippet, &close_snippet)?;
            // 临时 wsf 放在原脚本同目录，保证其中的相对路径 src 引用仍可解析
            let dir_src = src.parent().unwrap_or_else(|| Path::new("."));
            let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_wsf =
                dir_src.join(format!("aterm_run_{}_{}.wsf", std::process::id(), seq));
            std::fs::write(&tmp_wsf, data)
                .map_err(|e| format!("无法写入临时 WSF（脚本目录不可写？）：{e}"))?;
            Ok((tmp_wsf.clone(), Some(tmp_wsf)))
        }
        _ => Err("不支持的脚本类型".into()),
    }
}

/// XML 属性值转义（路径转反斜杠，并转义 & < > "）。
fn xml_attr(p: &Path) -> String {
    p.to_string_lossy()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ------------------------------------------------------------ 预置脚本（VBScript）

fn prelude_vbs(port: u16, token: &str) -> String {
    VBS_PRELUDE
        .replace("__ATERM_PORT__", &port.to_string())
        .replace("__ATERM_TOKEN__", token)
}

const VBS_PRELUDE: &str = r#"' ---- ATerm script built-in object (injected by ATerm, do not edit) ----
Const ATermPort = __ATERM_PORT__
Const ATermToken = "__ATERM_TOKEN__"

Function ATermEsc(ByVal s)
  Dim i, c, out
  s = CStr(s)
  out = ""
  For i = 1 To Len(s)
    c = AscW(Mid(s, i, 1))
    If c < 0 Then c = c + 65536
    If c = 92 Then
      out = out & "\\"
    ElseIf c >= 32 And c < 127 Then
      out = out & Chr(c)
    Else
      out = out & "\u" & Right("0000" & Hex(c), 4)
    End If
  Next
  ATermEsc = out
End Function

Function ATermUnesc(ByVal s)
  Dim i, n, out
  out = ""
  i = 1
  Do While i <= Len(s)
    n = Mid(s, i, 1)
    If n = "\" And i < Len(s) Then
      If Mid(s, i + 1, 1) = "u" And i + 5 <= Len(s) Then
        out = out & ChrW(CLng("&H" & Mid(s, i + 2, 4)))
        i = i + 6
      ElseIf Mid(s, i + 1, 1) = "\" Then
        out = out & "\"
        i = i + 2
      Else
        out = out & n
        i = i + 1
      End If
    Else
      out = out & n
      i = i + 1
    End If
  Loop
  ATermUnesc = out
End Function

Function ATermCall(ByVal method, ByVal win, ByVal arg)
  Dim names, i, http, body
  names = Array("MSXML2.ServerXMLHTTP.6.0", "MSXML2.ServerXMLHTTP.3.0", "WinHttp.WinHttpRequest.5.1", "MSXML2.XMLHTTP")
  Set http = Nothing
  For i = 0 To UBound(names)
    If http Is Nothing Then
      On Error Resume Next
      Set http = CreateObject(names(i))
      On Error GoTo 0
    End If
  Next
  If http Is Nothing Then Err.Raise vbObjectError + 1, "ATerm", "ATerm: cannot create HTTP request object"
  On Error Resume Next
  http.setProxy 1
  On Error GoTo 0
  http.Open "POST", "http://127.0.0.1:" & ATermPort & "/call", False
  http.setRequestHeader "X-ATerm-Token", ATermToken
  http.setRequestHeader "Content-Type", "text/plain"
  http.Send method & vbLf & CStr(win) & vbLf & ATermEsc(arg)
  body = ATermUnesc(http.responseText)
  If Left(body, 3) = "OK" & vbLf Then
    ATermCall = Mid(body, 4)
  ElseIf Left(body, 4) = "ERR" & vbLf Then
    Err.Raise vbObjectError + 1, "ATerm", Mid(body, 5)
  Else
    Err.Raise vbObjectError + 1, "ATerm", "ATerm: invalid response (" & http.status & ")"
  End If
End Function

Class ATermWindowClass
  Private m_id
  Public Sub Init(ByVal id)
    m_id = id
  End Sub
  Public Property Get Id()
    Id = CLng(ATermCall("win_id", m_id, ""))
  End Property
  Public Property Get BBSType()
    BBSType = CLng(ATermCall("win_bbs_type", m_id, ""))
  End Property
  Public Property Get FontSize()
    FontSize = CDbl(ATermCall("win_font_size", m_id, ""))
  End Property
  Public Property Let FontSize(ByVal v)
    ATermCall "win_set_font_size", m_id, CStr(v)
  End Property
  Public Property Get SessionName()
    SessionName = ATermCall("win_session_name", m_id, "")
  End Property
  Public Property Get HostAddress()
    HostAddress = ATermCall("win_host_address", m_id, "")
  End Property
  Public Property Get HostPort()
    HostPort = CLng(ATermCall("win_host_port", m_id, ""))
  End Property
  Public Property Get HostProtocol()
    HostProtocol = CLng(ATermCall("win_host_protocol", m_id, ""))
  End Property
  Public Function GetBuffer(ByVal nLine)
    GetBuffer = ATermCall("win_get_buffer", m_id, CStr(nLine))
  End Function
  Public Sub SendData(ByVal s)
    ATermCall "win_send_data", m_id, CStr(s)
  End Sub
  Public Sub SendConvertedData(ByVal s)
    ATermCall "win_send_converted_data", m_id, CStr(s)
  End Sub
  Public Function IsConnected()
    IsConnected = (ATermCall("win_is_connected", m_id, "") = "1")
  End Function
  Public Sub Reconnect()
    ATermCall "win_reconnect", m_id, ""
  End Sub
  Public Sub Disconnect()
    ATermCall "win_disconnect", m_id, ""
  End Sub
  Public Function GetCursorX()
    GetCursorX = CLng(ATermCall("win_cursor_x", m_id, ""))
  End Function
  Public Function GetCursorY()
    GetCursorY = CLng(ATermCall("win_cursor_y", m_id, ""))
  End Function
  Public Function GetSelectText()
    GetSelectText = ATermCall("win_get_select_text", m_id, "")
  End Function
End Class

Class ATermObjectClass
  Public Property Get CurrentWindow()
    Set CurrentWindow = ATermNewWindow(-1)
  End Property
  Public Property Get Count()
    Count = CLng(ATermCall("count", -1, ""))
  End Property
  Public Property Get StatusText()
    StatusText = ATermCall("status_get", -1, "")
  End Property
  Public Property Let StatusText(ByVal v)
    ATermCall "status_set", -1, CStr(v)
  End Property
  Public Function Windows(ByVal Id)
    Set Windows = ATermNewWindow(CLng(Id))
  End Function
  Public Function GetDir()
    GetDir = ATermCall("get_dir", -1, "")
  End Function
  Public Sub Delay(ByVal nMilliseconds)
    WScript.Sleep CLng(nMilliseconds)
  End Sub
End Class

Function ATermNewWindow(ByVal id)
  Dim w
  Set w = New ATermWindowClass
  w.Init id
  Set ATermNewWindow = w
End Function

Dim ATerm
Set ATerm = New ATermObjectClass
"#;

/// JScript 心跳驱动（追加在脚本末尾）：脚本定义了 ATerm_OnHeartbeat 则每秒调用一次。
const JS_DRIVER: &str = r#"// ---- ATerm heartbeat driver (injected by ATerm) ----
if (typeof ATerm_OnHeartbeat == "function") {
  while (true) {
    WScript.Sleep(1000);
    ATerm_OnHeartbeat();
  }
}
"#;

/// VBScript 心跳驱动（追加在脚本末尾）：脚本定义了 ATerm_OnHeartbeat 则每秒调用一次。
const VBS_DRIVER: &str = r#"' ---- ATerm heartbeat driver (injected by ATerm) ----
Dim ATermHBRef
Set ATermHBRef = Nothing
On Error Resume Next
Set ATermHBRef = GetRef("ATerm_OnHeartbeat")
On Error GoTo 0
If Not (ATermHBRef Is Nothing) Then
  Do
    WScript.Sleep 1000
    ATermHBRef
  Loop
End If
"#;

// ------------------------------------------------------------ 测试

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_run_base_is_fixed_dir() {
        let base = script_run_base();
        let name = base.file_name().unwrap_or_default().to_string_lossy().to_string();
        assert!(
            name == "script_run" || name == "aterm_script",
            "unexpected base dir: {}",
            base.display()
        );
        assert!(base.is_dir());
    }

    #[test]
    fn esc_roundtrip() {        for s in [
            "hello",
            "中文状态\\路径",
            "line1\nline2\r\n",
            "tab\there",
            "emoji 😀 结束",
            "",
        ] {
            let e = encode_esc(s);
            assert!(e.is_ascii(), "escaped must be ascii: {e}");
            assert!(!e.contains('\n'));
            assert_eq!(decode_esc(&e), s);
        }
    }

    #[test]
    fn vbs_prelude_after_option_explicit() {
        let src = b"Option Explicit\r\nDim x\r\nx = 1\r\n";
        let out = insert_after_option_explicit(src, b"PRELUDE");
        let s = String::from_utf8_lossy(&out).to_string();
        assert!(s.starts_with("Option Explicit\r\nPRELUDE\r\nDim x"), "{s}");
    }

    #[test]
    fn vbs_prelude_after_leading_comment() {
        let src = b"' comment\r\nOption Explicit\r\nDim x\r\n";
        let out = insert_after_option_explicit(src, b"PRELUDE");
        let s = String::from_utf8_lossy(&out).to_string();
        assert!(s.starts_with("' comment\r\nOption Explicit\r\nPRELUDE\r\nDim x"), "{s}");
    }

    #[test]
    fn vbs_prelude_no_option_explicit() {
        let out = insert_after_option_explicit(b"WScript.Echo 1\r\n", b"PRELUDE");
        let s = String::from_utf8_lossy(&out).to_string();
        assert!(s.starts_with("PRELUDE\r\nWScript.Echo 1"), "{s}");
    }

    #[test]
    fn wsf_inject_into_jobs() {
        let wsf = br#"<?xml version="1.0"?>
<package>
  <job id="main">
    <script language="VBScript">
      WScript.Echo "hi"
    </script>
  </job>
</package>"#;
        let out = inject_wsf(
            wsf,
            "<script language=\"JScript\" src=\"x.js\"></script>",
            "<script language=\"JScript\">drv</script>",
        )
        .unwrap();
        let s = String::from_utf8_lossy(&out).to_string();
        assert!(s.contains("<job id=\"main\"><script language=\"JScript\" src=\"x.js\"></script>"));
        assert!(s.contains("WScript.Echo \"hi\""));
        let drv_pos = s.find("<script language=\"JScript\">drv</script>").expect(&s);
        let close_pos = s.find("</job>").expect(&s);
        assert!(drv_pos < close_pos, "{s}");
    }

    #[test]
    fn wsf_no_job_errors() {
        assert!(inject_wsf(b"<package></package>", "<script/>", "<script/>").is_err());
    }

    // ---- 真实 WSH 端到端测试（需要系统有 cscript.exe） ----

    #[cfg(windows)]
    fn mock_server(
        token: String,
        log: Arc<Mutex<Vec<(String, String, String)>>>,
    ) -> (u16, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        std::thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let head_end = loop {
                            if let Some(p) = find_subslice(&buf, b"\r\n\r\n") {
                                break p + 4;
                            }
                            match stream.read(&mut tmp) {
                                Ok(0) => break 0,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                Err(_) => break 0,
                            }
                        };
                        if head_end == 0 {
                            continue;
                        }
                        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                        let mut len = 0usize;
                        let mut ok_token = false;
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                let k = k.trim().to_ascii_lowercase();
                                let v = v.trim();
                                if k == "content-length" {
                                    len = v.parse().unwrap_or(0);
                                }
                                if k == "x-aterm-token" && v == token {
                                    ok_token = true;
                                }
                            }
                        }
                        while buf.len() < head_end + len {
                            match stream.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                Err(_) => break,
                            }
                        }
                        let body =
                            String::from_utf8_lossy(&buf[head_end..(head_end + len).min(buf.len())])
                                .to_string();
                        let mut parts = body.splitn(3, '\n');
                        let method = parts.next().unwrap_or("").to_string();
                        let win = parts.next().unwrap_or("").to_string();
                        let arg = decode_esc(parts.next().unwrap_or(""));
                        if let Ok(mut l) = log.lock() {
                            l.push((method.clone(), win.clone(), arg.clone()));
                        }
                        let payload = if !ok_token {
                            "ERR\n\u{65e0}\u{6548}".to_string()
                        } else {
                            let r = match method.as_str() {
                                "count" => "2".to_string(),
                                "status_get" => "状态OK".to_string(),
                                "status_set" => String::new(),
                                "get_dir" => "C:\\ATerm".to_string(),
                                "win_id" => "0".to_string(),
                                "win_session_name" => "水木清华".to_string(),
                                "win_get_buffer" => format!("缓冲:{arg}"),
                                "win_font_size" => "16".to_string(),
                                "win_is_connected" => "1".to_string(),
                                "win_cursor_x" => "7".to_string(),
                                "win_cursor_y" => "3".to_string(),
                                "win_send_data" | "win_send_converted_data" => String::new(),
                                "win_get_select_text" => "选中的文字".to_string(),
                                "win_host_port" => "23".to_string(),
                                _ => String::new(),
                            };
                            format!("OK\n{}", encode_esc(&r))
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop)
    }

    #[cfg(windows)]
    fn run_wsh(dir: &Path, file: &Path) -> String {
        let cscript = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32").join("cscript.exe"))
            .unwrap_or_else(|| PathBuf::from("cscript.exe"));
        let out = Command::new(cscript)
            .arg("//nologo")
            .arg(file)
            .current_dir(dir)
            .output()
            .expect("spawn cscript");
        // cscript 重定向输出用系统 ANSI（GBK）编码
        let mut s = encoding_rs::GBK.decode(&out.stdout).0.to_string();
        s.push_str(&encoding_rs::GBK.decode(&out.stderr).0.to_string());
        s
    }

    #[cfg(windows)]
    fn e2e_bytes(ext: &str, raw: &[u8]) -> (String, Vec<(String, String, String)>) {
        let token = "testtoken123".to_string();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (port, stop) = mock_server(token.clone(), log.clone());
        let dir = std::env::temp_dir().join(format!(
            "aterm_script_test_{}_{}",
            std::process::id(),
            RUN_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let prelude = prelude_vbs(port, &token);
        let src = dir.join(format!("user.{ext}"));
        std::fs::write(&src, raw).unwrap();
        let (run_file, cleanup) = prepare_run(&dir, &src, ext, &prelude).unwrap();
        let out = run_wsh(&dir, &run_file);
        if let Some(c) = cleanup {
            let _ = std::fs::remove_file(c);
        }
        stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        let logged = log.lock().unwrap().clone();
        (out, logged)
    }

    #[cfg(windows)]
    fn e2e(ext: &str, body: &str) -> (String, Vec<(String, String, String)>) {
        let mut raw = vec![0xFF, 0xFE];
        for u in body.encode_utf16() {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        e2e_bytes(ext, &raw)
    }

    #[cfg(windows)]
    #[test]
    fn wsh_js_chinese_path() {
        // 脚本位于中文路径且为 UTF-8 无 BOM：生成的 WSF 引用中文路径需能正常解析
        let token = "testtoken123".to_string();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (port, stop) = mock_server(token.clone(), log.clone());
        let base = std::env::temp_dir().join(format!(
            "aterm_script_cn_{}_{}",
            std::process::id(),
            RUN_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let src_dir = base.join("中文目录");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("用户脚本.js");
        // 中文结果通过 StatusText 回传（HTTP 桥接用 ASCII 转义，不受控制台代码页影响）；
        // cscript 重定向输出在非中文系统会按 ANSI 代码页转码，不能用来校验中文。
        std::fs::write(
            &src,
            "ATerm.StatusText = \"中文路径=脚本执行完毕\";\nWScript.Echo(\"ok\");\n".as_bytes(),
        )
        .unwrap();
        let prelude = prelude_vbs(port, &token);
        let (run_file, cleanup) = prepare_run(&base, &src, "js", &prelude).unwrap();
        let out = run_wsh(&base, &run_file);
        if let Some(c) = cleanup {
            let _ = std::fs::remove_file(c);
        }
        stop.store(true, Ordering::SeqCst);
        let logged = log.lock().unwrap().clone();
        let _ = std::fs::remove_dir_all(&base);
        assert!(out.contains("ok"), "{out}");
        assert!(
            logged
                .iter()
                .any(|(m, _, a)| m == "status_set" && a == "中文路径=脚本执行完毕"),
            "{logged:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn wsh_js_utf8_no_bom() {
        // 无 BOM 的 UTF-8 中文脚本：WSH 默认按 ANSI 读会乱码，应自动转 UTF-16
        // 用字符串长度校验解码正确（6 个字符；按 ANSI 误读会得到 18 个字节），
        // 输出只断言 ASCII，避免非中文系统控制台代码页影响。
        let body = "ATerm.StatusText = \"脚本执行完毕\";\nWScript.Echo(\"len=\" + \"脚本执行完毕\".length);\n";
        let (out, log) = e2e_bytes("js", body.as_bytes());
        assert!(out.contains("len=6"), "{out}");
        assert!(
            log.iter().any(|(m, _, a)| m == "status_set" && a == "脚本执行完毕"),
            "{log:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn wsh_vbs_utf8_no_bom() {
        let body = "Option Explicit\r\nATerm.StatusText = \"脚本执行完毕\"\r\nWScript.Echo \"len=\" & Len(\"脚本执行完毕\")\r\n";
        let (out, log) = e2e_bytes("vbs", body.as_bytes());
        assert!(out.contains("len=6"), "{out}");
        assert!(
            log.iter().any(|(m, _, a)| m == "status_set" && a == "脚本执行完毕"),
            "{log:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn reader_captures_output() {
        let dir = std::env::temp_dir().join(format!("aterm_reader_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("e.vbs");
        std::fs::write(&p, "WScript.Echo \"hello\"\r\n").unwrap();
        let cscript = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32").join("cscript.exe"))
            .unwrap_or_else(|| PathBuf::from("cscript.exe"));
        let mut child = Command::new(cscript)
            .arg("//nologo")
            .arg(&p)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let err_buf = Arc::new(Mutex::new(Vec::new()));
        let r1 = spawn_reader(child.stdout.take(), out_buf.clone());
        let r2 = spawn_reader(child.stderr.take(), err_buf.clone());
        let st = child.wait().unwrap();
        r1.join().unwrap();
        r2.join().unwrap();
        let out = String::from_utf8_lossy(&out_buf.lock().unwrap()).to_string();
        assert!(st.success(), "{st:?}");
        assert!(out.contains("hello"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn wsh_js_heartbeat() {
        let body = "var n = 0;\nfunction ATerm_OnHeartbeat() {\n  n++;\n  WScript.Echo(\"hb\" + n + \":\" + ATerm.Count);\n  if (n == 2) WScript.Quit(0);\n}\n";
        let (out, log) = e2e("js", body);
        assert!(out.contains("hb1:2"), "{out}");
        assert!(out.contains("hb2:2"), "{out}");
        assert!(log.iter().filter(|(m, _, _)| m == "count").count() >= 2, "{log:?}");
    }

    #[cfg(windows)]
    #[test]
    fn wsh_vbs_heartbeat() {
        let body = "Option Explicit\r\nDim n\r\nn = 0\r\nSub ATerm_OnHeartbeat()\r\n  n = n + 1\r\n  WScript.Echo \"hb\" & n & \":\" & ATerm.Count\r\n  If n = 2 Then WScript.Quit 0\r\nEnd Sub\r\n";
        let (out, log) = e2e("vbs", body);
        assert!(out.contains("hb1:2"), "{out}");
        assert!(out.contains("hb2:2"), "{out}");
        assert!(log.iter().filter(|(m, _, _)| m == "count").count() >= 2, "{log:?}");
    }

    #[cfg(windows)]
    #[test]
    fn wsh_wsf_heartbeat_vbs_handler() {
        let body = r#"<?xml version="1.0"?>
<package>
<job id="main">
<script language="VBScript">
Dim n
n = 0
Function ATerm_OnHeartbeat()
  n = n + 1
  WScript.Echo "wsfhb" + CStr(n)
  If n = 2 Then WScript.Quit 0
End Function
</script>
</job>
</package>"#;
        let (out, _log) = e2e("wsf", body);
        assert!(out.contains("wsfhb1"), "{out}");
        assert!(out.contains("wsfhb2"), "{out}");
    }

    #[cfg(windows)]
    #[test]
    fn wsh_js_e2e() {
        let body = r#"
WScript.Echo("count=" + ATerm.Count);
WScript.Echo("connected=" + ATerm.CurrentWindow.IsConnected());
WScript.Echo("cursor=" + ATerm.CurrentWindow.GetCursorX() + "," + ATerm.CurrentWindow.GetCursorY());
ATerm.CurrentWindow.SendData("你好^C\\末尾");
ATerm.CurrentWindow.SendConvertedData("a^Cb");
ATerm.StatusText = "状态=" + ATerm.StatusText + "|win=" + ATerm.CurrentWindow.SessionName + "|buf=" + ATerm.CurrentWindow.GetBuffer(0) + "|sel=" + ATerm.CurrentWindow.GetSelectText() + "|dir=" + ATerm.GetDir();
ATerm.Delay(10);
"#;
        // 中文结果经 StatusText 回传（HTTP 桥接是 ASCII 转义，不受系统控制台代码页影响）
        let (out, log) = e2e("js", body);
        assert!(out.contains("count=2"), "{out}");
        assert!(out.contains("connected=true"), "{out}");
        assert!(out.contains("cursor=7,3"), "{out}");
        assert!(
            log.iter().any(|(m, _, a)| m == "status_set"
                && a == "状态=状态OK|win=水木清华|buf=缓冲:0|sel=选中的文字|dir=C:\\ATerm"),
            "{log:?}"
        );
        assert!(log.iter().any(|(m, _, a)| m == "win_send_data" && a == "你好^C\\末尾"), "{log:?}");
        assert!(log.iter().any(|(m, _, a)| m == "win_send_converted_data" && a == "a^Cb"), "{log:?}");
    }

    #[cfg(windows)]
    #[test]
    fn wsh_vbs_e2e() {
        let body = "Option Explicit\r\nWScript.Echo \"count=\" & ATerm.Count\r\nWScript.Echo \"connected=\" & CStr(ATerm.CurrentWindow.IsConnected())\r\nWScript.Echo \"cursor=\" & ATerm.CurrentWindow.GetCursorX() & \",\" & ATerm.CurrentWindow.GetCursorY()\r\nATerm.CurrentWindow.SendData \"中文\\测试\"\r\nATerm.StatusText = \"状态=\" & ATerm.StatusText & \"|win=\" & ATerm.CurrentWindow.SessionName & \"|buf=\" & ATerm.CurrentWindow.GetBuffer(1) & \"|sel=\" & ATerm.CurrentWindow.GetSelectText()\r\nATerm.Delay 10\r\n";
        let (out, log) = e2e("vbs", body);
        assert!(out.contains("count=2"), "{out}");
        assert!(out.contains("connected=True"), "{out}");
        assert!(out.contains("cursor=7,3"), "{out}");
        assert!(
            log.iter().any(|(m, _, a)| m == "status_set"
                && a == "状态=状态OK|win=水木清华|buf=缓冲:1|sel=选中的文字"),
            "{log:?}"
        );
        assert!(log.iter().any(|(m, _, a)| m == "win_send_data" && a == "中文\\测试"), "{log:?}");
    }

    #[cfg(windows)]
    #[test]
    fn wsh_wsf_e2e() {
        let body = r#"<?xml version="1.0"?>
<package>
<job id="main">
<script language="JScript">
WScript.Echo("js-count=" + ATerm.Count);
ATerm.StatusText = "js-buf=" + ATerm.CurrentWindow.GetBuffer(2);
</script>
<script language="VBScript">
WScript.Echo "vb-ok"
ATerm.StatusText = ATerm.StatusText &amp; "|vb-status=" &amp; ATerm.StatusText
</script>
</job>
</package>"#;
        let (out, log) = e2e("wsf", body);
        assert!(out.contains("js-count=2"), "{out}");
        assert!(out.contains("vb-ok"), "{out}");
        assert!(
            log.iter().any(|(m, _, a)| m == "status_set" && a == "js-buf=缓冲:2"),
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|(m, _, a)| m == "status_set" && a == "状态OK|vb-status=状态OK"),
            "{log:?}"
        );
    }
}
