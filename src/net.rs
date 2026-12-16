//! 传输与会话层：Telnet / SSH + SOCKS5 代理 + GBK/Big5/UTF-8 增量解码 + 心跳 + 自动登录。
//!
//! 每个会话一个 tokio 后台任务：
//!   socket → IAC 协商 / SSH 通道 → 解码成字符 → 写入 Arc<Mutex<Term>>
//!   UI 键盘/粘贴 → Cmd::Bytes → 编码后的字节 → socket
//! UI 线程通过 Conn::poll 收事件，通过 Conn::term 读屏幕。

use crate::config::{self, CharEncoding, Proxy, Site, codec_for, encode_macro};
use crate::term::Term;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// Telnet 选项号。
pub mod opt {
    pub const ECHO: u8 = 1;
    pub const SGA: u8 = 3;
    pub const STATUS: u8 = 5;
    pub const TTYPE: u8 = 24;
    pub const NAWS: u8 = 31;
    pub const NEW_ENVIRON: u8 = 39;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    Negotiating,
    Connected,
    Closed,
    Failed,
}

impl Phase {
    /// 仅测试用：校验各阶段中文标签。
    #[cfg(test)]
    pub fn label(self) -> &'static str {
        match self {
            Phase::Connecting => "连接中",
            Phase::Negotiating => "协商中",
            Phase::Connected => "已连接",
            Phase::Closed => "已断开",
            Phase::Failed => "失败",
        }
    }
    pub fn alive(self) -> bool {
        matches!(
            self,
            Phase::Connecting | Phase::Negotiating | Phase::Connected
        )
    }
}

#[derive(Debug, Clone)]
pub struct Status {
    pub phase: Phase,
    pub msg: String,
}

pub enum Cmd {
    /// 键盘/粘贴产生的原始字节（已按站点编码转换）
    Bytes(Vec<u8>),
    /// 带延时的分段发送（宏中的 ~N 延时）
    Segments(Vec<crate::config::Segment>),
    /// 运行时切换解码编码（立即生效于当前连接）
    SetEncoding(CharEncoding),
    Close,
}

pub enum UiMsg {
    Bell,
    Note(String),
}

/// 长驻 tokio runtime 句柄别名。
pub type SpawnCtx = tokio::runtime::Handle;

/// UI 侧持有的会话句柄。可克隆。
#[derive(Clone)]
pub struct Conn {
    pub site: Site,
    pub term: Arc<Mutex<Term>>,
    pub status: Arc<Mutex<Status>>,
    tx: mpsc::UnboundedSender<Cmd>,
    rx: Arc<Mutex<mpsc::UnboundedReceiver<UiMsg>>>,
}

impl Conn {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
    pub fn status(&self) -> Status {
        self.status
            .lock()
            .map(|s| s.clone())
            .unwrap_or(Status {
                phase: Phase::Failed,
                msg: "状态不可用".into(),
            })
    }
    /// 非阻塞取出全部待处理事件。
    pub fn poll(&self) -> Vec<UiMsg> {
        let mut out = Vec::new();
        if let Ok(mut rx) = self.rx.lock() {
            while let Ok(m) = rx.try_recv() {
                out.push(m);
            }
        }
        out
    }
}

/// 建立会话并派生后台任务。
pub fn spawn(
    rt: &SpawnCtx,
    site: Site,
    proxy: Option<Proxy>,
    scrollback: usize,
) -> Conn {
    let term = Arc::new(Mutex::new({
        let mut t = Term::new(site.cols, site.rows);
        t.set_scrollback_limit(scrollback);
        t.title = site.name.clone();
        t
    }));
    let status = Arc::new(Mutex::new(Status {
        phase: Phase::Connecting,
        msg: format!("连接 {}:{} …", site.host, site.port),
    }));
    let (tx, rx_cmd) = mpsc::unbounded_channel::<Cmd>();
    let (mtx, rx) = mpsc::unbounded_channel::<UiMsg>();

    let (term_w, status_w) = (term.clone(), status.clone());
    let (site_w, proxy_w) = (site.clone(), proxy);
    rt.spawn(async move {
        let r = run(
            site_w,
            proxy_w,
            term_w.clone(),
            status_w.clone(),
            rx_cmd,
            mtx.clone(),
        )
        .await;
        let (phase, msg) = match r {
            Ok(()) => (Phase::Closed, "连接已关闭".to_string()),
            Err(e) => {
                eprintln!("[ATerm] 会话结束: {e}");
                (Phase::Failed, format!("连接失败：{e}"))
            }
        };
        if let Ok(mut s) = status_w.lock() {
            s.phase = phase;
            s.msg = msg;
        }
        let _ = mtx.send(UiMsg::Note(String::new()));
    });

    Conn {
        site,
        term,
        status,
        tx,
        rx: Arc::new(Mutex::new(rx)),
    }
}

/// 已建立的双向字节流：直连 TCP 或经 SOCKS5 代理的隧道。
pub enum Stream {
    Tcp(tokio::net::TcpStream),
    Socks(tokio_socks::tcp::Socks5Stream<tokio::net::TcpStream>),
}

impl tokio::io::AsyncRead for Stream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf,
    ) -> std::task::Poll<io::Result<()>> {
        use std::pin::Pin;
        match self.get_mut() {
            Stream::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Socks(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for Stream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        use std::pin::Pin;
        match self.get_mut() {
            Stream::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Socks(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::pin::Pin;
        match self.get_mut() {
            Stream::Tcp(s) => Pin::new(s).poll_flush(cx),
            Stream::Socks(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::pin::Pin;
        match self.get_mut() {
            Stream::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Socks(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// 打开到目标主机的字节流，必要时先经 SOCKS5 代理建隧道。
async fn open_stream(host: &str, port: u16, proxy: &Option<Proxy>) -> io::Result<Stream> {
    if let Some(px) = proxy {
        if !px.host.trim().is_empty() && px.port > 0 {
            use tokio_socks::tcp::Socks5Stream;
            // 域名交给代理解析（SOCKS5 DOMAINNAME），让代理按其规则决定出口与 DNS。
            // 这样代理的分流规则才能按域名生效；本地先解析成 IP 会绕过域名规则。
            let r = if px.auth {
                Socks5Stream::connect_with_password(
                    (px.host.as_str(), px.port),
                    (host, port),
                    px.user.as_str(),
                    px.pass.as_str(),
                )
                .await
            } else {
                Socks5Stream::connect((px.host.as_str(), px.port), (host, port)).await
            };
            return match r {
                Ok(s) => Ok(Stream::Socks(s)),
                Err(e) => Err(io::Error::other(format!(
                    "SOCKS5 代理 {}:{} 连接 {}:{} 失败：{e}",
                    px.host, px.port, host, port
                ))),
            };
        }
    }
    let sa = tokio::net::TcpStream::connect((host, port))
        .await
        .map_err(|e| io::Error::other(format!("无法连接 {host}:{port}：{e}")))?;
    let _ = sa.set_nodelay(true);
    Ok(Stream::Tcp(sa))
}

fn set_status(status: &Arc<Mutex<Status>>, phase: Phase, msg: String) {
    if let Ok(mut s) = status.lock() {
        s.phase = phase;
        s.msg = msg;
    }
}

async fn run(
    mut site: Site,
    proxy: Option<Proxy>,
    term: Arc<Mutex<Term>>,
    status: Arc<Mutex<Status>>,
    mut rx_cmd: mpsc::UnboundedReceiver<Cmd>,
    mtx: mpsc::UnboundedSender<UiMsg>,
) -> io::Result<()> {
    // 允许 SSH 站点把主机写成 user@host：先拆出用户名并还原真实主机，
    // 否则 DNS / SOCKS5 会把含 @ 的整串当主机名解析而连接失败。
    if site.proto == config::Protocol::Ssh
        && site.autologin.user.trim().is_empty()
        && let Some((u, h)) = site.host.split_once('@')
        && !u.is_empty()
        && !h.is_empty()
    {
        site.autologin.user = u.to_string();
        site.host = h.to_string();
    }
    let stream = open_stream(&site.host, site.port, &proxy).await?;

    // 经代理时：隧道虽建立，但代理出口到目标可能不通（表现为完全无数据）。
    // 起一个看门狗，若 12 秒内终端没收到任何字符，给出明确提示便于排查。
    if proxy.as_ref().map(|p| !p.host.trim().is_empty()).unwrap_or(false) {
        let t2 = term.clone();
        let s2 = status.clone();
        let m2 = mtx.clone();
        let hp = format!("{}:{}", site.host, site.port);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(12)).await;
            let silent = t2
                .lock()
                .map(|t| t.screen_text().trim().is_empty())
                .unwrap_or(false);
            let alive = s2
                .lock()
                .map(|s| s.phase != Phase::Failed && s.phase != Phase::Closed)
                .unwrap_or(false);
            if silent && alive {
                if let Ok(mut s) = s2.lock() {
                    s.msg = format!(
                        "代理隧道已建立，但 {hp} 无响应：请检查代理线路/分流规则能否访问该站"
                    );
                }
                let _ = m2.send(UiMsg::Note(format!(
                    "经代理连接 {hp} 已建立隧道但收不到数据，通常是代理出口无法访问该站点"
                )));
            }
        });
    }

    if site.proto == config::Protocol::Ssh {
        return ssh_run(site, stream, term, status, rx_cmd, mtx).await;
    }

    set_status(&status, Phase::Negotiating, "Telnet 协商…".into());
    let mut tn = Telnet::new(site.clone(), stream, term.clone(), mtx.clone());
    tn.boot().await?;
    set_status(
        &status,
        Phase::Connected,
        format!("已连接 {}:{}", site.host, site.port),
    );

    let mut inbuf = vec![0u8; 16384];
    let mut al = AutoLogin::new(&site);
    // 连接后命令：协商完成后几乎立刻发送（早于自动/手动账号输入）。
    // 未设置则不发任何内容（与 fterm 一致）；进站画面的保留由终端引擎的
    // Firebird 兼容清屏/滚动语义保证，无需额外空行。
    let mut pc_segs = if site.autologin.post_connect.is_empty() {
        Vec::new()
    } else {
        encode_segments(&site.autologin.post_connect, site.encoding)
    };
    let mut pc_sent = pc_segs.is_empty();
    let mut pc_delay = tokio::time::interval(Duration::from_millis(150));
    pc_delay.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    pc_delay.reset();
    let mut keep = tokio::time::interval(Duration::from_secs(
        site.keepalive_sec.max(15) as u64,
    ));
    keep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keep.reset();
    // 诊断：录制原始字节流
    let mut rec: Option<std::fs::File> = std::env::var("ATERM_REC").ok().and_then(|p| {
        std::fs::OpenOptions::new().create(true).append(true).open(p).ok()
    });

    loop {
        tokio::select! {
            r = tn.sock.read(&mut inbuf) => {
                let n = r?;
                if n == 0 {
                    return Ok(());
                }
                if let Some(f) = rec.as_mut() {
                    use std::io::Write;
                    let _ = f.write_all(&inbuf[..n]);
                }
                tn.on_data(&inbuf[..n]).await?;
                al.tick(&term, &mut tn).await;
            }
            c = rx_cmd.recv() => {
                match c {
                    None => return Ok(()),
                    Some(Cmd::Close) => return Ok(()),
                    Some(Cmd::SetEncoding(enc)) => {
                        site.encoding = enc;
                        tn.set_encoding(enc);
                    }
                    Some(Cmd::Bytes(b)) => {
                        if !b.is_empty() {
                            al.typing();
                            tn.write_bytes(&b).await?;
                        }
                    }
                    Some(Cmd::Segments(segs)) => {
                        al.typing();
                        for s in segs {
                            match s {
                                crate::config::Segment::Bytes(b) => {
                                    if !b.is_empty() { tn.write_bytes(&b).await?; }
                                }
                                crate::config::Segment::Delay(ms) => {
                                    tokio::time::sleep(Duration::from_millis(ms)).await;
                                }
                            }
                        }
                    }
                }
            }
            _ = pc_delay.tick(), if !pc_sent => {
                // 等 Telnet 协商完成再发，避免与 IAC 交叉
                if tn.phase != TelPhase::Negotiating {
                    pc_sent = true;
                    for s in std::mem::take(&mut pc_segs) {
                        match s {
                            config::Segment::Bytes(b) => {
                                if !b.is_empty() { tn.write_bytes(&b).await?; }
                            }
                            config::Segment::Delay(ms) => {
                                tokio::time::sleep(Duration::from_millis(ms)).await;
                            }
                        }
                    }
                }
            }
            _ = keep.tick(), if site.keepalive_sec > 0 => {
                if al.idle_long_enough() {
                    let b = encode_macro(&site.keepalive_text, site.encoding);
                    if !b.is_empty() {
                        tn.write_bytes(&b).await?;
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------ 自动登录

/// 按屏幕尾部文本匹配提示符，顺序发送账号/密码，最后发送登录后命令（可含延时）。
struct AutoLogin {
    enabled: bool,
    steps: Vec<(String, Vec<u8>)>,
    idx: usize,
    last_input: std::time::Instant,
    /// 登录后命令分段（账号密码发完后执行）
    after: Vec<crate::config::Segment>,
    after_done: bool,
}

fn plain(s: &str, enc: CharEncoding) -> Vec<u8> {
    let (bytes, _, _) = codec_for(enc).encode(s);
    bytes.into_owned()
}

impl AutoLogin {
    fn new(site: &Site) -> AutoLogin {
        let mut steps = Vec::new();
        let mut after = Vec::new();
        if site.autologin.enabled {
            steps.push((
                site.autologin.user_prompt.clone(),
                plain(&site.autologin.user, site.encoding),
            ));
            steps.push((
                site.autologin.pass_prompt.clone(),
                plain(&site.autologin.pass, site.encoding),
            ));
            if !site.autologin.after.is_empty() {
                after = encode_segments(&site.autologin.after, site.encoding);
            }
        }
        AutoLogin {
            enabled: site.autologin.enabled
                && (steps.iter().any(|(_, b)| !b.is_empty()) || !after.is_empty()),
            steps,
            idx: 0,
            last_input: std::time::Instant::now(),
            after_done: after.is_empty(),
            after,
        }
    }

    fn typing(&mut self) {
        self.last_input = std::time::Instant::now();
    }

    fn idle_long_enough(&self) -> bool {
        self.last_input.elapsed() > Duration::from_secs(10)
    }

    async fn tick<W>(&mut self, term: &Arc<Mutex<Term>>, tn: &mut Telnet<W>)
    where
        W: AsyncRead + AsyncWrite + Unpin + Send,
    {
        if !self.enabled {
            return;
        }
        if self.idx >= self.steps.len() {
            // 账号密码已发完 → 执行登录后命令（含 ~N 延时）
            if !self.after_done {
                self.after_done = true;
                for s in std::mem::take(&mut self.after) {
                    match s {
                        crate::config::Segment::Bytes(b) => {
                            if !b.is_empty() {
                                let _ = tn.write_bytes(&b).await;
                            }
                        }
                        crate::config::Segment::Delay(ms) => {
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                        }
                    }
                }
                self.last_input = std::time::Instant::now();
            }
            return;
        }
        // 等协商完成再发凭据，避免与 IAC 交叉
        if self.idx == 0 && tn.phase == TelPhase::Negotiating {
            return;
        }
        let tail = term
            .lock()
            .map(|t| t.tail_text(4).to_ascii_lowercase())
            .unwrap_or_default();
        let (needle, payload) = self.steps[self.idx].clone();
        let hit = needle.is_empty()
            || tail.contains(&needle.to_ascii_lowercase())
            || tn.since_idle() > Duration::from_secs(4);
        if hit {
            let mut p = payload.clone();
            if !p.is_empty() {
                p.push(0x0d);
                let _ = tn.write_bytes(&p).await;
            }
            self.idx += 1;
            self.last_input = std::time::Instant::now();
        }
    }
}

// ------------------------------------------------------------ Telnet

#[derive(Debug, PartialEq, Clone, Copy)]
enum TelPhase {
    Negotiating,
    Done,
}

/// 通用 Telnet 会话（socket 泛型便于测试与替换）。
pub struct Telnet<W> {
    sock: W,
    site: Site,
    term: Arc<Mutex<Term>>,
    mtx: mpsc::UnboundedSender<UiMsg>,
    /// 已答复过的 (对端命令, 选项)，防止协商来回抖动
    answered: std::collections::HashSet<(u8, u8)>,
    ttype_sent: bool,
    phase: TelPhase,
    started: std::time::Instant,
    dec: ChunkDecoder,
    /// 跨包 IAC 解析状态：上一字节是 IAC(255)，等待后续命令字节
    iac_pending: bool,
    /// 已收到 WILL/WONT/DO/DONT，等待选项字节
    iac_opt: Option<u8>,
    /// 正在 SB 子协商中（跨包）
    in_sb: bool,
    /// SB 内上一字节是 IAC
    sb_iac: bool,
    /// SB 子协商内容（跨包累积，带上限）
    sb_buf: Vec<u8>,
}

impl<W: AsyncRead + AsyncWrite + Unpin + Send> Telnet<W> {
    fn new(
        site: Site,
        sock: W,
        term: Arc<Mutex<Term>>,
        mtx: mpsc::UnboundedSender<UiMsg>,
    ) -> Telnet<W> {
        let dec = ChunkDecoder::new(site.encoding);
        Telnet {
            sock,
            ttype_sent: false,
            site,
            term,
            mtx,
            answered: Default::default(),
            phase: TelPhase::Negotiating,
            started: std::time::Instant::now(),
            dec,
            iac_pending: false,
            iac_opt: None,
            in_sb: false,
            sb_iac: false,
            sb_buf: Vec::new(),
        }
    }

    fn since_idle(&self) -> Duration {
        self.started.elapsed()
    }

    fn set_encoding(&mut self, enc: CharEncoding) {
        self.site.encoding = enc;
        self.dec = ChunkDecoder::new(enc);
    }

    async fn write_bytes(&mut self, b: &[u8]) -> io::Result<()> {
        self.sock.write_all(b).await?;
        self.sock.flush().await
    }

    async fn iac(&mut self, cmd: u8, o: u8) -> io::Result<()> {
        self.sock.write_all(&[255, cmd, o]).await
    }

    async fn send_sub(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut m = vec![255, 250];
        m.extend_from_slice(payload);
        m.extend_from_slice(&[255, 240]);
        self.sock.write_all(&m).await
    }

    /// 连接初始化：只被动应答服务器的协商请求（handle_iac/handle_sub），
    /// 不主动发 DO NAWS / DO TTYPE。实测主动 DO 会使 Firebird 类 BBS
    /// （日月光华）发出"清屏+空行"异常序列甚至直接断连；被动应答时进站
    /// 画面干净、光标自然停在账号输入处。窗口尺寸在服务器 DO NAWS 时或
    /// 窗口变化时上报。
    async fn boot(&mut self) -> io::Result<()> {
        self.sock.flush().await
    }

    /// 喂入收到的字节：按带跨包状态的 Telnet 状态机剥离 IAC 控制序列，
    /// 余下文本增量解码后送入终端引擎。
    async fn on_data(&mut self, data: &[u8]) -> io::Result<()> {
        let mut clean: Vec<u8> = Vec::with_capacity(data.len());
        for &b in data {
            // 1) SB 子协商内部：整段吞掉直到 IAC SE（可跨包）
            if self.in_sb {
                if self.sb_iac {
                    self.sb_iac = false;
                    if b == 240 {
                        let sub = std::mem::take(&mut self.sb_buf);
                        self.in_sb = false;
                        self.handle_sub(&sub).await?;
                    } else if b == 255 {
                        if self.sb_buf.len() < 1024 {
                            self.sb_buf.push(255);
                        }
                    } // 其它 IAC 命令忽略
                } else if b == 255 {
                    self.sb_iac = true;
                } else if self.sb_buf.len() < 1024 {
                    self.sb_buf.push(b);
                }
                continue;
            }
            // 2) WILL/WONT/DO/DONT 后等待选项字节（可跨包）
            if let Some(cmd) = self.iac_opt.take() {
                self.handle_iac(cmd, b).await?;
                continue;
            }
            // 3) 已见 IAC，解析后续命令字节
            if self.iac_pending {
                self.iac_pending = false;
                match b {
                    255 => clean.push(255), // IAC IAC = 字面 0xFF
                    250 => {
                        self.in_sb = true;
                        self.sb_iac = false;
                        self.sb_buf.clear();
                    }
                    251..=254 => self.iac_opt = Some(b),
                    // 240 SE / 241 NOP / 242 DM / 246 AYT 等均为两字节命令，忽略
                    _ => {}
                }
                continue;
            }
            // 4) 普通数据 / IAC 起始
            if b == 255 {
                self.iac_pending = true;
            } else {
                clean.push(b);
            }
        }

        if self.phase == TelPhase::Negotiating {
            self.phase = TelPhase::Done;
        }

        if !clean.is_empty() {
            let text = self.dec.feed(&clean);
            if !text.is_empty() {
                let evs = {
                    let mut t = self.term.lock().map_err(|_| io::Error::other("lock"))?;
                    t.feed_chars(&text)
                };
                for e in evs {
                    match e {
                        crate::term::Event::Bell => {
                            if self.site.ring_bell {
                                let _ = self.mtx.send(UiMsg::Bell);
                            }
                        }
                        crate::term::Event::Send(b) => {
                            self.write_bytes(&b).await?;
                        }
                        crate::term::Event::Title => {}
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle_iac(&mut self, cmd: u8, o: u8) -> io::Result<()> {
        let key = (cmd, o);
        if self.answered.contains(&key) {
            return Ok(());
        }
        self.answered.insert(key);
        match cmd {
            253 => {
                // DO：对端要求我们启用某选项
                let yes = matches!(o, opt::SGA | opt::TTYPE | opt::NAWS | opt::NEW_ENVIRON);
                self.iac(if yes { 251 } else { 252 }, o).await?;
                if yes && o == opt::TTYPE {
                    self.send_ttype().await?;
                }
                if yes && o == opt::NAWS {
                    self.send_naws().await?;
                }
            }
            254 => self.iac(252, o).await?,
            251 => {
                // WILL：对端声明启用某选项
                let yes = matches!(o, opt::ECHO | opt::SGA | opt::NEW_ENVIRON);
                self.iac(if yes { 253 } else { 254 }, o).await?;
            }
            252 => self.iac(254, o).await?,
            _ => {}
        }
        self.sock.flush().await
    }

    async fn handle_sub(&mut self, sub: &[u8]) -> io::Result<()> {
        if sub.is_empty() {
            return Ok(());
        }
        match sub[0] {
            opt::TTYPE => {
                // SEND=1 要求我们上报终端类型
                if sub.get(1) == Some(&1) && !self.ttype_sent {
                    self.send_ttype().await?;
                }
            }
            opt::STATUS => {
                self.send_sub(&[opt::SGA, 251]).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn send_ttype(&mut self) -> io::Result<()> {
        self.ttype_sent = true;
        let mut p = vec![opt::TTYPE, 0]; // 0 = IS
        p.extend_from_slice(self.site.termtype.as_bytes());
        self.send_sub(&p).await
    }

    async fn send_naws(&mut self) -> io::Result<()> {
        let (c, r) = {
            let t = self.term.lock().map_err(|_| io::Error::other("lock"))?;
            (t.cols, t.rows)
        };
        let p = vec![
            opt::NAWS,
            (c >> 8) as u8,
            (c & 0xff) as u8,
            (r >> 8) as u8,
            (r & 0xff) as u8,
        ];
        self.send_sub(&p).await
    }

}

// ------------------------------------------------------------ 编码

/// 把一段字节按指定编码完整解码。
///
/// BBS 输出以行为单位、且 16KB 缓冲足够容纳整行，因此这里不做跨包续接：
/// 若尾部出现半个多字节字符，退化为 GBK/Big5 的容错解码（encoding_rs 会用
/// U+FFFD 替换，下一行重新同步）。
#[cfg(test)]
pub fn decode_gbk(enc: &'static encoding_rs::Encoding, bytes: &[u8]) -> String {
    let (cow, _, _) = enc.decode(bytes);
    cow.into_owned()
}

/// 静默剥离 Telnet IAC 协商字节（不回协商）。
/// 部分 BBS 的 SSH 通道开头也会吐 IAC（如枫林 `ff fb 01 ff fb 03` = WILL ECHO/SGA），
/// 若不剥离会被 UTF-8 解码成 U+FFFD 菱形问号。Telnet 路径已有 on_data 处理，
/// SSH 路径用这个带跨帧状态的剥离器。
#[derive(Default)]
pub struct IacStripper {
    /// 跨帧状态：0=普通；255=见 IAC 待命令；250=SB 子选项内；
    /// 251=SB 内见 IAC 待判 SE；252=待丢三元组的选项码
    state: u8,
}

impl IacStripper {
    pub fn new() -> Self {
        Self { state: 0 }
    }

    /// 喂入原始字节，返回剥离 IAC 后可直接解码的文本字节。
    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        for &b in data {
            match self.state {
                0 => {
                    if b == 255 {
                        self.state = 255;
                    } else {
                        out.push(b);
                    }
                }
                255 => {
                    // IAC 后：SB 进子选项；IAC IAC 是字面 0xFF；
                    // WILL/WONT/DO/DONT(251..254) 等选项码；其余双字节命令丢弃
                    self.state = match b {
                        250 => 250,
                        255 => {
                            out.push(255);
                            0
                        }
                        251..=254 => 252,
                        _ => 0,
                    };
                }
                252 => self.state = 0, // 丢弃 WILL/DO 等的选项码
                250 => {
                    if b == 255 {
                        self.state = 251;
                    }
                }
                251 => {
                    // SB 内 IAC 后：240=SE 结束；255=字面量；其余忽略
                    self.state = if b == 240 { 0 } else { 250 };
                }
                _ => self.state = 0,
            }
        }
        out
    }
}

/// 增量解码器：Big5 走 UAO 2.50 表（PTT 实际字集），其余走 encoding_rs。
pub struct ChunkDecoder {
    dec: encoding_rs::Decoder,
    carry: Vec<u8>,
    buf: Vec<u8>,
    uao: Option<crate::uao::UaoDecoder>,
}

impl ChunkDecoder {
    pub fn new(enc: CharEncoding) -> ChunkDecoder {
        ChunkDecoder {
            dec: codec_for(enc).new_decoder(),
            carry: Vec::new(),
            buf: Vec::new(),
            uao: if enc == CharEncoding::Big5 {
                Some(crate::uao::UaoDecoder::new())
            } else {
                None
            },
        }
    }

    /// 增量解码：内部保留半个多字节字符，返回已可安全输出的文本。
    pub fn feed(&mut self, bytes: &[u8]) -> String {
        if let Some(uao) = &mut self.uao {
            return uao.feed(bytes);
        }
        let mut src = std::mem::take(&mut self.carry);
        src.extend_from_slice(bytes);
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        buf.resize(src.len() * 3 + 16, 0);
        let mut pos = 0usize;
        let mut used = 0usize;
        loop {
            let (res, r, w, _had_err) =
                self.dec.decode_to_utf8(&src[pos..], &mut buf[used..], false);
            pos += r;
            used += w;
            match res {
                encoding_rs::CoderResult::InputEmpty => break,
                encoding_rs::CoderResult::OutputFull => {
                    if r == 0 {
                        break;
                    }
                    buf.resize(buf.len() * 2, 0);
                }
            }
            if pos >= src.len() {
                break;
            }
        }
        if pos < src.len() {
            self.carry.clear();
            self.carry.extend_from_slice(&src[pos..]);
        }
        buf.truncate(used);
        let out = String::from_utf8_lossy(&buf).into_owned();
        self.buf = buf;
        out
    }
}

// ------------------------------------------------------------ SSH

struct SshHandler {
    term: Arc<Mutex<Term>>,
    host: String,
    port: u16,
}

/// exe 同目录 known_hosts 文件路径。
fn known_hosts_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("known_hosts")
}

/// TOFU 校验：首次见到的主机密钥写入 known_hosts 并信任；
/// 已有记录但密钥不一致则拒绝（防中间人）。写入失败不影响本次连接。
fn verify_host_key(host: &str, port: u16, openssh: &str) -> bool {
    let key = openssh.lines().next().unwrap_or("").trim();
    if key.is_empty() {
        return false;
    }
    let tag = format!("[{host}]:{port}");
    let prefix = format!("{tag} ");
    let path = known_hosts_path();
    let txt = std::fs::read_to_string(&path).unwrap_or_default();
    let mut found = false;
    for line in txt.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix(&prefix) {
            found = true;
            if rest.trim() == key {
                return true;
            }
        }
    }
    if found {
        return false;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let _ = writeln!(f, "{tag} {key}");
    }
    true
}

impl russh::client::Handler for SshHandler {
    type Error = russh::Error;

    /// 持久化 TOFU：首见记录，之后校验主机密钥。
    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let Ok(openssh) = server_public_key.public_key().to_openssh() else {
            return Ok(false);
        };
        if verify_host_key(&self.host, self.port, &openssh) {
            return Ok(true);
        }
        if let Ok(mut t) = self.term.lock() {
            let _ = t.feed_chars(
                "主机密钥与 known_hosts 记录不一致，已拒绝连接（若确认服务器更换密钥，请删除 exe 同目录 known_hosts 中对应行）\r\n",
            );
        }
        Ok(false)
    }

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut russh::client::Session,
    ) -> Result<(), Self::Error> {
        if !banner.is_empty()
            && let Ok(mut t) = self.term.lock()
        {
            let _ = t.feed_chars(&format!("{banner}\r\n"));
        }
        Ok(())
    }
}

async fn ssh_run(
    mut site: Site,
    stream: Stream,
    term: Arc<Mutex<Term>>,
    status: Arc<Mutex<Status>>,
    mut rx_cmd: mpsc::UnboundedReceiver<Cmd>,
    mtx: mpsc::UnboundedSender<UiMsg>,
) -> io::Result<()> {
    set_status(&status, Phase::Negotiating, "SSH 密钥交换…".into());
    let config = Arc::new(russh::client::Config {
        inactivity_timeout: Some(Duration::from_secs(120)),
        ..Default::default()
    });
    let handler = SshHandler {
        term: term.clone(),
        host: site.host.clone(),
        port: site.port,
    };
    let mut handle = russh::client::connect_stream(config, stream, handler)
        .await
        .map_err(|e| io::Error::other(format!("SSH 握手失败：{e}")))?;

    // 认证：用户名/密码取自站点的自动登录配置（SSH 必须提供；
    // host 的 user@ 形式已在 run() 连接前拆入 autologin.user）
    let user = site.autologin.user.clone();
    let pass = site.autologin.pass.clone();
    if user.is_empty() {
        return Err(io::Error::other(
            "SSH 站点缺少用户名：请在站点设置的自动登录里填写，或把主机写成 user@host",
        ));
    }
    set_status(&status, Phase::Negotiating, format!("SSH 认证 {user} …"));

    let ok = match handle.authenticate_password(user.clone(), pass.clone()).await {
        Ok(a) => a.success(),
        Err(e) => return Err(io::Error::other(format!("SSH 认证出错：{e}"))),
    };
    let mut authed = ok;
    if !authed {
        // 退路：keyboard-interactive（常见于 BBS 的"请输入密码"式提示）
        authed = kb_interactive(&mut handle, &user, &pass).await?;
    }
    if !authed {
        return Err(io::Error::other("SSH 认证失败：用户名或密码不正确"));
    }

    let (cols, rows) = {
        let t = term.lock().map_err(|_| io::Error::other("lock"))?;
        (t.cols, t.rows)
    };
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| io::Error::other(format!("SSH 打开通道失败：{e}")))?;
    let _keep = handle; // 会话需保活至函数结束
    let _ = channel
        .request_pty(
            false,
            site.termtype.as_str(),
            cols as u32,
            rows as u32,
            (cols * 8) as u32,
            (rows * 16) as u32,
            &[],
        )
        .await;
    let _ = channel.request_shell(false).await;
    let (mut rd, wr) = channel.split();
    set_status(
        &status,
        Phase::Connected,
        format!("已连接 SSH {}:{}", site.host, site.port),
    );
    // 连接后命令：shell 就绪即发，早于任何账号输入
    if !site.autologin.post_connect.is_empty() {
        for s in encode_segments(&site.autologin.post_connect, site.encoding) {
            match s {
                config::Segment::Bytes(b) => {
                    if !b.is_empty() {
                        let _ = wr.data_bytes(b).await;
                    }
                }
                config::Segment::Delay(ms) => {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
            }
        }
    }

    let mut dec = ChunkDecoder::new(site.encoding);
    let mut iac_strip = IacStripper::new();
    let mut keep = tokio::time::interval(Duration::from_secs(
        site.keepalive_sec.max(15) as u64,
    ));
    keep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keep.reset();
    let mut last_user = std::time::Instant::now();
    // 登录后命令：等 shell 就绪后发送一次（支持 ~N 延时）
    let mut after_segs = if site.autologin.after.is_empty() {
        Vec::new()
    } else {
        encode_segments(&site.autologin.after, site.encoding)
    };
    let mut after_sent = after_segs.is_empty();
    let mut after_delay = tokio::time::interval(Duration::from_millis(1500));
    after_delay.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    after_delay.reset();

    loop {
        tokio::select! {
            maybe = rd.wait() => {
                match maybe {
                    None => return Ok(()),
                    Some(russh::ChannelMsg::Data { ref data }) => {
                        let clean = iac_strip.feed(data);
                        let text = dec.feed(&clean);
                        for b in push_text(&term, &text, &site, &mtx) {
                            let _ = wr.data_bytes(b).await;
                        }
                    }
                    Some(russh::ChannelMsg::ExtendedData { ref data, .. }) => {
                        let clean = iac_strip.feed(data);
                        let text = dec.feed(&clean);
                        for b in push_text(&term, &text, &site, &mtx) {
                            let _ = wr.data_bytes(b).await;
                        }
                    }
                    Some(russh::ChannelMsg::ExitStatus { exit_status }) => {
                        let _ = mtx.send(UiMsg::Note(format!("远端进程退出（{exit_status}）")));
                        return Ok(());
                    }
                    Some(_) => {}
                }
            }
            c = rx_cmd.recv() => {
                match c {
                    None => return Ok(()),
                    Some(Cmd::Close) => { let _ = wr.close().await; return Ok(()); }
                    Some(Cmd::SetEncoding(enc)) => {
                        site.encoding = enc;
                        dec = ChunkDecoder::new(enc);
                    }
                    Some(Cmd::Bytes(b)) => {
                        if b.is_empty() { continue; }
                        last_user = std::time::Instant::now();
                        if wr.data_bytes(b).await.is_err() { return Ok(()); }
                    }
                    Some(Cmd::Segments(segs)) => {
                        last_user = std::time::Instant::now();
                        for s in segs {
                            match s {
                                config::Segment::Bytes(b) => {
                                    if !b.is_empty() && wr.data_bytes(b).await.is_err() { return Ok(()); }
                                }
                                config::Segment::Delay(ms) => {
                                    tokio::time::sleep(Duration::from_millis(ms)).await;
                                }
                            }
                        }
                    }
                }
            }
            _ = after_delay.tick(), if !after_sent => {
                after_sent = true;
                for s in std::mem::take(&mut after_segs) {
                    match s {
                        config::Segment::Bytes(b) => {
                            if !b.is_empty() {
                                last_user = std::time::Instant::now();
                                let _ = wr.data_bytes(b).await;
                            }
                        }
                        config::Segment::Delay(ms) => {
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                        }
                    }
                }
            }
            _ = keep.tick(), if site.keepalive_sec > 0 => {
                if last_user.elapsed() > Duration::from_secs(10) {
                    let b = encode_macro(&site.keepalive_text, site.encoding);
                    if !b.is_empty() { let _ = wr.data_bytes(b).await; }
                }
            }
        }
    }
}

/// 把宏文本解析为分段，并把各字节段按站点编码转换（延时原样保留）。
fn encode_segments(src: &str, enc: CharEncoding) -> Vec<config::Segment> {
    config::parse_segments(src)
        .into_iter()
        .map(|s| match s {
            config::Segment::Bytes(b) => {
                // 复用 encode_macro 的逐段编码逻辑：先还原记法再编码
                let txt = config::bytes_to_keyspec(&b);
                config::Segment::Bytes(encode_macro(&txt, enc))
            }
            d => d,
        })
        .collect()
}

/// 把解码后的文本喂给终端，返回需要写回远端的应答字节
/// （DA1/DSR 等 Event::Send），由调用方写回各自通道。
fn push_text(
    term: &Arc<Mutex<Term>>,
    text: &str,
    site: &Site,
    mtx: &mpsc::UnboundedSender<UiMsg>,
) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if text.is_empty() {
        return out;
    }
    let mut t = match term.lock() {
        Ok(t) => t,
        Err(_) => return out,
    };
    let evs = t.feed_chars(text);
    drop(t);
    for e in evs {
        match e {
            crate::term::Event::Bell => {
                if site.ring_bell {
                    let _ = mtx.send(UiMsg::Bell);
                }
            }
            crate::term::Event::Send(b) => out.push(b),
            crate::term::Event::Title => {}
        }
    }
    out
}

/// keyboard-interactive：把服务器提出的每个"密码"类问题都用站点密码回答。
async fn kb_interactive(
    handle: &mut russh::client::Handle<SshHandler>,
    user: &str,
    pass: &str,
) -> io::Result<bool> {
    let mut resp = match handle
        .authenticate_keyboard_interactive_start(user, Option::<String>::None)
        .await
    {
        Ok(r) => r,
        Err(_) => return Ok(false),
    };
    for _ in 0..8 {
        match resp {
            russh::client::KeyboardInteractiveAuthResponse::Success => return Ok(true),
            russh::client::KeyboardInteractiveAuthResponse::Failure { .. } => {
                return Ok(false);
            }
            russh::client::KeyboardInteractiveAuthResponse::InfoRequest { ref prompts, .. } => {
                let answers: Vec<String> = prompts
                    .iter()
                    .map(|p: &russh::client::Prompt| {
                        let l = p.prompt.to_lowercase();
                        if p.echo || l.contains("password") || l.contains("密码") {
                            pass.to_string()
                        } else {
                            String::new()
                        }
                    })
                    .collect();
                resp = match handle.authenticate_keyboard_interactive_respond(answers).await {
                    Ok(r) => r,
                    Err(e) => return Err(io::Error::other(format!("键盘交互失败：{e}"))),
                };
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_labels_and_alive() {
        assert_eq!(Phase::Connected.label(), "已连接");
        assert!(Phase::Connecting.alive());
        assert!(!Phase::Closed.alive());
        assert!(!Phase::Failed.alive());
    }

    #[test]
    fn decode_gbk_full_buffer() {
        let (gbk, _, _) = codec_for(CharEncoding::Gbk).encode("中文测试");
        assert_eq!(decode_gbk(codec_for(CharEncoding::Gbk), &gbk), "中文测试");
    }

    #[test]
    fn chunk_decoder_reassembles_split_char() {
        let (gbk, _, _) = codec_for(CharEncoding::Gbk).encode("中文AB");
        let mut d = ChunkDecoder::new(CharEncoding::Gbk);
        let a = d.feed(&gbk[..3]); // 切在半个汉字之后
        let b = d.feed(&gbk[3..]);
        assert_eq!(format!("{a}{b}"), "中文AB");
    }

    #[test]
    fn chunk_decoder_utf8_split() {
        let raw = "水木".as_bytes();
        let mut d = ChunkDecoder::new(CharEncoding::Utf8);
        let a = d.feed(&raw[..2]);
        let b = d.feed(&raw[2..]);
        assert_eq!(format!("{a}{b}"), "水木");
    }

    #[test]
    fn iac_stripper_fenglin_ssh_banner() {
        // 回归：枫林 SSH 通道开头 ff fb 01 ff fb 03（IAC WILL ECHO/SGA）
        // 若不剥离，UTF-8 解码出 4 个 U+FFFD 菱形问号
        let mut s = IacStripper::new();
        let raw = b"\xff\xfb\x01\xff\xfb\x03\x1b[24;0H\rChoose charset";
        let clean = s.feed(raw);
        assert_eq!(clean, b"\x1b[24;0H\rChoose charset");
        // 剥完再解码，无替换符
        let mut d = ChunkDecoder::new(CharEncoding::Utf8);
        let text = d.feed(&clean);
        assert!(!text.contains('\u{FFFD}'));
        assert!(text.contains("Choose charset"));
    }

    #[test]
    fn iac_stripper_across_frames_and_special_cases() {
        let mut s = IacStripper::new();
        // IAC 三元组跨帧
        assert_eq!(s.feed(b"A\xff\xfb"), b"A");
        assert_eq!(s.feed(b"\x01B"), b"B");
        // IAC IAC = 字面 0xFF
        assert_eq!(s.feed(b"\xff\xffX"), b"\xffX");
        // SB 子选项内的内容整段丢弃，直到 IAC SE
        assert_eq!(s.feed(b"C\xff\xfa\x18\x01"), b"C");
        assert_eq!(s.feed(b"garbage\xff\xf0D"), b"D");
        // DO/WONT 等三元组也丢
        assert_eq!(s.feed(b"\xff\xfd\x1f\xff\xfc\x01E"), b"E");
    }

    #[tokio::test]
    async fn telnet_iac_cross_packet_state() {
        let (sock, _peer) = tokio::io::duplex(4096);
        let site = Site::default();
        let term = Arc::new(Mutex::new(Term::new(80, 24)));
        let (mtx, _rx) = mpsc::unbounded_channel();
        let mut tn = Telnet::new(site, sock, term.clone(), mtx);
        // IAC 与 WILL/ECHO 选项拆成两包
        tn.on_data(b"A\xff").await.unwrap();
        tn.on_data(b"\xfb\x01B").await.unwrap();
        // IAC IAC 字面 0xFF，随后 DM(ff f2) 是两字节命令，X 是普通数据
        tn.on_data(b"\xff\xff\xff\xf2X").await.unwrap();
        // SB TTYPE 子协商跨包，IAC SE 结束后 Y 是普通数据
        tn.on_data(b"\xff\xfa\x18\x01").await.unwrap();
        tn.on_data(b"\xff\xf0Y").await.unwrap();
        let text = term.lock().unwrap().screen_text();
        assert!(text.contains('A') && text.contains('B'), "split IAC lost: {text:?}");
        assert!(text.contains('X'), "DM 后数据被吞: {text:?}");
        assert!(text.contains('Y'), "SB 后数据异常: {text:?}");
        assert_eq!(tn.phase, TelPhase::Done);
    }
}
