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
/// 用户选择「暂不下载」：168 小时后再提醒。
const RETRY_ON_DECLINE: Duration = Duration::from_secs(168 * 60 * 60);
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
    /// 网络失败（含超时），24 小时后重试。
    Failed,
    /// 发现新版本。
    Found(Release),
}

pub type Slot = Arc<Mutex<Option<CheckResult>>>;

/// 状态机。只在 UI 线程访问，无需加锁。
pub struct UpdateChecker {
    phase: Phase,
    slot: Slot,
}

enum Phase {
    /// 等待到点检查。
    Waiting(Instant),
    /// 后台检查进行中。
    Checking,
    /// 发现新版本，等待用户决定（弹窗打开）。
    Prompt(Release),
    /// 用户已选择下载：本次运行不再检查。
    Accepted,
}

impl UpdateChecker {
    pub fn new() -> Self {
        Self::with_first_delay(FIRST_DELAY)
    }

    /// 供测试注入极短首次延迟，验证状态机流转。
    fn with_first_delay(d: Duration) -> Self {
        UpdateChecker {
            phase: Phase::Waiting(Instant::now() + d),
            slot: Arc::new(Mutex::new(None)),
        }
    }

    /// 每帧调用：推进状态机（只收结果与到点发检查，不直接弹窗）。
    pub fn tick(&mut self, ctx: &egui::Context, rt: &tokio::runtime::Handle) {
        // 1) 先收后台结果
        let result = self.slot.lock().ok().and_then(|mut g| g.take());
        if let Some(r) = result {
            self.phase = match r {
                CheckResult::UpToDate => Phase::Waiting(Instant::now() + RETRY_ON_ERROR),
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
            spawn_check(ctx, rt, self.slot.clone());
        }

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
        }
    }
}

fn spawn_check(ctx: &egui::Context, rt: &tokio::runtime::Handle, slot: Slot) {
    let ctx = ctx.clone();
    rt.spawn(async move {
        let res = tokio::task::spawn_blocking(fetch_release).await;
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
fn fetch_release() -> Result<Option<Release>, String> {
    let bytes = crate::imgprev::download(API_URL, MAX_BYTES)?;
    parse_release(&bytes, env!("CARGO_PKG_VERSION"))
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

    /// 手动验证真实 GitHub API 链路：cargo test live_github -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_github_api() {
        match fetch_release() {
            Ok(Some(rel)) => println!("LIVE OK: newer version {} -> {}", rel.version, rel.url),
            Ok(None) => println!("LIVE OK: up to date ({})", env!("CARGO_PKG_VERSION")),
            Err(e) => panic!("LIVE FAILED: {e}"),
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
        // 到点后进入 Checking（后台任务由测试 runtime 执行）；不应立刻弹窗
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
}
