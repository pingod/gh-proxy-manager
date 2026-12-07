//! 本地优选 IP：解析 GitHub 域名 → 测速 → 写入 hosts，并由普通用户进程定期维护。
//!
//! 思路来自 [ghx](https://github.com/zsh-cn/ghx)（MIT，© 臻世好），只吸收
//! “多源 DoH 优选 IP + hosts”这一段：不做本地 CA、不做 TLS 接管，也不接管
//! 系统代理。域名解析走多个加密 DNS 来源，候选地址逐个测 TCP 时延，按快慢
//! 排序后每个域名取前 [`MAX_IPS_PER_DOMAIN`] 个写进 `/etc/hosts`。
//!
//! 所有 hosts 记录集中在一段带标记的块里，关闭时整段删除，绝不改用户原有行；
//! 块放在文件最前面，保证同名记录优先生效。维护进程以当前用户运行，
//! 只有写 hosts 时通过 `sudo -n` 调用隐藏入口，因此不需要 root 常驻。

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::error::{Error, IoContext, Result};
use crate::logging::Logger;
use crate::paths::Paths;
use crate::shell;

/// hosts 里受管块的起止标记。
pub const BEGIN_MARK: &str = "# gh-proxy-manager local-ip begin";
pub const END_MARK: &str = "# gh-proxy-manager local-ip end";
/// 后台重新解析、重新测速的间隔。
pub const REFRESH_SECS: u64 = 300;
/// 每个域名最多写入几个候选地址（连接失败时由客户端依次重试）。
pub const MAX_IPS_PER_DOMAIN: usize = 3;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const DNS_TIMEOUT_SECS: &str = "4";
const DNS_WORKERS: usize = 8;
const PROBE_WORKERS: usize = 16;
/// DoH 来源失败后冷却多久，避免每个域名都白等一次超时。
const ENDPOINT_COOLDOWN: Duration = Duration::from_secs(600);

/// 接管解析的 GitHub 域名（与 ghx 的 hosts 清单一致）。
pub const DOMAINS: &[&str] = &[
    "github.com",
    "www.github.com",
    "api.github.com",
    "gist.github.com",
    "githubstatus.com",
    "vscode-auth.github.com",
    "github.githubassets.com",
    "collector.github.com",
    "avatars.githubusercontent.com",
    "camo.githubusercontent.com",
    "favicons.githubusercontent.com",
    "raw.githubusercontent.com",
    "gist.githubusercontent.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    "media.githubusercontent.com",
    "user-images.githubusercontent.com",
    "private-user-images.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

/// 加密 DNS 来源，都会返回 DoH JSON。
pub const DOH_ENDPOINTS: &[&str] = &[
    "https://doh.pub/dns-query",
    "https://dns.alidns.com/resolve",
    "https://cloudflare-dns.com/dns-query",
    "https://dns.google/resolve",
];

static ENDPOINT_FAILED: Mutex<Vec<(&'static str, Instant)>> = Mutex::new(Vec::new());
static STOP: AtomicBool = AtomicBool::new(false);
static REFRESH: AtomicBool = AtomicBool::new(false);

/// 后台维护进程与 hosts 受管块的当前状态。
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub running: bool,
    pub pid: Option<u32>,
    pub entries: Vec<(Ipv4Addr, String)>,
}

// ---------------------------------------------------------------------------
// 解析
// ---------------------------------------------------------------------------

/// 只接受公网 IPv4，过滤私网、回环、链路本地、文档地址等。
pub fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..128).contains(&b)) // 100.64.0.0/10 CGNAT
        || (a == 198 && (18..20).contains(&b))) // 198.18.0.0/15 基准测试网段
}

/// 解析 DoH JSON 应答，只取 A 记录里的公网地址，去重并保持顺序。
pub fn parse_doh_answers(body: &str) -> Vec<Ipv4Addr> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let answers = value
        .get("Answer")
        .or_else(|| value.get("answer"))
        .and_then(|v| v.as_array());
    let Some(answers) = answers else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for answer in answers {
        let kind = answer
            .get("type")
            .or_else(|| answer.get("Type"))
            .and_then(|v| v.as_u64());
        if kind != Some(1) {
            continue;
        }
        let data = answer
            .get("data")
            .or_else(|| answer.get("Data"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        push_unique(
            &mut out,
            data.trim()
                .parse::<Ipv4Addr>()
                .ok()
                .filter(|ip| is_public_ipv4(*ip)),
        );
    }
    out
}

fn push_unique(out: &mut Vec<Ipv4Addr>, items: impl IntoIterator<Item = Ipv4Addr>) {
    for ip in items {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
}

fn endpoint_ready(endpoint: &'static str) -> bool {
    let mut failed = ENDPOINT_FAILED.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    failed.retain(|(_, until)| *until > now);
    !failed.iter().any(|(name, _)| *name == endpoint)
}

fn mark_endpoint(endpoint: &'static str, ok: bool) {
    let mut failed = ENDPOINT_FAILED.lock().unwrap_or_else(|p| p.into_inner());
    failed.retain(|(name, _)| *name != endpoint);
    if !ok {
        failed.push((endpoint, Instant::now() + ENDPOINT_COOLDOWN));
    }
}

/// 向一个 DoH 来源查询 A 记录；`None` 表示这次来源本身失败了。
fn query_doh(endpoint: &'static str, domain: &str) -> Option<Vec<Ipv4Addr>> {
    let url = format!("{endpoint}?name={domain}&type=A");
    let output = Command::new("curl")
        .args([
            "-fsS",
            "--max-time",
            DNS_TIMEOUT_SECS,
            "-H",
            "accept: application/dns-json",
            "--",
            &url,
        ])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(parse_doh_answers(&String::from_utf8_lossy(&output.stdout)))
}

/// 系统解析作为兜底/补充：本机 DNS 在境外网络通常比公共 DoH 更近。
fn system_ipv4(domain: &str) -> Vec<Ipv4Addr> {
    let Ok(addrs) = (domain, 443).to_socket_addrs() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    push_unique(
        &mut out,
        addrs
            .filter_map(|addr| match addr.ip() {
                IpAddr::V4(ip) => Some(ip),
                IpAddr::V6(_) => None,
            })
            .filter(|ip| is_public_ipv4(*ip)),
    );
    out
}

/// 汇总多个 DoH 来源与系统解析，返回去重后的候选地址。
fn resolve_domain(domain: &str) -> Vec<Ipv4Addr> {
    let endpoints: Vec<&'static str> = DOH_ENDPOINTS
        .iter()
        .copied()
        .filter(|endpoint| endpoint_ready(endpoint))
        .collect();
    let mut found = Vec::new();
    if !endpoints.is_empty() {
        let answers = parallel_map(&endpoints, endpoints.len(), |endpoint| {
            let answer = query_doh(endpoint, domain);
            mark_endpoint(endpoint, answer.is_some());
            answer
        });
        for ips in answers.into_iter().flatten() {
            push_unique(&mut found, ips);
        }
    }
    push_unique(&mut found, system_ipv4(domain));
    found
}

fn probe_ms(ip: Ipv4Addr) -> Option<u128> {
    let started = Instant::now();
    TcpStream::connect_timeout(&SocketAddr::from((ip, 443)), CONNECT_TIMEOUT)
        .ok()
        .map(|_| started.elapsed().as_millis())
}

/// 解析全部域名、给所有候选测时延，按快慢为每个域名挑前几个地址。
///
/// 某个域名这轮一个都连不上时保留它上次的结果，避免网络抖动把 hosts 清空。
pub fn select(previous: &[(String, Vec<Ipv4Addr>)]) -> Vec<(String, Vec<Ipv4Addr>)> {
    let resolved = parallel_map(DOMAINS, DNS_WORKERS, |domain| resolve_domain(domain));

    let mut candidates: Vec<Ipv4Addr> = resolved.iter().flatten().copied().collect();
    candidates.sort();
    candidates.dedup();
    let measured = parallel_map(&candidates, PROBE_WORKERS, |ip| (*ip, probe_ms(*ip)));
    let timings: HashMap<Ipv4Addr, u128> = measured
        .into_iter()
        .filter_map(|(ip, ms)| ms.map(|ms| (ip, ms)))
        .collect();

    let previous: HashMap<&str, &Vec<Ipv4Addr>> = previous
        .iter()
        .map(|(domain, ips)| (domain.as_str(), ips))
        .collect();

    let mut out = Vec::new();
    for (domain, ips) in DOMAINS.iter().zip(resolved.iter()) {
        let mut ranked: Vec<(Ipv4Addr, u128)> = ips
            .iter()
            .filter_map(|ip| timings.get(ip).map(|ms| (*ip, *ms)))
            .collect();
        ranked.sort_by_key(|(_, ms)| *ms);
        let chosen: Vec<Ipv4Addr> = ranked
            .into_iter()
            .take(MAX_IPS_PER_DOMAIN)
            .map(|(ip, _)| ip)
            .collect();
        if chosen.is_empty() {
            if let Some(ips) = previous.get(*domain).filter(|ips| !ips.is_empty()) {
                out.push(((*domain).to_string(), (*ips).clone()));
            }
        } else {
            out.push(((*domain).to_string(), chosen));
        }
    }
    out
}

/// 固定并发数的顺序保持并行 map（不引入线程池依赖）。
fn parallel_map<T, R, F>(items: &[T], workers: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let workers = workers.clamp(1, items.len());
    let chunk = items.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(chunk)
            .map(|chunk| scope.spawn(|| chunk.iter().map(&f).collect::<Vec<R>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_default())
            .collect()
    })
}

// ---------------------------------------------------------------------------
// hosts 块
// ---------------------------------------------------------------------------

/// 生成受管块；没有记录时返回空串。
pub fn render_block(entries: &[(String, Vec<Ipv4Addr>)]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(BEGIN_MARK);
    out.push('\n');
    for (domain, ips) in entries {
        for ip in ips {
            out.push_str(&format!("{ip} {domain}\n"));
        }
    }
    out.push_str(END_MARK);
    out.push('\n');
    out
}

/// 移除受管块，其它行原样保留。
pub fn strip_block(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        match line.trim() {
            BEGIN_MARK => inside = true,
            END_MARK => inside = false,
            _ if !inside => out.push_str(line),
            _ => {}
        }
    }
    out
}

/// 读出受管块里的记录。
pub fn parse_block(text: &str) -> Vec<(Ipv4Addr, String)> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        match line {
            BEGIN_MARK => {
                inside = true;
                continue;
            }
            END_MARK => {
                inside = false;
                continue;
            }
            _ => {}
        }
        if !inside || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        if let (Some(ip), Some(domain)) = (parts.next(), parts.next()) {
            if let Ok(ip) = ip.parse() {
                out.push((ip, domain.trim_end_matches('.').to_string()));
            }
        }
    }
    out
}

fn hosts_text(paths: &Paths) -> String {
    fs::read_to_string(&paths.hosts_file).unwrap_or_default()
}

/// hosts 受管块里的记录按域名分组，供下一轮“连不上就保留旧值”使用。
pub fn entries(paths: &Paths) -> Vec<(String, Vec<Ipv4Addr>)> {
    let mut out: Vec<(String, Vec<Ipv4Addr>)> = Vec::new();
    for (ip, domain) in parse_block(&hosts_text(paths)) {
        match out.iter_mut().find(|(name, _)| *name == domain) {
            Some((_, ips)) => ips.push(ip),
            None => out.push((domain, vec![ip])),
        }
    }
    out
}

pub fn require_root(paths: &Paths) -> Result<()> {
    if paths.sandboxed() || shell::is_root() {
        Ok(())
    } else {
        Err(Error::msg(
            "需要管理员权限：请用 sudo 运行 gh-proxy-manager local …，或在图形界面里切换",
        ))
    }
}

fn atomic_write(path: &Path, contents: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent).ctx(parent)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".hosts-")
        .tempfile_in(parent)
        .map_err(|e| Error::io(parent, e))?;
    tmp.write_all(contents.as_bytes()).ctx(tmp.path())?;
    tmp.flush().ctx(tmp.path())?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))
        .ctx(tmp.path())?;
    // 容器里 /etc/hosts 常是 bind mount，rename 会失败；退化为原地写入。
    if tmp.persist(path).is_err() {
        fs::write(path, contents).ctx(path)?;
    }
    Ok(())
}

/// 把优选结果写进 hosts（返回是否真的改了文件）。
pub fn apply_hosts(paths: &Paths, entries: &[(String, Vec<Ipv4Addr>)]) -> Result<bool> {
    require_root(paths)?;
    let original = hosts_text(paths);
    let updated = format!("{}{}", render_block(entries), strip_block(&original));
    if updated == original {
        return Ok(false);
    }
    atomic_write(&paths.hosts_file, &updated)?;
    Ok(true)
}

/// 删除 hosts 里的受管块（返回是否找到并删除）。
pub fn remove_hosts(paths: &Paths) -> Result<bool> {
    require_root(paths)?;
    let Ok(original) = fs::read_to_string(&paths.hosts_file) else {
        return Ok(false);
    };
    if !original.contains(BEGIN_MARK) {
        return Ok(false);
    }
    atomic_write(&paths.hosts_file, &strip_block(&original))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// 一次性应用
// ---------------------------------------------------------------------------

/// 读取 hosts 受管块里的记录（普通用户可调用，用于界面/状态展示）。
pub fn hosts_entries(paths: &Paths) -> Vec<(Ipv4Addr, String)> {
    parse_block(&hosts_text(paths))
}

/// 一次性解析、测速并写入 hosts；返回（域名数，记录数）。
///
/// 需要 root；不驻留、不监听，命令结束即退出。IP 变化或线路变差时重新运行即可。
pub fn apply_once(paths: &Paths, logger: &Logger) -> Result<(usize, usize)> {
    require_root(paths)?;
    let previous = entries(paths);
    let mut selected = select(&previous);
    if selected.is_empty() && !previous.is_empty() {
        logger.warn("[本地] 本轮解析/测速没有结果，保留原有 hosts 记录");
        selected = previous;
    }
    if selected.is_empty() {
        return Err(Error::msg(
            "没有解析到可用的 GitHub 地址；检查网络后重试（原有 hosts 未改动）",
        ));
    }
    let records: usize = selected.iter().map(|(_, ips)| ips.len()).sum();
    let changed = apply_hosts(paths, &selected)?;
    logger.log(format!(
        "[本地] {}：{} 个域名，{} 条 hosts 记录",
        if changed { "已写入" } else { "无变化" },
        selected.len(),
        records
    ));
    Ok((selected.len(), records))
}

// ---------------------------------------------------------------------------
// 后台维护（普通用户运行，只在写 hosts 时调用免密 sudo）
// ---------------------------------------------------------------------------

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .filter(|pid| *pid > 0)
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: kill(pid, 0) 只做存在性/权限检查，不发信号。
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    }
    // pid 可能被系统复用：只有命令行确实是 `local run` 才认作我们的维护进程。
    match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(bytes) => {
            let mut local = false;
            let mut run = false;
            for arg in bytes.split(|byte| *byte == 0) {
                local |= arg == b"local";
                run |= arg == b"run";
            }
            local && run
        }
        Err(_) => false,
    }
}

/// 读取运行状态与 hosts 记录（普通用户可调用）。
pub fn status(paths: &Paths) -> Status {
    let pid = read_pid(&paths.local_pid_file).filter(|pid| pid_alive(*pid));
    Status {
        running: pid.is_some(),
        pid,
        entries: hosts_entries(paths),
    }
}

/// 当前能否免密执行 sudo（`sudo -n true`）。
pub fn sudo_ready(paths: &Paths) -> bool {
    paths.sandboxed()
        || shell::is_root()
        || Command::new("sudo")
            .args(["-n", "true"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
}

/// 写入 hosts：root/沙箱直接写，普通用户通过 `sudo -n` 调用隐藏子命令。
fn write_hosts(paths: &Paths, entries: &[(String, Vec<Ipv4Addr>)]) -> Result<()> {
    if paths.sandboxed() || shell::is_root() {
        apply_hosts(paths, entries)?;
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| Error::io("current_exe", e))?;
    let mut child = Command::new("sudo")
        .arg("-n")
        .arg(exe)
        .args(["local", "write-hosts"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::io("sudo", e))?;
    if let Some(mut stdin) = child.stdin.take() {
        for (domain, ips) in entries {
            for ip in ips {
                writeln!(stdin, "{ip} {domain}").ctx("sudo stdin")?;
            }
        }
    }
    let output = child.wait_with_output().map_err(|e| Error::io("sudo", e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(Error::Privilege(if stderr.is_empty() {
            "sudo -n 写入 hosts 失败；自动维护需要免密 sudo".to_string()
        } else {
            stderr
        }));
    }
    Ok(())
}

/// 隐藏子命令：从 stdin 读取「IP 域名」行，校验后写入 hosts。
///
/// 只接受内置域名清单和公网 IPv4，避免这个提权入口被用来改任意域名。
pub fn write_stdin(paths: &Paths) -> Result<(usize, usize)> {
    require_root(paths)?;
    let mut input = String::new();
    std::io::stdin()
        .take(1024 * 1024)
        .read_to_string(&mut input)
        .map_err(|e| Error::io("stdin", e))?;

    let mut entries: Vec<(String, Vec<Ipv4Addr>)> = Vec::new();
    for line in input.lines() {
        let mut parts = line.split_whitespace();
        let (Some(ip), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let Ok(ip) = ip.parse::<Ipv4Addr>() else {
            continue;
        };
        if !is_public_ipv4(ip) || !DOMAINS.contains(&domain) {
            continue;
        }
        match entries.iter_mut().find(|(name, _)| name == domain) {
            Some((_, ips)) => {
                if ips.len() < MAX_IPS_PER_DOMAIN && !ips.contains(&ip) {
                    ips.push(ip);
                }
            }
            None => entries.push((domain.to_string(), vec![ip])),
        }
    }
    let records: usize = entries.iter().map(|(_, ips)| ips.len()).sum();
    apply_hosts(paths, &entries)?;
    Ok((entries.len(), records))
}

extern "C" fn on_stop_signal(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" fn on_refresh_signal(_signal: libc::c_int) {
    REFRESH.store(true, Ordering::SeqCst);
}

fn install_signals() {
    STOP.store(false, Ordering::SeqCst);
    REFRESH.store(false, Ordering::SeqCst);
    // SAFETY: 信号处理函数只写 AtomicBool，满足异步信号安全。
    unsafe {
        let handler = on_stop_signal as *const () as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(
            libc::SIGUSR1,
            on_refresh_signal as *const () as libc::sighandler_t,
        );
    }
}

/// 等到下一轮；返回 true 表示收到停止信号。
fn wait_for_event() -> bool {
    for _ in 0..REFRESH_SECS {
        if STOP.load(Ordering::SeqCst) {
            return true;
        }
        if REFRESH.swap(false, Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    STOP.load(Ordering::SeqCst)
}

/// 前台维护循环（由 `local on` 以当前用户身份在后台启动）。
pub fn run_daemon(paths: &Paths, logger: &Logger) -> Result<()> {
    if !sudo_ready(paths) {
        return Err(Error::msg(
            "自动维护需要在写 hosts 时使用免密 sudo（sudo -n true 失败）。\n             可改用 sudo gh-proxy-manager local once 一次性写入，\n             或为 local write-hosts 配置 NOPASSWD。",
        ));
    }
    if let Some(pid) =
        read_pid(&paths.local_pid_file).filter(|pid| *pid != std::process::id() && pid_alive(*pid))
    {
        return Err(Error::msg(format!("本地优选 IP 已在运行（pid {pid}）")));
    }
    install_signals();
    if let Some(parent) = paths.local_pid_file.parent() {
        fs::create_dir_all(parent).ctx(parent)?;
    }
    fs::write(&paths.local_pid_file, format!("{}\n", std::process::id()))
        .ctx(&paths.local_pid_file)?;

    logger.log(format!(
        "[本地] 启动维护循环：每 {} 秒重新解析并测速，维护 {} 个 GitHub 域名",
        REFRESH_SECS,
        DOMAINS.len()
    ));
    let mut previous = entries(paths);
    loop {
        let mut selected = select(&previous);
        if selected.is_empty() && !previous.is_empty() {
            logger.warn("[本地] 本轮解析/测速没有结果，保留上一轮 hosts");
            selected = previous.clone();
        }
        if selected == previous {
            logger.debug("[本地] hosts 无变化");
        } else {
            match write_hosts(paths, &selected) {
                Ok(()) => logger.log(format!(
                    "[本地] hosts 已更新：{} 个域名，{} 条记录",
                    selected.len(),
                    selected.iter().map(|(_, ips)| ips.len()).sum::<usize>()
                )),
                Err(err) => {
                    logger.error(format!("[本地] 写入 hosts 失败，停止维护：{err}"));
                    break;
                }
            }
        }
        previous = selected;
        if wait_for_event() {
            break;
        }
    }

    match write_hosts(paths, &[]) {
        Ok(()) => logger.log("[本地] 已停止，hosts 记录已删除"),
        Err(err) => logger.error(format!("[本地] 停止时删除 hosts 失败：{err}")),
    }
    let _ = fs::remove_file(&paths.local_pid_file);
    Ok(())
}

/// 派生后台维护进程（当前用户），返回子进程 pid。
pub fn spawn_daemon(paths: &Paths) -> Result<u32> {
    use std::os::unix::process::CommandExt;

    if !sudo_ready(paths) {
        return Err(Error::msg(
            "自动维护需要在写 hosts 时使用免密 sudo（sudo -n true 失败）。\n             可改用 sudo gh-proxy-manager local once 一次性写入，\n             或为 local write-hosts 配置 NOPASSWD。",
        ));
    }
    if let Some(pid) = read_pid(&paths.local_pid_file).filter(|pid| pid_alive(*pid)) {
        return Ok(pid);
    }
    fs::create_dir_all(&paths.user_dir).ctx(&paths.user_dir)?;
    let exe = std::env::current_exe().map_err(|e| Error::io("current_exe", e))?;
    let mut command = Command::new(exe);
    command
        .args(["local", "run"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid 只影响子进程，在 exec 前运行，失败会让 spawn 报错。
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = command.spawn().map_err(|e| Error::io("local run", e))?;
    // 父进程先落 pid：`local on` 后立刻 `local off` 也能找到还在选路的子进程。
    fs::write(&paths.local_pid_file, format!("{}\n", child.id())).ctx(&paths.local_pid_file)?;
    Ok(child.id())
}

/// 通知后台进程立即重新解析测速；返回是否找到了运行中的进程。
pub fn request_refresh(paths: &Paths) -> bool {
    let Some(pid) = read_pid(&paths.local_pid_file).filter(|pid| pid_alive(*pid)) else {
        return false;
    };
    // SAFETY: 发送 SIGUSR1，只让维护循环提前醒来。
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGUSR1);
    }
    true
}

/// 停止后台进程并删除 hosts 受管块。
pub fn stop(paths: &Paths) -> Result<bool> {
    let mut changed = false;
    if let Some(pid) = read_pid(&paths.local_pid_file) {
        if pid_alive(pid) {
            // SAFETY: 先礼后兵，对应进程是我们自己派生的维护进程。
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
            for _ in 0..100 {
                if !pid_alive(pid) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if pid_alive(pid) {
                // SAFETY: 同上；进程在 10 秒内没有响应，强制结束。
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            changed = true;
        }
    }
    let _ = fs::remove_file(&paths.local_pid_file);
    changed |= !hosts_entries(paths).is_empty();
    write_hosts(paths, &[])?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ip_filter() {
        assert!(is_public_ipv4("140.82.112.3".parse().unwrap()));
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "100.64.0.1",
            "224.0.0.1",
            "192.0.2.1",
        ] {
            assert!(
                !is_public_ipv4(private.parse().unwrap()),
                "{private} 不应视为公网地址"
            );
        }
    }

    #[test]
    fn doh_json_is_filtered_and_deduped() {
        let body = r#"{
            "Status": 0,
            "Answer": [
                {"type": 5, "data": "github.com."},
                {"type": 1, "data": "140.82.112.3"},
                {"type": 1, "data": "10.0.0.1"},
                {"type": 1, "data": "140.82.112.3"},
                {"type": 1, "data": "185.199.108.133"}
            ]
        }"#;
        assert_eq!(
            parse_doh_answers(body),
            vec![
                "140.82.112.3".parse::<Ipv4Addr>().unwrap(),
                "185.199.108.133".parse::<Ipv4Addr>().unwrap()
            ]
        );
        assert!(parse_doh_answers("not json").is_empty());
        assert!(parse_doh_answers(r#"{"Status":2}"#).is_empty());
    }

    #[test]
    fn block_roundtrip_keeps_user_lines() {
        let user = "127.0.0.1 localhost\n# my note\n";
        let entries = vec![
            (
                "github.com".to_string(),
                vec!["140.82.112.3".parse().unwrap()],
            ),
            (
                "raw.githubusercontent.com".to_string(),
                vec![
                    "185.199.108.133".parse().unwrap(),
                    "185.199.109.133".parse().unwrap(),
                ],
            ),
        ];
        let block = render_block(&entries);
        let combined = format!("{block}{user}");
        assert!(combined.starts_with(BEGIN_MARK));
        assert!(combined.contains("185.199.109.133 raw.githubusercontent.com"));
        assert_eq!(
            parse_block(&combined),
            vec![
                ("140.82.112.3".parse().unwrap(), "github.com".to_string()),
                (
                    "185.199.108.133".parse().unwrap(),
                    "raw.githubusercontent.com".to_string()
                ),
                (
                    "185.199.109.133".parse().unwrap(),
                    "raw.githubusercontent.com".to_string()
                ),
            ]
        );
        assert_eq!(strip_block(&combined), user);

        // 重复应用不会叠加块。
        let twice = format!("{}{}", render_block(&entries), strip_block(&combined));
        assert_eq!(twice, combined);
    }

    #[test]
    fn apply_and_remove_hosts_in_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(
            dir.path(),
            dir.path().join("home"),
            dir.path().join("config"),
            "https://test/",
        );
        std::fs::create_dir_all(paths.hosts_file.parent().unwrap()).unwrap();
        std::fs::write(&paths.hosts_file, "127.0.0.1 localhost\n").unwrap();

        let entries = vec![(
            "github.com".to_string(),
            vec!["140.82.112.3".parse().unwrap()],
        )];
        assert!(apply_hosts(&paths, &entries).unwrap());
        assert!(!apply_hosts(&paths, &entries).unwrap());
        let text = std::fs::read_to_string(&paths.hosts_file).unwrap();
        assert!(text.contains(BEGIN_MARK));
        assert!(text.ends_with("127.0.0.1 localhost\n"));
        assert_eq!(hosts_entries(&paths).len(), 1);

        assert!(remove_hosts(&paths).unwrap());
        assert_eq!(
            std::fs::read_to_string(&paths.hosts_file).unwrap(),
            "127.0.0.1 localhost\n"
        );
        assert!(!remove_hosts(&paths).unwrap());
    }

    #[test]
    fn render_empty_means_no_block() {
        assert_eq!(render_block(&[]), "");
        assert_eq!(
            strip_block("127.0.0.1 localhost\n"),
            "127.0.0.1 localhost\n"
        );
    }
}
