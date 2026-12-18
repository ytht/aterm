//! 后台静默检查 GitHub Releases 新版本。
//!
//! 计时全部在内存里（不写配置）：每次启动都从「30 分钟后首次检查」重新开始。
//! 网络请求跑在 spawn_blocking + Slot 回传，不占 UI 线程、不影响 BBS 连接。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const API_URL: &str = "https://api.github.com/repos/ytht/aterm/releases/latest";
/// 用户选择下载时打开的 Releases 页面。
pub const DOWNLOAD_PAGE: &str = "https://github.com/ytht/aterm/releases";
/// 首次检查：启动 30 分钟后。
const FIRST_DELAY: Duration = Duration::from_secs(30 * 60);
/// 连接超时/失败：24 小时后再试。
const RETRY_ON_ERROR: Duration = Duration::from_secs(24 * 60 * 60);
/// 用户选择「暂不下载」：168 小时后再提醒。
const RETRY_ON_DECLINE: Duration = Duration::from_secs(168 * 60 * 60);

/// 代理连接参数（业务层明文；取自站点设置的第一条代理）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyInfo {
    pub host: String,
    pub port: u16,
    pub auth: bool,
    pub user: String,
    pub pass: String,
}

impl Default for ProxyInfo {
    fn default() -> Self {
        ProxyInfo {
            host: "127.0.0.1".into(),
            port: 7890,
            auth: false,
            user: String::new(),
            pass: String::new(),
        }
    }
}
/// API 响应上限（Release JSON 通常几 KB）。
const MAX_BYTES: usize = 512 * 1024;

/// 检查到的最新版本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    /// 优先 exe 资源直链，没有则回退到 Release 页面。
    pub url: String,
}

/// 检查结果（后台 → UI）。
#[derive(Debug, Clone)]
enum CheckResult {
    /// 已是最新或本地更新（不需要弹窗）。
    UpToDate,
    /// 网络失败（含超时，直连与代理回退均失败）。
    Failed,
    /// 发现新版本。
    Found(Release),
}

type Slot = Arc<Mutex<Option<CheckResult>>>;

/// 手动检查（关于窗口「检查更新」按钮）的 UI 状态。
/// 与后台自动检查隔离：手动检查必须把三种结果都明确反馈给用户。
#[derive(Debug, Clone)]
pub enum ManualState {
    Idle,
    Checking,
    UpToDate,
    Failed,
    Found(Release),
}

/// 状态机。只在 UI 线程访问，无需加锁。
pub struct UpdateChecker {
    phase: Phase,
    slot: Slot,
    /// 手动检查结果通道（与后台自动检查的 slot 分离）。
    manual_slot: Slot,
    manual_state: ManualState,
    /// 用户设置的第一条代理；None = 未设置，直连失败时尝试系统代理。
    proxy: Option<ProxyInfo>,
}

#[derive(Debug)]
enum Phase {
    /// 等待到点检查。
    Waiting(Instant),
    /// 后台检查进行中（直连失败时内部自动回落用户代理/系统代理）。
    Checking,
    /// 发现新版本，等待用户决定（弹窗打开）。
    Prompt(Release),
    /// 用户已选择下载：本次运行不再检查。
    Accepted,
}

impl UpdateChecker {
    /// 未设置用户代理（仅测试用）。
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_proxy(None)
    }

    /// App 注入站点设置里的第一条代理；未设置传 None。
    pub fn with_proxy(proxy: Option<ProxyInfo>) -> Self {
        Self::with_first_delay_and_proxy(FIRST_DELAY, proxy)
    }

    /// 供测试注入极短首次延迟，验证状态机流转。
    #[cfg(test)]
    fn with_first_delay(d: Duration) -> Self {
        Self::with_first_delay_and_proxy(d, None)
    }

    fn with_first_delay_and_proxy(d: Duration, proxy: Option<ProxyInfo>) -> Self {
        UpdateChecker {
            phase: Phase::Waiting(Instant::now() + d),
            slot: Arc::new(Mutex::new(None)),
            manual_slot: Arc::new(Mutex::new(None)),
            manual_state: ManualState::Idle,
            proxy,
        }
    }

    /// 每帧调用：推进状态机（只收结果与到点发检查，不直接弹窗）。
    pub fn tick(&mut self, ctx: &egui::Context, rt: &tokio::runtime::Handle) {
        // 收手动检查结果（独立于后台自动检查）
        let manual = self.manual_slot.lock().ok().and_then(|mut g| g.take());
        if let Some(r) = manual {
            self.manual_state = match r {
                CheckResult::UpToDate => ManualState::UpToDate,
                CheckResult::Failed => ManualState::Failed,
                CheckResult::Found(rel) => ManualState::Found(rel),
            };
        }

        // 1) 先收后台结果
        let result = self.slot.lock().ok().and_then(|mut g| g.take());
        if let Some(r) = result {
            self.phase = match r {
                CheckResult::UpToDate => Phase::Waiting(Instant::now() + RETRY_ON_ERROR),
                // 直连与代理回退都失败 → 24 小时后再试
                CheckResult::Failed => Phase::Waiting(Instant::now() + RETRY_ON_ERROR),
                CheckResult::Found(rel) => Phase::Prompt(rel),
            };
        }

        // 2) 到点则启动后台检查
        let due = match &self.phase {
            Phase::Waiting(t) => Some(*t),
            _ => None,
        };
        if let Some(t) = due
            && Instant::now() >= t
        {
            self.phase = Phase::Checking;
            spawn_check(ctx, rt, self.slot.clone(), self.proxy.clone());
        }
    }

    /// 关于窗口点「检查更新」：立即发起检查（直连失败自动回落代理），结果走手动通道。
    /// 每次点击都会覆盖上一次结果。
    pub fn check_manual(&mut self, ctx: &egui::Context, rt: &tokio::runtime::Handle) {
        if let Ok(mut g) = self.manual_slot.lock() {
            *g = None;
        }
        self.manual_state = ManualState::Checking;
        spawn_check(ctx, rt, self.manual_slot.clone(), self.proxy.clone());
    }

    /// 手动检查当前状态（对话框绘制用）。
    pub fn manual_state(&self) -> &ManualState {
        &self.manual_state
    }

    /// 手动检查发现新版本：转入标准提示态，复用「发现新版本」对话框的下载/暂不下载逻辑。
    pub fn manual_to_prompt(&mut self) {
        if let ManualState::Found(rel) = std::mem::replace(&mut self.manual_state, ManualState::Idle) {
            self.phase = Phase::Prompt(rel);
        }
    }

    /// 关闭手动检查对话框：回到空闲。
    pub fn reset_manual(&mut self) {
        self.manual_state = ManualState::Idle;
    }

    /// 当前有版本待用户确认（UI 在空闲时打开提示框）。
    pub fn should_prompt(&self) -> bool {
        matches!(self.phase, Phase::Prompt(_))
    }

    /// 用户点了「下载」：打开浏览器后本次运行不再检查。
    pub fn accept(&mut self) {
        self.phase = Phase::Accepted;
    }

    /// 用户点了「暂不下载」或关闭弹窗：168 小时后再提醒。
    pub fn decline(&mut self) {
        self.phase = Phase::Waiting(Instant::now() + RETRY_ON_DECLINE);
    }

    /// 当前正在提示的版本（对话框绘制用）。
    pub fn pending(&self) -> Option<&Release> {
        match &self.phase {
            Phase::Prompt(r) => Some(r),
            _ => None,
        }
    }

    /// 供测试注入状态：直接进入提示态。
    #[cfg(test)]
    fn force_prompt(rel: Release) -> Self {
        UpdateChecker {
            phase: Phase::Prompt(rel),
            slot: Arc::new(Mutex::new(None)),
            manual_slot: Arc::new(Mutex::new(None)),
            manual_state: ManualState::Idle,
            proxy: None,
        }
    }
}

fn spawn_check(
    ctx: &egui::Context,
    rt: &tokio::runtime::Handle,
    slot: Slot,
    proxy: Option<ProxyInfo>,
) {
    let ctx = ctx.clone();
    rt.spawn(async move {
        let res = tokio::task::spawn_blocking(move || fetch_release_auto(proxy.as_ref())).await;
        let result = match res {
            Ok(Ok(Some(rel))) => CheckResult::Found(rel),
            Ok(Ok(None)) => CheckResult::UpToDate,
            Ok(Err(_)) | Err(_) => CheckResult::Failed,
        };
        if let Ok(mut g) = slot.lock() {
            *g = Some(result);
        }
        ctx.request_repaint();
    });
}

/// 拉取 Release 信息。返回 Ok(None) 表示已是最新；Err 表示失败/超时。
/// 先直连；失败时用用户设置的第一条代理重试，未设置代理则尝试系统代理。
fn fetch_release_auto(proxy: Option<&ProxyInfo>) -> Result<Option<Release>, String> {
    let local = env!("CARGO_PKG_VERSION");
    let direct_err = match crate::imgprev::download(API_URL, MAX_BYTES)
        .and_then(|b| parse_release(&b, local))
    {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    let retry = if let Some(p) = proxy {
        let proxy_url = format!("socks5h://{}:{}", p.host, p.port);
        let cred = if p.auth && (!p.user.is_empty() || !p.pass.is_empty()) {
            Some((p.user.as_str(), p.pass.as_str()))
        } else {
            None
        };
        curl_download(API_URL, MAX_BYTES, &proxy_url, cred)
    } else if let Some(sp) = system_proxy() {
        let (proxy_url, cred) = split_proxy_credentials(&sp);
        curl_download(
            API_URL,
            MAX_BYTES,
            &proxy_url,
            cred.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
        )
    } else {
        return Err(direct_err);
    };
    match retry.and_then(|b| parse_release(&b, local)) {
        Ok(v) => Ok(v),
        Err(e) => Err(format!("{direct_err}; 代理重试失败：{e}")),
    }
}

/// 系统代理：优先环境变量（HTTPS_PROXY/ALL_PROXY 等），其次 Windows 系统代理设置。
fn system_proxy() -> Option<String> {
    for k in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        if let Ok(v) = std::env::var(k) {
            let v = v.trim();
            if !v.is_empty() {
                return Some(normalize_proxy_url(v));
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(p) = wininet_proxy() {
            return Some(p);
        }
    }
    None
}

/// 读 Windows 系统代理（WinINET 注册表：ProxyEnable + ProxyServer）。
#[cfg(windows)]
fn wininet_proxy() -> Option<String> {
    use std::process::Command;
    let mut cmd = Command::new("reg");
    cmd.args([
        "query",
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
    ]);
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut enabled = false;
    let mut server = String::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 3 && cols[0].eq_ignore_ascii_case("ProxyEnable") {
            let v = cols[2].trim_start_matches("0x").trim_start_matches("0X");
            enabled = u32::from_str_radix(v, 16).map(|n| n != 0).unwrap_or(false);
        } else if cols.len() >= 3 && cols[0].eq_ignore_ascii_case("ProxyServer") {
            server = cols[2..].join(" ");
        }
    }
    if !enabled || server.trim().is_empty() {
        return None;
    }
    let picked = pick_proxy_server(&server)?;
    Some(normalize_proxy_url(&picked))
}

/// 解析系统代理值：`host:port` 或 `http=h:p;https=h:p`（https 优先）。
fn pick_proxy_server(raw: &str) -> Option<String> {
    let mut first: Option<String> = None;
    for part in raw.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => ("", part),
        };
        if v.is_empty() {
            continue;
        }
        if k.eq_ignore_ascii_case("https") {
            return Some(v.to_string());
        }
        if k.eq_ignore_ascii_case("socks") && !v.contains("://") {
            return Some(format!("socks5h://{v}"));
        }
        if first.is_none() {
            first = Some(v.to_string());
        }
    }
    first
}

/// 无协议前缀时补 http://（系统代理一般是 HTTP 代理）。
fn normalize_proxy_url(v: &str) -> String {
    let v = v.trim();
    if v.contains("://") {
        v.to_string()
    } else {
        format!("http://{v}")
    }
}

/// 从代理 URL 中拆出 user:pass，返回 (去掉凭据的 URL, 凭据)，避免密码进入命令行。
fn split_proxy_credentials(url: &str) -> (String, Option<(String, String)>) {
    let Some((scheme, rest)) = url.split_once("://") else {
        return (url.to_string(), None);
    };
    let Some((auth, hostpart)) = rest.rsplit_once('@') else {
        return (url.to_string(), None);
    };
    let (u, p) = auth.split_once(':').unwrap_or((auth, ""));
    (
        format!("{scheme}://{hostpart}"),
        Some((u.to_string(), p.to_string())),
    )
}

/// curl 配置文件双引号字符串转义。
fn curl_quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 用系统 curl 经代理下载。socks5h = 域名由代理端解析（避免本地 DNS 污染）。
/// 代理认证经 stdin 配置（-K -）传入，避免密码出现在进程命令行；
/// CREATE_NO_WINDOW 避免 GUI 程序闪黑窗。
fn curl_download(
    url: &str,
    limit: usize,
    proxy_url: &str,
    cred: Option<(&str, &str)>,
) -> Result<Vec<u8>, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "-f",
        "-L",
        "--max-time",
        "20",
        "-H",
        "User-Agent: ATerm",
        "--proxy",
        proxy_url,
    ]);
    let cfg = cred.map(|(u, p)| format!("proxy-user = \"{}\"\n", curl_quote(&format!("{u}:{p}"))));
    if cfg.is_some() {
        cmd.args(["-K", "-"]);
    }
    cmd.arg(url);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(if cfg.is_some() { Stdio::piped() } else { Stdio::null() });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("curl 启动失败：{e}"))?;
    if let Some(cfg) = cfg
        && let Some(mut si) = child.stdin.take()
    {
        let _ = si.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("curl 执行失败：{e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { "curl 请求失败".into() } else { err });
    }
    if out.stdout.len() > limit {
        return Err("内容超过大小上限".into());
    }
    Ok(out.stdout)
}

/// 从 GitHub Releases API 的 JSON 解析出更新信息（纯函数，便于测试）。
/// Ok(None) = 本地已是最新。
fn parse_release(bytes: &[u8], local: &str) -> Result<Option<Release>, String> {
    let json: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if tag.is_empty() {
        return Err("Release 缺少 tag_name".into());
    }
    if !version_newer(tag, local) {
        return Ok(None);
    }
    // 优先 exe 资源直链；否则回退到 Release 页面
    let mut url = json
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://github.com/ytht/aterm/releases")
        .to_string();
    if let Some(assets) = json.get("assets").and_then(|v| v.as_array()) {
        for a in assets {
            let name = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name.to_ascii_lowercase().ends_with(".exe") {
                if let Some(u) = a.get("browser_download_url").and_then(|v| v.as_str()) {
                    url = u.to_string();
                    break;
                }
            }
        }
    }
    Ok(Some(Release { version: tag.trim_start_matches('v').to_string(), url }))
}

/// 比较版本号：只取点分数字段（忽略 v 前缀、预发布后缀）。
/// 解析失败视为不更新，避免误报。
pub fn version_newer(remote: &str, local: &str) -> bool {
    let parse = |s: &str| -> Option<(u64, u64, u64)> {
        let s = s.trim().trim_start_matches('v').trim_start_matches('V');
        let core = s.split(['-', '+']).next().unwrap_or("");
        let mut it = core.split('.');
        let a = it.next()?.parse().ok()?;
        let b = it.next().unwrap_or("0").parse().ok()?;
        let c = it.next().unwrap_or("0").parse().ok()?;
        Some((a, b, c))
    };
    match (parse(remote), parse(local)) {
        (Some(r), Some(l)) => r > l,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(version_newer("v0.4.1", "0.4.0"));
        assert!(version_newer("0.5.0", "0.4.9"));
        assert!(version_newer("1.0.0", "0.9.9"));
        assert!(!version_newer("v0.4.0", "0.4.0"));
        assert!(!version_newer("0.3.9", "0.4.0"));
        assert!(!version_newer("bad", "0.4.0"));
        assert!(!version_newer("v0.4.0-beta", "0.4.0"));
    }

    #[test]
    fn prompt_state_and_decline_cycle() {
        let ctx = egui::Context::default();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut c = UpdateChecker::force_prompt(Release {
            version: "0.4.1".into(),
            url: "https://example.com/x.exe".into(),
        });
        assert!(c.should_prompt());
        c.tick(&ctx, rt.handle());
        assert!(c.should_prompt());
        c.decline();
        assert!(!c.should_prompt());
    }

    /// 手动验证真实 GitHub API 链路（直连失败自动回落代理）：
    /// cargo test live_github -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_github_api() {
        match fetch_release_auto(None) {
            Ok(Some(rel)) => println!("LIVE OK: newer version {} -> {}", rel.version, rel.url),
            Ok(None) => println!("LIVE OK: up to date ({})", env!("CARGO_PKG_VERSION")),
            Err(e) => panic!("LIVE FAILED: {e}"),
        }
    }

    /// 手动验证代理链路：cargo test live_proxy -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_proxy_api() {
        let res = curl_download(API_URL, MAX_BYTES, "socks5h://127.0.0.1:7890", None)
            .and_then(|b| parse_release(&b, env!("CARGO_PKG_VERSION")));
        match res {
            Ok(Some(rel)) => println!("LIVE PROXY OK: newer version {} -> {}", rel.version, rel.url),
            Ok(None) => println!("LIVE PROXY OK: up to date ({})", env!("CARGO_PKG_VERSION")),
            Err(e) => panic!("LIVE PROXY FAILED: {e}"),
        }
    }

    #[test]
    fn parse_release_prefers_exe_asset() {
        let json = r#"{"tag_name":"v0.5.0","html_url":"https://github.com/ytht/aterm/releases/tag/v0.5.0","assets":[{"name":"source.zip","browser_download_url":"https://x/source.zip"},{"name":"aterm-v0.5.0-windows-x64.exe","browser_download_url":"https://x/aterm.exe"}]}"#;
        let rel = parse_release(json.as_bytes(), "0.4.0").unwrap().unwrap();
        assert_eq!(rel.version, "0.5.0");
        assert_eq!(rel.url, "https://x/aterm.exe");
    }

    #[test]
    fn parse_release_up_to_date_and_no_exe() {
        let json = r#"{"tag_name":"v0.4.0","html_url":"https://github.com/ytht/aterm/releases/tag/v0.4.0","assets":[]}"#;
        assert!(parse_release(json.as_bytes(), "0.4.0").unwrap().is_none());
        let json2 = r#"{"tag_name":"v0.5.0","html_url":"https://github.com/ytht/aterm/releases/tag/v0.5.0","assets":[]}"#;
        let rel = parse_release(json2.as_bytes(), "0.4.0").unwrap().unwrap();
        assert_eq!(rel.url, "https://github.com/ytht/aterm/releases/tag/v0.5.0");
    }

    #[test]
    fn first_tick_waits_then_switches_to_checking() {
        use std::thread::sleep;
        let ctx = egui::Context::default();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut c = UpdateChecker::with_first_delay(Duration::from_millis(1));
        assert!(matches!(c.phase, Phase::Waiting(_)));
        sleep(Duration::from_millis(5));
        c.tick(&ctx, rt.handle());
        // 到点后进入 Checking（后台任务由测试 runtime 执行）
        assert!(matches!(c.phase, Phase::Checking));
        assert!(!c.should_prompt());
    }

    #[test]
    fn decline_reschedules_and_accept_stops() {
        let mut c = UpdateChecker::new();
        c.decline();
        assert!(matches!(c.phase, Phase::Waiting(_)));
        c.accept();
        assert!(matches!(c.phase, Phase::Accepted));
    }

    /// 检查失败（直连与代理回退都失败）→ 24 小时后再试。
    #[test]
    fn failure_reschedules_24h() {
        let mut c = UpdateChecker::new();
        {
            let mut g = c.slot.lock().unwrap();
            *g = Some(CheckResult::Failed);
        }
        c.tick(
            &egui::Context::default(),
            &tokio::runtime::Builder::new_current_thread().build().unwrap().handle(),
        );
        match c.phase {
            Phase::Waiting(due) => {
                let left = due.duration_since(Instant::now());
                assert!(left > RETRY_ON_ERROR - Duration::from_secs(1) && left <= RETRY_ON_ERROR);
            }
            other => panic!("期望 Waiting，实际 {other:?}"),
        }
    }

    /// 系统代理值解析与凭据拆分（纯函数）。
    #[test]
    fn proxy_helpers() {
        assert_eq!(pick_proxy_server("127.0.0.1:7890").as_deref(), Some("127.0.0.1:7890"));
        assert_eq!(
            pick_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443").as_deref(),
            Some("127.0.0.1:8443")
        );
        assert_eq!(pick_proxy_server("http=127.0.0.1:8080").as_deref(), Some("127.0.0.1:8080"));
        assert_eq!(pick_proxy_server("").as_deref(), None);
        assert_eq!(normalize_proxy_url("127.0.0.1:7890"), "http://127.0.0.1:7890");
        assert_eq!(normalize_proxy_url("socks5h://127.0.0.1:7890"), "socks5h://127.0.0.1:7890");
        assert_eq!(
            split_proxy_credentials("http://u:p@127.0.0.1:3128"),
            ("http://127.0.0.1:3128".to_string(), Some(("u".to_string(), "p".to_string())))
        );
        assert_eq!(
            split_proxy_credentials("http://127.0.0.1:3128"),
            ("http://127.0.0.1:3128".to_string(), None)
        );
        assert_eq!(curl_quote("a\"b\\c"), "a\\\"b\\\\c");
    }

    #[test]
    fn default_proxy_is_loopback_socks5() {
        let p = ProxyInfo::default();
        assert_eq!(p.host, "127.0.0.1");
        assert_eq!(p.port, 7890);
        assert!(!p.auth && p.user.is_empty() && p.pass.is_empty());
    }

    /// 手动检查三态：成功且有新版 → Found；成功且已最新 → UpToDate；失败 → Failed。
    #[test]
    fn manual_check_result_mapping() {
        let ctx = egui::Context::default();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let rel = Release { version: "9.9.9".into(), url: "https://x/y.exe".into() };

        let mut c = UpdateChecker::new();
        *c.manual_slot.lock().unwrap() = Some(CheckResult::Found(rel.clone()));
        c.tick(&ctx, rt.handle());
        assert!(matches!(c.manual_state(), ManualState::Found(r) if r.version == "9.9.9"));

        let mut c = UpdateChecker::new();
        *c.manual_slot.lock().unwrap() = Some(CheckResult::UpToDate);
        c.tick(&ctx, rt.handle());
        assert!(matches!(c.manual_state(), ManualState::UpToDate));

        let mut c = UpdateChecker::new();
        *c.manual_slot.lock().unwrap() = Some(CheckResult::Failed);
        c.tick(&ctx, rt.handle());
        assert!(matches!(c.manual_state(), ManualState::Failed));
    }

    /// 手动检查发现新版后转标准提示态，可被 pending() 读取并走下载流程。
    #[test]
    fn manual_found_transfers_to_prompt() {
        let mut c = UpdateChecker::new();
        c.manual_state = ManualState::Found(Release {
            version: "0.5.0".into(),
            url: "https://x/y.exe".into(),
        });
        assert!(!c.should_prompt());
        c.manual_to_prompt();
        assert!(c.should_prompt());
        assert_eq!(c.pending().unwrap().version, "0.5.0");
        assert!(matches!(c.manual_state(), ManualState::Idle));
    }
}
