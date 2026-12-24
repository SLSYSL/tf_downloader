#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! THE FINALS 下载器
//!
//! - UI：`cpui`（CPU 渲染的即时模式 GUI）
//! - 下载：`steam-depot-downloader-mod`（用户提供 depot 密钥 + 清单文件）
//! - 清单：`assets/` 下的原始 `.manifest` 在编译期 `include_bytes!` 嵌入 exe
//!
//! 命令行：`tf_downloader.exe --dir <目录> [--log <文件>] [--proxy <URL>]` 可跳过文件夹选择框
//! 直接开始下载；也可以在 exe 旁放 `download-target.txt`（第一行=目录，第二行=日志，
//! 第三行可选=代理 URL，如 http://127.0.0.1:7890），无参数双击即自动下载。
//! 网络失败会每 30 秒自动重试（轮流使用 Steam 目录 API 与内置 CDN 列表），取消随时有效。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use cpui::{App, FileDialog, FileDialogOutcome, IconName, Locale, Options, Ui, Waker};
use steam_depot_downloader_mod::{
    CdnServer, DepotDownloader, DepotManifest, DownloadReport, DownloadRequest, ProgressEvent,
};

/// THE FINALS 的 Steam App ID。
const APP_ID: u32 = 2073850;
const APP_NAME: &str = "THE FINALS";

/// 编译期嵌入进 exe 的清单：文件名约定为 `<depot_id>_<manifest_gid>.manifest`。
/// 以后要加新的 depot，往 assets/ 放清单并在这里追加一行即可。
const EMBEDDED_MANIFESTS: &[(&str, &[u8])] = &[(
    "2073851_6652010567937901044.manifest",
    include_bytes!("../assets/2073851_6652010567937901044.manifest"),
)];

/// 用户提供的 depot 密钥（64 位十六进制），按其标注的编号登记。
/// 启动时会对加密清单逐一试解密文件名，自动选出真正匹配的那把，
/// 因此标注有误也不会用错密钥。
const DEPOT_KEYS: &[(u32, &str)] = &[
    (
        2073851,
        "0ac69706a0ad749c7111eeb755df5595603cd8ba035b220276b7f32bca7a9e99",
    ),
    (
        2073850,
        "476468a3f5dd1f8f6ac2355d3622c96086c5927eb59ba761a02801591a2adb8f",
    ),
];

/// Steam 目录 API（api.steampowered.com）不可达时使用的内置 SteamPipe CDN 主机。
/// 引擎会按顺序轮询并跳过失败的主机。
///
/// 顺序遵循 depotdownloader C# 原版的服务器选择思想：就近/优先级高的节点排前面，
/// 失败后继续尝试下一个。中国大陆节点（已通过 DNS 验证可解析）排在最前，优先
/// 尝试就近下载；若中国节点不可达或返回 403（中国 CDN 通常需要 CDN auth token，
/// 本程序不登录 Steam 无法获取，见 steam-depot-downloader issue #424），则继续
/// fallback 到海外节点，避免在单一失效节点上反复打转。
const FALLBACK_CDN_HOSTS: &[&str] = &[
    // 中国大陆就近节点（优先尝试）
    "dl.steam.clngaa.com",
    "st.dl.bscstorage.net",
    "trts.baishancdnx.cn",
    "xz.pphimalayanrt.com",
    // 海外节点（fallback，按地理就近度大致排序）
    "cache1-hkg1.steamcontent.com",
    "cache1-sto1.steamcontent.com",
    "cache1-fra1.steamcontent.com",
    "cache1-fra2.steamcontent.com",
    "cache1-iad1.steamcontent.com",
    "cache1-lax1.steamcontent.com",
    "cache1-ord1.steamcontent.com",
    "cache1-lhr1.steamcontent.com",
    "cache1-ams1.steamcontent.com",
    "cache1-par1.steamcontent.com",
    "cache1-seo1.steamcontent.com",
    "cache1-syd1.steamcontent.com",
    "cache1-dxb1.steamcontent.com",
    "cache1-bom1.steamcontent.com",
    "cache1-gru1.steamcontent.com",
    "cache1-yyz1.steamcontent.com",
    "cache1-dfw1.steamcontent.com",
    "cache1-sea1.steamcontent.com",
    "cache1-atl1.steamcontent.com",
    "cache1-mad1.steamcontent.com",
];

fn fallback_cdn_servers() -> Vec<CdnServer> {
    FALLBACK_CDN_HOSTS
        .iter()
        .filter_map(|host| CdnServer::https(host).ok())
        .collect()
}

// ---------------------------------------------------------------------------
// 嵌入清单的解析与密钥配对
// ---------------------------------------------------------------------------

struct DepotEntry {
    /// 清单文件名里的 depot 编号（`<depot>_...`）。
    #[allow(dead_code)]
    labeled_depot: u32,
    file_name: &'static str,
    manifest: &'static [u8],
    /// 下载这份清单所用的密钥。
    key: &'static str,
    key_note: String,
    /// 清单元数据里的 depot id。
    depot_id: u32,
    manifest_gid: u64,
    created_unix: u32,
    files: usize,
    bytes_total: u64,
}

fn key_hint(key: &str) -> String {
    let len = key.len();
    format!("…{}", &key[len.saturating_sub(6)..])
}

/// 解析全部内嵌清单，并为每份清单选出密钥。
fn load_depots() -> Result<Vec<DepotEntry>, String> {
    let mut entries = Vec::new();
    for (name, bytes) in EMBEDDED_MANIFESTS {
        let labeled_depot = name
            .split('_')
            .next()
            .and_then(|id| id.parse::<u32>().ok())
            .ok_or_else(|| format!("清单文件名 {name} 不符合 <depot>_<gid>.manifest 约定"))?;

        let parsed =
            DepotManifest::from_bytes(bytes).map_err(|e| format!("解析清单 {name} 失败: {e}"))?;

        let (key, key_note) = if parsed.filenames_encrypted() {
            // 文件名已加密：逐把试解密，能解开的就是这把 depot 的密钥。
            let mut failures = Vec::new();
            let mut found = None;
            for (_, candidate) in DEPOT_KEYS {
                let probe = DepotManifest::from_bytes(bytes);
                let probe = match probe {
                    Ok(mut m) => {
                        let r = m.decrypt_filenames(candidate);
                        r.map(|_| ())
                    }
                    Err(e) => Err(e),
                };
                match probe {
                    Ok(()) => {
                        found = Some(*candidate);
                        break;
                    }
                    Err(e) => failures.push(format!("密钥 {}: {e}", key_hint(candidate))),
                }
            }
            match found {
                Some(k) => (
                    k,
                    format!("密钥 {} 已通过文件名解密校验", key_hint(k)),
                ),
                None => {
                    return Err(format!(
                        "清单 {name} 的文件名已加密，但没有一把已知密钥能解开（{}）",
                        failures.join("；")
                    ))
                }
            }
        } else {
            // 文件名未加密：按用户标注的编号取密钥。
            match DEPOT_KEYS.iter().find(|(id, _)| *id == labeled_depot) {
                Some((_, k)) => (
                    *k,
                    format!("文件名未加密，按标注使用密钥 {}", key_hint(k)),
                ),
                None => (
                    DEPOT_KEYS[0].1,
                    "文件名未加密，未找到对应标注的密钥，使用第一把".to_owned(),
                ),
            }
        };

        entries.push(DepotEntry {
            labeled_depot,
            file_name: name,
            manifest: bytes,
            key,
            key_note,
            depot_id: parsed.depot_id(),
            manifest_gid: parsed.manifest_gid(),
            created_unix: parsed.creation_unix(),
            files: parsed.files().len(),
            bytes_total: parsed.total_size_uncompressed(),
        });
    }
    Ok(entries)
}

/// 简易日志：`--log <文件>` 时把关键事件与定期进度追加写入文件，并保留在内存中供 GUI 滚动显示。
struct Logger {
    file: Mutex<Option<std::fs::File>>,
    /// 内存中保留的最近日志条目（GUI 可滚动展示）。
    entries: Mutex<Vec<String>>,
}

impl Logger {
    fn open(path: Option<PathBuf>) -> Logger {
        let file = path.and_then(|path| {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .ok()
        });
        Logger {
            file: Mutex::new(file),
            entries: Mutex::new(Vec::new()),
        }
    }

    fn log(&self, line: impl std::fmt::Display) {
        use std::io::Write as _;
        let secs = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs() as i64;
        let message = format!("[{}] {}", fmt_utc_secs(secs), line);
        if let Some(file) = &mut *self.file.lock().unwrap() {
            let _ = writeln!(file, "{}", message);
            let _ = file.flush();
        }
        let mut entries = self.entries.lock().unwrap();
        entries.push(message);
        let len = entries.len();
        if len > MAX_LOG_ENTRIES {
            entries.drain(..len - MAX_LOG_ENTRIES);
        }
    }

    /// 返回当前所有内存日志条目（副本），供 GUI 渲染。
    fn entries(&self) -> Vec<String> {
        self.entries.lock().unwrap().clone()
    }
}

/// 内存日志最多保留的条目数，超过后丢弃最旧的。
const MAX_LOG_ENTRIES: usize = 5000;

/// 命令行参数：`--dir <目录>` 跳过文件夹选择框直接开始下载；`--log <文件>` 记录日志；
/// `--proxy <URL>` 走代理（如 http://127.0.0.1:7890）；
/// `--max-downloads <N>` 并发下载数（默认 128，宽带大的可调大）。
struct LaunchArgs {
    dir: Option<PathBuf>,
    log: Option<PathBuf>,
    proxy: Option<String>,
    max_downloads: Option<usize>,
}

fn parse_args() -> LaunchArgs {
    let mut args = LaunchArgs {
        dir: None,
        log: None,
        proxy: None,
        max_downloads: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--dir" => args.dir = it.next().map(PathBuf::from),
            "--log" => args.log = it.next().map(PathBuf::from),
            "--proxy" => args.proxy = it.next().map(String::from),
            "--max-downloads" => args.max_downloads = it.next().and_then(|v| v.parse().ok()),
            other => {
                if args.dir.is_none() && !other.starts_with('-') {
                    args.dir = Some(PathBuf::from(other));
                }
            }
        }
    }

    // 边车文件触发：exe 旁放 download-target.txt（第一行=下载目录，
    // 第二行可选=日志路径，第三行可选=代理 URL），无参数启动时也进入自动下载模式。
    if args.dir.is_none() {
        if let Ok(exe) = std::env::current_exe() {
            let sidecar = exe
                .parent()
                .unwrap_or_else(|| exe.as_path())
                .join("download-target.txt");
            if let Ok(text) = std::fs::read_to_string(&sidecar) {
                let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
                if let Some(dir) = lines.next() {
                    args.dir = Some(PathBuf::from(dir));
                    if args.log.is_none() {
                        args.log = lines.next().map(PathBuf::from);
                    }
                    if args.proxy.is_none() {
                        args.proxy = lines.next().filter(|p| !p.is_empty()).map(String::from);
                    }
                }
            }
        }
    }

    args
}

// ---------------------------------------------------------------------------
// 下载状态（UI 线程与下载线程共享）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// 等待用户选择位置。
    Idle,
    Downloading,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone)]
struct DownloadState {
    phase: Phase,
    /// 一句话状态（“正在校验已有文件…”等）。
    message: String,
    current_file: String,
    files_done: u64,
    files_total: u64,
    /// 解压后总字节（来自 DepotStarted / 清单元数据）。
    bytes_total: u64,
    /// 累计就位字节（解压后，含校验复用）。
    bytes_done: u64,
    /// 累计网络传输字节（压缩后）。
    net_bytes: u64,
    /// 解压字节/秒（指数平滑）。
    speed: f64,
    /// 磁盘读取字节/秒（文件校验阶段，指数平滑）。
    disk_speed: f64,
    out_dir: Option<PathBuf>,
    error: Option<String>,
    duration: Option<Duration>,
    /// 取消下载的闭包（包住 CancellationToken，避免直接依赖 tokio-util）。
    cancel: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl DownloadState {
    fn new(files_total: u64, bytes_total: u64) -> Self {
        DownloadState {
            phase: Phase::Idle,
            message: String::new(),
            current_file: String::new(),
            files_done: 0,
            files_total,
            bytes_total,
            bytes_done: 0,
            net_bytes: 0,
            speed: 0.0,
            disk_speed: 0.0,
            out_dir: None,
            error: None,
            duration: None,
            cancel: None,
        }
    }
}

struct Shared {
    state: Mutex<DownloadState>,
    /// 上次请求重绘的时间（毫秒），用于节流。
    last_wake_ms: AtomicU64,
    /// 可选的文件日志。
    logger: Logger,
    /// 用户请求取消（跨重试轮次有效）。
    cancel_flag: AtomicBool,
}

fn now_ms() -> u64 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_millis() as u64
}

impl Shared {
    fn new(files_total: u64, bytes_total: u64, log_path: Option<PathBuf>) -> Self {
        Shared {
            state: Mutex::new(DownloadState::new(files_total, bytes_total)),
            last_wake_ms: AtomicU64::new(0),
            logger: Logger::open(log_path),
            cancel_flag: AtomicBool::new(false),
        }
    }

    fn snapshot(&self) -> DownloadState {
        self.state.lock().unwrap().clone()
    }

    /// 请求 UI 重绘；`force` 用于状态切换等里程碑事件，普通进度按 90ms 节流。
    fn wake(&self, waker: &Waker, force: bool) {
        let now = now_ms();
        if force {
            self.last_wake_ms.store(now, Ordering::Relaxed);
            waker.wake();
            return;
        }
        let last = self.last_wake_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= 90 {
            self.last_wake_ms.store(now, Ordering::Relaxed);
            waker.wake();
        }
    }
}

// ---------------------------------------------------------------------------
// 下载线程
// ---------------------------------------------------------------------------

fn start_download(shared: &Arc<Shared>, waker: Waker, out_dir: PathBuf, depots: &[DepotEntry], max_downloads: usize) {
    {
        let mut st = shared.state.lock().unwrap();
        st.phase = Phase::Downloading;
        st.message = "正在准备下载…".to_owned();
        st.error = None;
        st.duration = None;
        st.speed = 0.0;
        st.bytes_done = 0;
        st.net_bytes = 0;
        st.files_done = 0;
        st.current_file.clear();
        st.out_dir = Some(out_dir.clone());
    }
    shared.cancel_flag.store(false, Ordering::Relaxed);
    shared.logger.log(format_args!(
        "开始下载 → {}（{} 个 depot）",
        out_dir.display(),
        depots.len()
    ));
    waker.wake();

    let shared = Arc::clone(shared);
    // 每份清单配启动时实测选出的那把密钥。
    let pairs: Vec<(Vec<u8>, String)> = depots
        .iter()
        .map(|d| (d.manifest.to_vec(), d.key.to_owned()))
        .collect();
    std::thread::Builder::new()
        .name("tf-download".to_owned())
        .spawn(move || run_download(shared, waker, out_dir, pairs, max_downloads))
        .expect("无法启动下载线程");
}

/// 一次下载尝试（可能包含多轮重试）的最终结果。
enum AttemptOutcome {
    Success(DownloadReport),
    Cancelled,
    Failed(String),
}

/// 该错误是否值得重试：解密/配置类错误是永久性的，网络类错误重试有意义。
fn is_retryable(err: &str) -> bool {
    let l = err.to_lowercase();
    !(l.contains("decrypt") || l.contains("invalid") || l.contains("参数") || l.contains("config"))
}

fn run_download(
    shared: Arc<Shared>,
    waker: Waker,
    out_dir: PathBuf,
    pairs: Vec<(Vec<u8>, String)>,
    max_downloads: usize,
) {
    let started = Instant::now();

    // steam-depot-downloader-mod 的 download() 需要运行在 tokio 运行时里；
    // 这里在独立线程上建一个单线程运行时，不干扰 UI 事件循环。
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            finish(
                &shared,
                &waker,
                started,
                AttemptOutcome::Failed(format!("无法创建异步运行时: {e}")),
            );
            return;
        }
    };

    let outcome = runtime.block_on(async {
        // 轮流尝试两种服务器来源：Steam 目录 API（被阻断时失败）与
        // 内置 CDN 主机列表（API 不可用时的兜底）。
        let mut attempt = 0u32;
        // 服务器来源选择：优先使用 Steam 目录 API（可返回地理就近节点，含中国节点）；
        // 目录 API 失效后改用内置 CDN 列表并持续使用，每隔 REPROBE_DIRECTORY_EVERY
        // 次 fallback 失败重新探测一次目录 API，避免反复浪费时间在已失效的接口上。
        const REPROBE_DIRECTORY_EVERY: u32 = 3;
        #[derive(Copy, Clone)]
        enum Source { Directory, Fallback(u32) }
        let mut source = Source::Directory;
        'outer: loop {
            if shared.cancel_flag.load(Ordering::Relaxed) {
                break AttemptOutcome::Cancelled;
            }
            attempt += 1;
            {
                let mut st = shared.state.lock().unwrap();
                st.phase = Phase::Downloading;
                st.error = None;
                st.bytes_done = 0;
                st.net_bytes = 0;
                st.files_done = 0;
                st.speed = 0.0;
                st.message = format!(
                    "第 {attempt} 次尝试（{}）…",
                    match source { Source::Directory => "目录 API", Source::Fallback(_) => "内置 CDN 列表" }
                );
            }
            shared.wake(&waker, true);

            let request = match DownloadRequest::builder()
                .app_id(APP_ID)
                .depots(pairs.clone())
                .output_dir(&out_dir)
                // 提高并发数（默认 128，宽带大的可用 --max-downloads 调大），单文件多块并行拉取，提升下载速度。
                .max_downloads(max_downloads)
                .build()
            {
                Ok(r) => r,
                Err(e) => break AttemptOutcome::Failed(format!("下载参数无效: {e}")),
            };

            let downloader = match source {
                Source::Directory => DepotDownloader::new(),
                Source::Fallback(_) => DepotDownloader::builder()
                    .cdn_servers(fallback_cdn_servers())
                    .build(),
            };
            let downloader = match downloader {
                Ok(d) => d,
                Err(e) => break AttemptOutcome::Failed(format!("初始化下载器失败: {e}")),
            };

            let mut handle = downloader.download(request);

            // 给取消按钮一个不依赖 tokio-util 类型的入口。
            {
                let token = handle.cancellation_token();
                shared.state.lock().unwrap().cancel = Some(Arc::new(move || token.cancel()));
            }

            let mut last_bytes = 0u64;
            let mut last_tick = Instant::now();
            let mut last_log = Instant::now();
            let mut finished = false;

            while let Some(event) = handle.events().recv().await {
                let force = {
                    let mut st = shared.state.lock().unwrap();
                    match event {
                        ProgressEvent::ServerListLoaded { servers } => {
                            st.message = format!("已获取 CDN 服务器（{servers} 个）");
                            shared
                                .logger
                                .log(format_args!("CDN 服务器就绪（{servers} 个）"));
                            true
                        }
                        ProgressEvent::CdnLatencyProbed { results } => {
                            let mut lines = vec!["CDN 延迟探测结果：".to_owned()];
                            for (host, latency_ms) in &results {
                                let mark = if *latency_ms == u64::MAX {
                                    "不可达".to_owned()
                                } else {
                                    format!("{latency_ms} ms")
                                };
                                lines.push(format!("  {host}: {mark}"));
                            }
                            let detail = lines.join("\n");
                            st.message = "CDN 延迟探测完成".to_owned();
                            shared.logger.log(format_args!("{detail}"));
                            true
                        }
                        ProgressEvent::ManifestLoaded {
                            depot_id,
                            manifest_gid,
                            ..
                        } => {
                            st.message =
                                format!("清单已解析（depot {depot_id}，{manifest_gid}）");
                            shared.logger.log(format_args!(
                                "清单已解析（depot {depot_id}，{manifest_gid}）"
                            ));
                            true
                        }
                        ProgressEvent::DepotStarted {
                            files_total,
                            bytes_total,
                            ..
                        } => {
                            st.files_total = files_total as u64;
                            st.bytes_total = bytes_total;
                            st.message = "开始下载…".to_owned();
                            shared.logger.log(format_args!(
                                "depot 开始：{files_total} 个文件，解压后 {}",
                                fmt_size(bytes_total)
                            ));
                            true
                        }
                        ProgressEvent::FileVerifying { path, .. } => {
                            st.current_file = path.display().to_string();
                            st.message = "正在校验已有文件…".to_owned();
                            false
                        }
                        ProgressEvent::DiskSpeedMeasured {
                            path,
                            bytes_read,
                            elapsed_ms,
                            speed_bps,
                            ..
                        } => {
                            st.current_file = path.display().to_string();
                            let inst = speed_bps as f64;
                            st.disk_speed = if st.disk_speed <= 0.0 {
                                inst
                            } else {
                                st.disk_speed * 0.7 + inst * 0.3
                            };
                            shared.logger.log(format_args!(
                                "磁盘校验 {}：读取 {}，耗时 {} ms，{}",
                                path.display(),
                                fmt_size(bytes_read),
                                elapsed_ms,
                                fmt_size(speed_bps as u64) + "/s"
                            ));
                            false
                        }
                        ProgressEvent::FileStarted { path, .. } => {
                            st.current_file = path.display().to_string();
                            false
                        }
                        ProgressEvent::ChunkCompleted {
                            total_downloaded,
                            total_uncompressed,
                            ..
                        } => {
                            st.net_bytes = total_downloaded;
                            st.bytes_done = total_uncompressed;
                            let now = Instant::now();
                            let dt = now - last_tick;
                            if dt >= Duration::from_millis(250) {
                                let inst = (total_uncompressed.saturating_sub(last_bytes))
                                    as f64
                                    / dt.as_secs_f64();
                                st.speed = if st.speed <= 0.0 {
                                    inst
                                } else {
                                    st.speed * 0.7 + inst * 0.3
                                };
                                last_bytes = total_uncompressed;
                                last_tick = now;
                            }
                            if now - last_log >= Duration::from_secs(10) {
                                last_log = now;
                                let pct = if st.bytes_total > 0 {
                                    format!(
                                        "{:.1}%",
                                        st.bytes_done as f64 / st.bytes_total as f64 * 100.0
                                    )
                                } else {
                                    "…".to_owned()
                                };
                                shared.logger.log(format_args!(
                                    "进度 {pct} · 就位 {}/{} · 网络 {} · {}/s · 文件 {}/{}",
                                    fmt_size(st.bytes_done),
                                    fmt_size(st.bytes_total),
                                    fmt_size(st.net_bytes),
                                    fmt_speed(st.speed),
                                    st.files_done,
                                    st.files_total
                                ));
                            }
                            false
                        }
                        ProgressEvent::FileCompleted { path, .. } => {
                            st.files_done += 1;
                            shared.logger.log(format_args!(
                                "文件完成 {}/{}：{}",
                                st.files_done,
                                st.files_total,
                                path.display()
                            ));
                            true
                        }
                        ProgressEvent::DepotCompleted { downloaded_bytes, .. } => {
                            st.message = format!(
                                "depot 下载完成（网络传输 {}）",
                                fmt_size(downloaded_bytes)
                            );
                            shared.logger.log(format_args!(
                                "depot 下载完成（网络传输 {downloaded_bytes} 字节）"
                            ));
                            true
                        }
                        ProgressEvent::DepotFailed { error, .. } => {
                            shared.logger.log(format_args!("depot 失败：{error}"));
                            st.error = Some(error);
                            true
                        }
                        ProgressEvent::Finished { .. } => {
                            shared.logger.log("引擎报告全部完成");
                            finished = true;
                            true
                        }
                    }
                };
                shared.wake(&waker, force);
                if finished {
                    break;
                }
            }

            let cancelled = handle.is_cancelled()
                || shared.cancel_flag.load(Ordering::Relaxed);
            let result = match handle.join().await {
                Ok(report) => Ok(report),
                Err(e) => {
                    if cancelled {
                        Err("__cancelled__".to_owned())
                    } else {
                        Err(e.to_string())
                    }
                }
            };

            match result {
                Ok(report) => {
                    if !report.has_failures() {
                        break AttemptOutcome::Success(report);
                    }
                    let msg = report
                        .failed()
                        .map(|d| {
                            format!(
                                "depot {}: {}",
                                d.depot_id
                                    .map(|id| id.to_string())
                                    .unwrap_or_else(|| "?".into()),
                                d.error.as_deref().unwrap_or("未知错误")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("；");
                    shared.logger.log(format_args!("第 {attempt} 次尝试失败：{msg}"));
                    if !is_retryable(&msg) {
                        shared.logger.log("该错误无法通过重试解决，停止。");
                        break AttemptOutcome::Failed(msg);
                    }
                }
                Err(e) => {
                    if e == "__cancelled__" {
                        break AttemptOutcome::Cancelled;
                    }
                    shared.logger.log(format_args!("第 {attempt} 次尝试失败：{e}"));
                    if !is_retryable(&e) {
                        shared.logger.log("该错误无法通过重试解决，停止。");
                        break AttemptOutcome::Failed(e);
                    }
                }
            }

            // 网络类失败：选择下一次尝试的服务器来源，等待后重试（期间随时可取消）。
            match &mut source {
                Source::Directory => {
                    // 目录 API 不可达：切换到内置 CDN 列表并持续使用。
                    source = Source::Fallback(0);
                    shared.logger.log("目录 API 不可达，已切换到内置 CDN 列表，10 秒后自动重试…");
                }
                Source::Fallback(n) => {
                    *n += 1;
                    if *n >= REPROBE_DIRECTORY_EVERY {
                        // 已连续多次 fallback 失败，重新探测目录 API（可能已恢复）。
                        source = Source::Directory;
                        shared.logger.log("内置 CDN 列表亦不可达，10 秒后重新探测目录 API 并重试…");
                    } else {
                        shared.logger.log(format!(
                            "内置 CDN 列表不可达（已连续 {} 次），10 秒后自动重试…",
                            *n
                        ));
                    }
                }
            }
            let mut waited = 0u32;
            while waited < 20 {
                if shared.cancel_flag.load(Ordering::Relaxed) {
                    break 'outer AttemptOutcome::Cancelled;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                waited += 1;
                {
                    let mut st = shared.state.lock().unwrap();
                    let (src, remain) = match &source {
                        Source::Directory => ("目录 API", 0),
                        Source::Fallback(n) => ("内置 CDN 列表", REPROBE_DIRECTORY_EVERY.saturating_sub(*n)),
                    };
                    st.message = format!(
                        "网络不可用，{} 秒后进行第 {} 次尝试（{}，还剩 {} 次 fallback 尝试）…",
                        (20 - waited) / 2,
                        attempt + 1,
                        src,
                        remain
                    );
                }
                shared.wake(&waker, false);
            }
        }
    });

    finish(&shared, &waker, started, outcome);
}

fn finish(
    shared: &Shared,
    waker: &Waker,
    started: Instant,
    outcome: AttemptOutcome,
) {
    let duration = started.elapsed();
    {
        let mut st = shared.state.lock().unwrap();
        st.cancel = None;
        st.duration = Some(duration);
        match outcome {
            AttemptOutcome::Success(report) => {
                if report.has_failures() {
                    st.phase = Phase::Failed;
                    st.error = Some(
                        report
                            .failed()
                            .map(|d| {
                                format!(
                                    "depot {}: {}",
                                    d.depot_id.map(|id| id.to_string())
                                        .unwrap_or_else(|| "?".into()),
                                    d.error.as_deref().unwrap_or("未知错误")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("；"),
                    );
                    st.message = "下载失败".to_owned();
                } else {
                    st.phase = Phase::Completed;
                    st.error = None;
                    st.message = "下载完成".to_owned();
                }
            }
            AttemptOutcome::Cancelled => {
                st.phase = Phase::Cancelled;
                st.message = "已取消下载".to_owned();
            }
            AttemptOutcome::Failed(e) => {
                st.phase = Phase::Failed;
                st.error = Some(e);
                st.message = "下载失败".to_owned();
            }
        }
    }
    {
        let st = shared.state.lock().unwrap();
        shared.logger.log(format_args!(
            "结束：{:?} · 用时 {} · 网络 {} · 错误 {:?}",
            st.phase,
            fmt_duration(duration),
            fmt_size(st.net_bytes),
            st.error
        ));
    }
    waker.wake();
}

// ---------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------

struct DownloaderApp {
    depots: Result<Vec<DepotEntry>, String>,
    shared: Arc<Shared>,
    waker: Option<Waker>,
    /// `--dir` 自动模式：首帧直接开始下载。
    auto_dir: Option<PathBuf>,
    /// 并发下载块数，宽带大的可调大。
    max_downloads: usize,
}

impl DownloaderApp {
    fn totals(depots: &[DepotEntry]) -> (usize, u64) {
        (
            depots.iter().map(|d| d.files).sum(),
            depots.iter().map(|d| d.bytes_total).sum(),
        )
    }
}

impl App for DownloaderApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if self.waker.is_none() {
            self.waker = Some(ui.waker());
        }

        // 自动模式（--dir <目录>）：首帧直接开始下载。
        if let (Some(dir), Some(waker)) = (self.auto_dir.take(), self.waker.clone()) {
            match self.depots.as_ref() {
                Ok(depots) => match std::fs::create_dir_all(&dir) {
                    Ok(()) => start_download(&self.shared, waker, dir, depots, self.max_downloads),
                    Err(e) => {
                        let mut st = self.shared.state.lock().unwrap();
                        st.error = Some(format!("无法创建目录 {}: {e}", dir.display()));
                        self.shared.logger.log(format_args!("自动启动失败: {e}"));
                    }
                },
                Err(e) => {
                    let mut st = self.shared.state.lock().unwrap();
                    st.error = Some(e.clone());
                    self.shared.logger.log(format_args!("自动启动失败: {e}"));
                }
            }
        }

        ui.column().w_fill().p(24).gap(10).children(|ui| {
            ui.heading(format_args!("{APP_NAME} 下载器"));

            match &self.depots {
                Err(e) => {
                    ui.text(format_args!("⚠ {e}"));
                }
                Ok(depots) => {
                    let (files, bytes) = Self::totals(depots);
                    ui.text(format_args!(
                        "{APP_NAME}（App {APP_ID}）· {} 个 depot · 共 {files} 个文件 · 解压后约 {}",
                        depots.len(),
                        fmt_size(bytes)
                    ))
                    .muted();
                    for d in depots {
                        ui.text(format_args!(
                            "Depot {} · 清单 {}（gid {}）· 生成于 {} · {}",
                            d.depot_id,
                            d.file_name,
                            d.manifest_gid,
                            fmt_unix(d.created_unix).unwrap_or_else(|| "未知".into()),
                            d.key_note
                        ))
                        .muted();
                    }
                }
            }

            let snap = self.shared.snapshot();
            match snap.phase {
                Phase::Idle => self.ui_idle(ui),
                Phase::Downloading => self.ui_downloading(ui, &snap),
                Phase::Completed => self.ui_completed(ui, &snap),
                Phase::Failed => self.ui_failed(ui, &snap),
                Phase::Cancelled => self.ui_cancelled(ui),
            }

            // 可滚动日志面板（始终显示在底部）。
            ui.separator();
            ui.heading("日志").text_sm();
            let log_entries = self.shared.logger.entries();
            ui.scroll()
                .w_fill()
                .h(120)
                .bg_muted()
                .rounded_md()
                .p(8)
                .gap(2)
                .mono()
                .text_sm()
                .stick_to_end()
                .children(|ui| {
                    for entry in &log_entries {
                        ui.text(format_args!("{}", entry));
                    }
                });
        });
    }
}

impl DownloaderApp {
    fn primary_key(&self) -> Option<&'static str> {
        self.depots.as_ref().ok().and_then(|d| d.first()).map(|d| d.key)
    }

    fn ui_idle(&mut self, ui: &mut Ui<'_>) {
        let snap = self.shared.snapshot();
        if let Some(err) = snap.error {
            ui.text(format_args!("⚠ {err}"));
        }
        if let Some(dir) = &snap.out_dir {
            ui.text(format_args!("上次位置：{}", dir.display())).muted();
        }
        let ready = self.primary_key().is_some();
        if ui
            .button("选择安装位置并下载")
            .primary()
            .icon(IconName::Download)
            .large()
            .w_fill()
            .disabled(!ready)
            .clicked()
        {
            ui.show_file_dialog(
                "dest",
                FileDialog::open_folder().title(format!("选择 {APP_NAME} 的安装位置")),
            );
        }
        ui.text("点击后会弹出文件夹选择对话框；再次下载同一目录时只校验/补齐差异文件。")
            .muted();

        // 文件夹选择框的返回值（在它关闭的那一帧出现）。
        if let Some([dir]) = ui.file_dialog_result("dest") {
            if let Some(waker) = self.waker.clone() {
                if let Ok(depots) = self.depots.as_ref() {
                    start_download(&self.shared, waker, dir.clone(), depots, self.max_downloads);
                }
            }
        } else if matches!(
            ui.file_dialog_outcome("dest"),
            Some(FileDialogOutcome::Unavailable)
        ) {
            let mut st = self.shared.state.lock().unwrap();
            st.error = Some("系统无法打开文件夹选择对话框".to_owned());
        }
    }

    fn ui_downloading(&mut self, ui: &mut Ui<'_>, snap: &DownloadState) {
        let fraction = if snap.bytes_total > 0 {
            Some(snap.bytes_done as f64 / snap.bytes_total as f64)
        } else {
            None
        };
        ui.progress(fraction);

        let pct = match fraction {
            Some(f) => format!("{:.1}%", f * 100.0),
            None => "…".to_owned(),
        };
        ui.text(format_args!(
            "{pct} · 已就位 {} / {}（网络传输 {}）· {}",
            fmt_size(snap.bytes_done),
            fmt_size(snap.bytes_total),
            fmt_size(snap.net_bytes),
            if snap.disk_speed > 0.0 {
                format!("磁盘 {}", fmt_speed(snap.disk_speed))
            } else {
                fmt_speed(snap.speed)
            },
        ))
        .muted();
        ui.text(format_args!(
            "文件 {}/{} · {}",
            snap.files_done, snap.files_total, snap.message
        ))
        .muted();
        if !snap.current_file.is_empty() {
            ui.text(format_args!("当前：{}", shorten(&snap.current_file, 72)))
                .muted();
        }

        if ui.button("取消下载").danger().outline().clicked() {
            self.shared.cancel_flag.store(true, Ordering::Relaxed);
            if let Some(cancel) = &snap.cancel {
                cancel();
            }
            {
                let mut st = self.shared.state.lock().unwrap();
                st.message = "正在取消…".to_owned();
            }
            self.shared.wake(self.waker.as_ref().unwrap(), true);
        }
    }

    fn ui_completed(&mut self, ui: &mut Ui<'_>, snap: &DownloadState) {
        ui.text(format_args!(
            "✓ 下载完成，用时 {}（网络传输 {}）",
            fmt_duration(snap.duration.unwrap_or_default()),
            fmt_size(snap.net_bytes),
        ));
        if let Some(dir) = &snap.out_dir {
            ui.text(format_args!("已保存到 {}", dir.display())).muted();
            if ui
                .button("打开文件夹")
                .outline()
                .icon(IconName::FolderOpen)
                .clicked()
            {
                let _ = std::process::Command::new("explorer").arg(dir).spawn();
            }
        }
        if ui.button("再下载一次（校验差异）").ghost().clicked() {
            self.shared.state.lock().unwrap().phase = Phase::Idle;
        }
    }

    fn ui_failed(&mut self, ui: &mut Ui<'_>, snap: &DownloadState) {
        ui.text(format_args!("✗ {}", snap.message));
        if let Some(err) = &snap.error {
            ui.text(format_args!("{err}"));
        }
        ui.text("可重试；若反复失败，请检查密钥与清单是否匹配、网络是否可达 Steam CDN。")
            .muted();
        if ui.button("重试").primary().clicked() {
            let mut st = self.shared.state.lock().unwrap();
            st.phase = Phase::Idle;
            st.error = None;
        }
    }

    fn ui_cancelled(&mut self, ui: &mut Ui<'_>) {
        ui.text("已取消下载。已下载的部分会保留，重新下载时只补差异。").muted();
        if ui.button("重新下载").primary().clicked() {
            self.shared.state.lock().unwrap().phase = Phase::Idle;
        }
    }
}

fn main() -> Result<(), cpui::Error> {
    let args = parse_args();
    // 代理（--proxy 或边车第三行）：reqwest 默认读取这些环境变量；
    // 此时尚未创建任何线程，设置环境变量是安全的。
    if let Some(proxy) = &args.proxy {
        unsafe {
            std::env::set_var("HTTPS_PROXY", proxy);
            std::env::set_var("HTTP_PROXY", proxy);
        }
    }
    let depots = match load_depots() {
        Ok(depots) => {
            let (files, bytes) = DownloaderApp::totals(&depots);
            let shared = Arc::new(Shared::new(files as u64, bytes, args.log.clone()));
            if let Some(dir) = &args.dir {
                shared
                    .logger
                    .log(format_args!("命令行模式：目标目录 {}", dir.display()));
            }
            if let Some(proxy) = &args.proxy {
                shared.logger.log(format_args!("使用代理 {proxy}"));
            }
            Ok((depots, shared))
        }
        Err(e) => {
            // 清单/密钥有问题也要能打开窗口把错误讲清楚。
            let shared = Arc::new(Shared::new(0, 0, args.log.clone()));
            shared.logger.log(format_args!("清单/密钥校验失败: {e}"));
            Err(e)
        }
    };

    let (depots, shared) = match depots {
        Ok((depots, shared)) => (Ok(depots), shared),
        Err(e) => (Err(e), Arc::new(Shared::new(0, 0, None))),
    };

    let app = DownloaderApp {
        depots,
        shared,
        waker: None,
        auto_dir: args.dir,
        max_downloads: args.max_downloads.unwrap_or(128),
    };

    let options = Options::new(format!("{APP_NAME} 下载器"))
        .size(620, 420)
        .min_size(500, 340)
        .centered()
        .app_id("com.lanren.tfd")
        .locale(Locale::zh_cn());

    cpui::run(options, app)
}

// ---------------------------------------------------------------------------
// 格式化辅助
// ---------------------------------------------------------------------------

fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn fmt_speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec.is_finite() && bytes_per_sec > 0.0 {
        format!("{}/s", fmt_size(bytes_per_sec as u64))
    } else {
        "…".to_owned()
    }
}

fn fmt_duration(d: Duration) -> String {
    let total = d.as_secs();
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Unix 时间 → `YYYY-MM-DD HH:MM UTC`（标准库即可，不引入额外 crate）。
fn fmt_unix(unix: u32) -> Option<String> {
    if unix == 0 {
        return None;
    }
    let (y, m, d, hh, mm, _) = civil_utc(unix as i64);
    Some(format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02} UTC"))
}

/// Unix 秒 → (年, 月, 日, 时, 分, 秒) UTC（Howard Hinnant 的 civil_from_days 算法）。
fn civil_utc(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m as u32,
        d as u32,
        (rem / 3_600) as u32,
        ((rem % 3_600) / 60) as u32,
        (rem % 60) as u32,
    )
}

/// 日志时间戳：`YYYY-MM-DD HH:MM:SS UTC`。
fn fmt_utc_secs(secs: i64) -> String {
    let (y, m, d, hh, mm, ss) = civil_utc(secs);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC")
}

fn shorten(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let tail: String = s.chars().skip(count - max_chars).collect();
        format!("…{tail}")
    }
}

// ---------------------------------------------------------------------------
// 测试：校验内嵌清单可解析、密钥能配对（不影响发布产物）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_manifests_pair_with_keys() {
        let depots = load_depots().expect("内嵌清单应能解析并配对密钥");
        assert!(!depots.is_empty());
        for d in &depots {
            assert_eq!(d.depot_id, d.labeled_depot, "文件名 depot 编号应与元数据一致");
            assert!(d.files > 0, "{} 应包含文件", d.file_name);
            assert!(d.bytes_total > 0);
            println!(
                "depot {} gid {} files {} bytes {} key {} ({})",
                d.depot_id,
                d.manifest_gid,
                d.files,
                d.bytes_total,
                key_hint(d.key),
                d.key_note
            );
        }
    }
}
