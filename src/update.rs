//! 后台静默检查 GitHub Releases 新版本。
//!
//! 计时全部在内存里（不写配置）：每次启动都从「30 分钟后首次检查」重新开始。
//! 网络请求跑在 spawn_blocking + Slot 回传，不占 UI 线程、不影响 BBS 连接。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const API_URL: &str = "https://api.github.com/repos/ytht/aterm/releases/latest";
/// 首次检查：启动 30 分钟后。
const FIRST_DELAY: Duration = Duration::from_secs(30 * 60);
/// 连接超时/失败：24 小时后再试。
const RETRY_ON_ERROR: Duration = Duration::from_secs(24 * 60 * 60);
/// 直连失败后：5 分钟用代理再试一次。
const RETRY_VIA_PROXY: Duration = Duration::from_secs(5 * 60);
/// 用户选择「暂不下载」：168 小时后再提醒。
const RETRY_ON_DECLINE: Duration = Duration::from_secs(168 * 60 * 60);

/// 代理连接参数（业务层明文；取自站点设置的第一个代理，未设置则用内置默认）。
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
    /// 网络失败（含超时）；via_proxy 标记本次是否走代理，决定下一步间隔。
    Failed { via_proxy: bool },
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
    /// 代理参数（App 从站点设置注入；未设置时用内置默认）。
    proxy: ProxyInfo,
}

#[derive(Debug)]
enum Phase {
    /// 等待到点检查；bool = 下次检查是否走代理。
    Waiting(Instant, bool),
    /// 后台检查进行中；bool = 本次是否走代理（仅测试断言用）。
    Checking(#[allow(dead_code)] bool),
    /// 发现新版本，等待用户决定（弹窗打开）。
    Prompt(Release),
    /// 用户已选择下载：本次运行不再检查。
    Accepted,
}

impl UpdateChecker {
    /// 用默认代理（socks5h 127.0.0.1:7890）构造（仅测试用）。
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_proxy(ProxyInfo::default())
    }

    /// App 注入站点设置里的第一个代理（未设置时传默认）。
    pub fn with_proxy(proxy: ProxyInfo) -> Self {
        Self::with_first_delay_and_proxy(FIRST_DELAY, proxy)
    }

    /// 供测试注入极短首次延迟，验证状态机流转。
    #[cfg(test)]
    fn with_first_delay(d: Duration) -> Self {
        Self::with_first_delay_and_proxy(d, ProxyInfo::default())
    }

    fn with_first_delay_and_proxy(d: Duration, proxy: ProxyInfo) -> Self {
        UpdateChecker {
            phase: Phase::Waiting(Instant::now() + d, false),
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
                CheckResult::Failed { .. } => ManualState::Failed,
                CheckResult::Found(rel) => ManualState::Found(rel),
            };
        }

        // 1) 先收后台结果
        let result = self.slot.lock().ok().and_then(|mut g| g.take());
        if let Some(r) = result {
            self.phase = match r {
                CheckResult::UpToDate => Phase::Waiting(Instant::now() + RETRY_ON_ERROR, false),
                // 直连失败 → 5 分钟后走代理重试一次；代理也失败 → 回 24 小时常规。
                CheckResult::Failed { via_proxy } => {
                    let (delay, next_proxy) = if via_proxy {
                        (RETRY_ON_ERROR, false)
                    } else {
                        (RETRY_VIA_PROXY, true)
                    };
                    Phase::Waiting(Instant::now() + delay, next_proxy)
                }
                CheckResult::Found(rel) => Phase::Prompt(rel),
            };
        }

        // 2) 到点则启动后台检查
        let due = match &self.phase {
            Phase::Waiting(t, via_proxy) => Some((*t, *via_proxy)),
            _ => None,
        };
        if let Some((t, via_proxy)) = due
            && Instant::now() >= t
        {
            self.phase = Phase::Checking(via_proxy);
            spawn_check(ctx, rt, self.slot.clone(), via_proxy, self.proxy.clone());
        }

    }

    /// 关于窗口点「检查更新」：立即发起一次直连检查，结果走手动通道。
    /// 每次点击都会覆盖上一次结果。
    pub fn check_manual(&mut self, ctx: &egui::Context, rt: &tokio::runtime::Handle) {
        if let Ok(mut g) = self.manual_slot.lock() {
            *g = None;
        }
        self.manual_state = ManualState::Checking;
        spawn_check(ctx, rt, self.manual_slot.clone(), false, self.proxy.clone());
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
        self.phase = Phase::Waiting(Instant::now() + RETRY_ON_DECLINE, false);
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
            proxy: ProxyInfo::default(),
        }
    }
}

fn spawn_check(
    ctx: &egui::Context,
    rt: &tokio::runtime::Handle,
    slot: Slot,
    via_proxy: bool,
    proxy: ProxyInfo,
) {
    let ctx = ctx.clone();
    rt.spawn(async move {
        let res = tokio::task::spawn_blocking(move || fetch_release(via_proxy, &proxy)).await;
        let result = match res {
            Ok(Ok(Some(rel))) => CheckResult::Found(rel),
            Ok(Ok(None)) => CheckResult::UpToDate,
            Ok(Err(_)) | Err(_) => CheckResult::Failed { via_proxy },
        };
        if let Ok(mut g) = slot.lock() {
            *g = Some(result);
        }
        ctx.request_repaint();
    });
}

/// 拉取 Release 信息。返回 Ok(None) 表示已是最新；Err 表示失败/超时。
/// via_proxy=true 时用系统 curl 走 SOCKS5 代理（WinHTTP 无法指定 SOCKS5）。
fn fetch_release(via_proxy: bool, proxy: &ProxyInfo) -> Result<Option<Release>, String> {
    let bytes = if via_proxy {
        curl_download(API_URL, MAX_BYTES, proxy)?
    } else {
        crate::imgprev::download(API_URL, MAX_BYTES)?
    };
    parse_release(&bytes, env!("CARGO_PKG_VERSION"))
}

/// 用系统 curl 经 SOCKS5 代理下载。socks5h = 域名由代理端解析（避免本地 DNS 污染）。
/// 代理认证经 --proxy-user 传入（curl 会处理转义）；CREATE_NO_WINDOW 避免 GUI 程序闪黑窗。
fn curl_download(url: &str, limit: usize, proxy: &ProxyInfo) -> Result<Vec<u8>, String> {
    use std::process::Command;

    let server = format!("socks5h://{}:{}", proxy.host, proxy.port);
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
        &server,
    ]);
    if proxy.auth {
        cmd.arg("--proxy-user").arg(format!("{}:{}", proxy.user, proxy.pass));
    }
    cmd.arg(url);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd.output().map_err(|e| format!("curl 启动失败：{e}"))?;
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

    /// 手动验证真实 GitHub API 链路（直连）：cargo test live_github -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_github_api() {
        match fetch_release(false, &ProxyInfo::default()) {
            Ok(Some(rel)) => println!("LIVE OK: newer version {} -> {}", rel.version, rel.url),
            Ok(None) => println!("LIVE OK: up to date ({})", env!("CARGO_PKG_VERSION")),
            Err(e) => panic!("LIVE FAILED: {e}"),
        }
    }

    /// 手动验证代理链路：cargo test live_proxy -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_proxy_api() {
        match fetch_release(true, &ProxyInfo::default()) {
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
        assert!(matches!(c.phase, Phase::Waiting(_, false)));
        sleep(Duration::from_millis(5));
        c.tick(&ctx, rt.handle());
        // 到点后进入 Checking（后台任务由测试 runtime 执行）；首次为直连
        assert!(matches!(c.phase, Phase::Checking(false)));
        assert!(!c.should_prompt());
    }

    #[test]
    fn decline_reschedules_and_accept_stops() {
        let mut c = UpdateChecker::new();
        c.decline();
        assert!(matches!(c.phase, Phase::Waiting(_, false)));
        c.accept();
        assert!(matches!(c.phase, Phase::Accepted));
    }

    /// 直连失败 → 5 分钟后代理重试（不直接 24h）；代理再失败 → 回 24h 常规。
    #[test]
    fn failure_retry_chain() {
        let mut c = UpdateChecker::new();
        // 模拟直连检查失败
        {
            let mut g = c.slot.lock().unwrap();
            *g = Some(CheckResult::Failed { via_proxy: false });
        }
        c.tick(&egui::Context::default(), &tokio::runtime::Builder::new_current_thread().build().unwrap().handle());
        match c.phase {
            Phase::Waiting(due, next_proxy) => {
                assert!(next_proxy, "直连失败后应安排代理重试");
                let left = due.duration_since(Instant::now());
                assert!(left > RETRY_VIA_PROXY - Duration::from_secs(1) && left <= RETRY_VIA_PROXY);
            }
            other => panic!("期望 Waiting，实际 {other:?}"),
        }
        // 代理也失败 → 回 24h 常规（下次直连）
        {
            let mut g = c.slot.lock().unwrap();
            *g = Some(CheckResult::Failed { via_proxy: true });
        }
        c.tick(&egui::Context::default(), &tokio::runtime::Builder::new_current_thread().build().unwrap().handle());
        match c.phase {
            Phase::Waiting(due, next_proxy) => {
                assert!(!next_proxy, "代理失败后应恢复直连常规");
                let left = due.duration_since(Instant::now());
                assert!(left > RETRY_ON_ERROR - Duration::from_secs(1) && left <= RETRY_ON_ERROR);
            }
            other => panic!("期望 Waiting，实际 {other:?}"),
        }
    }

    /// 到点时按 next_proxy 标记决定是否用代理发起检查。
    #[test]
    fn proxy_flag_drives_check_mode() {
        use std::thread::sleep;
        let ctx = egui::Context::default();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut c = UpdateChecker::with_first_delay(Duration::from_millis(1));
        // 手动把下次检查标成走代理
        c.phase = Phase::Waiting(Instant::now(), true);
        sleep(Duration::from_millis(2));
        c.tick(&ctx, rt.handle());
        assert!(matches!(c.phase, Phase::Checking(true)));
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
        *c.manual_slot.lock().unwrap() = Some(CheckResult::Failed { via_proxy: false });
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
