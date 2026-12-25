# tf_downloader - Vendored Crate 修改记录

本文档记录了对 `vendor/steam-depot-downloader-mod` 的本地修改，方便后续同步上游或迁移到新项目时重新应用。

## 基础信息

| 项目 | 内容 |
|------|------|
| 被修改 crate | `steam-depot-downloader-mod` |
| 基础版本 | crates.io 0.2.0 |
| Vendored 路径 | `vendor/steam-depot-downloader-mod/` |
| 最后更新 | 2026-12-25 |
| 修改人 | lead |

---

## 修改原因

中国大陆地区连接 Steam CDN 时，存在以下问题：

1. **中国 CDN 节点返回 403**：因未登录 Steam 无法获取 CDN auth token，原版 crates 将 403 视为 fatal 导致直接 abort，无法尝试其他节点。
2. **节点选择不优化**：原版直接按目录 API 返回顺序使用 CDN 节点，不考虑实际网络延迟，中国大陆用户可能被分配到海外节点，导致下载速度极慢。
3. **缺少延迟探测反馈**：GUI 无法展示各 CDN 节点的实际延迟，用户无法判断当前使用的节点是否就近。

---

## 修改文件清单

| 文件 | 修改类型 | 主要内容 |
|------|---------|---------|
| `vendor/steam-depot-downloader-mod/src/error.rs` | 修改 | 403 HTTP 状态码旋转到下一个 CDN 服务器 |
| `vendor/steam-depot-downloader-mod/src/progress.rs` | 新增字段 | `ProgressEvent::CdnLatencyProbed` 枚举变体 |
| `vendor/steam-depot-downloader-mod/src/download.rs` | 修改 | 连接前 TCP 延迟探测 + 延迟排序 + 发送探测结果事件 |
| `src/main.rs` | 修改 | 处理 `CdnLatencyProbed` 事件，写入 GUI 日志面板 |

---

## 详细修改内容

### 1. `vendor/steam-depot-downloader-mod/src/error.rs`

**位置**: `Error::rotates_cdn_server()` 方法（约第 84-99 行）

**修改前**:
```rust
Error::HttpStatus { status, .. } => {
    matches!(status, 408 | 425 | 429 | 500..=599)
}
```

**修改后**:
```rust
Error::HttpStatus { status, .. } => {
    // 401/403/404 在原版 DepotDownloader 中是 fatal，因为那里会先通过
    // Steam 登录拿到 CDN auth token。本程序不登录 Steam，无法获取 auth
    // token，中国 CDN 节点若返回 403 表示该节点不可用，应继续尝试
    // 下一个服务器，而非直接 abort 整个下载。
    matches!(status, 403 | 408 | 425 | 429 | 500..=599)
}
```

**作用**:  
中国 CDN 节点（如 `dl.steam.clngaa.com`）在没有 CDN auth token 时通常返回 403 Forbidden。本程序不登录 Steam 客户端，无法获取 auth token，因此将 403 视为可旋转错误，自动尝试下一个节点，而不是直接 abort 整个下载。

---

### 2. `vendor/steam-depot-downloader-mod/src/progress.rs`

**位置**: `ProgressEvent` 枚举，`ServerListLoaded` 变体之后。

**修改前**:
```rust
/// The CDN server list is known (queried from Steam or supplied explicitly).
ServerListLoaded { servers: usize },
```

**修改后**:
```rust
/// The CDN server list is known (queried from Steam or supplied explicitly).
ServerListLoaded { servers: usize },

/// CDN latency probe results, sorted ascending by latency.
/// Each entry is `(host, latency_ms)`; `u64::MAX` means the probe failed.
CdnLatencyProbed { results: Vec<(String, u64)> },
```

**作用**:  
将 CDN 延迟探测结果通过进度事件传递给上层 UI，供日志面板显示各节点延迟。

---

### 3. `vendor/steam-depot-downloader-mod/src/download.rs`

**位置**: `DownloadEngine::run()` 方法，获取 CDN 服务器列表后、`CdnClient::new()` 之前（约第 250-290 行）。

**新增逻辑**:
```rust
// 连接前先测延迟，选延迟最低的（depotdownloader C# 原版逻辑：就近优先）。
// 只对来自目录 API 的服务器列表做延迟探测；显式指定的列表（LAN 缓存等）
// 尊重用户给定的顺序，不做重排。用 TCP 连接握手耗时作为延迟指标，
// 失败的服务器（含 DNS 解析失败、连接超时）排到最后，仍会被尝试。
if self.server_override.is_none() {
    use std::net::TcpStream;
    use std::time::Duration;
    let mut handles = Vec::with_capacity(servers.len());
    for server in servers.drain(..) {
        let addr = format!("{}:{}", server.host, server.port);
        handles.push(tokio::task::spawn_blocking(move || {
            let start = Instant::now();
            let ok = std::net::ToSocketAddrs::to_socket_addrs(&addr)
                .ok()
                .and_then(|mut addrs| addrs.next())
                .map(|socket_addr| TcpStream::connect_timeout(&socket_addr, Duration::from_secs(3)).is_ok())
                .unwrap_or(false);
            let elapsed_ms = start.elapsed().as_millis() as u64;
            (if ok { elapsed_ms } else { u64::MAX }, server)
        }));
    }
    let mut probes: Vec<(u64, CdnServer)> = Vec::with_capacity(handles.len());
    for handle in handles {
        if let Ok((latency, server)) = handle.await {
            probes.push((latency, server));
        }
    }
    probes.sort_by_key(|(latency, _)| *latency);
    // 把探测结果发给上层，以便在 GUI 日志里显示每个节点的延迟。
    let results: Vec<(String, u64)> = probes
        .iter()
        .map(|(latency, server)| (server.host.clone(), *latency))
        .collect();
    servers = probes.into_iter().map(|(_, s)| s).collect();
    self.emit(ProgressEvent::CdnLatencyProbed { results }).await;
}
let client = CdnClient::new(self.http.clone(), servers, app_id)?;
```

**作用**:  
在从 Steam 目录 API 获取 CDN 服务器列表后，先对每个节点做 TCP 握手延迟探测（3 秒超时，并行执行），按延迟从低到高排序，优先连接延迟最低的节点。探测结果通过 `CdnLatencyProbed` 事件发送，宿主 UI 可显示在日志面板中。

---

### 4. `src/main.rs`（主程序）

**位置**: `run_download()` 函数中的 `ProgressEvent` 事件匹配分支。

**修改内容**:

在事件循环中增加 `CdnLatencyProbed` 分支，将延迟探测结果写入 GUI 日志：

```rust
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
```

同时，`DownloadState` 结构体中原有的 `disk_speed` 字段及相关逻辑已随 `0.2.0` 升级移除（上游 0.2.0 不再包含该事件），若需恢复磁盘速度显示需另行实现。

---

## 如何在新项目中重新应用这些修改

### 步骤 1：复制 vendored 源码

将 `vendor/steam-depot-downloader-mod/` 整个目录复制到新项目。

### 步骤 2：配置 Cargo.toml

在新项目 `Cargo.toml` 中：

```toml
[dependencies]
steam-depot-downloader-mod = "0.2.0"
# ... 其他依赖

[patch.crates-io]
steam-depot-downloader-mod = { path = "vendor/steam-depot-downloader-mod" }
```

### 步骤 3：重新应用上述四处修改

按照本文档的“详细修改内容”章节，分别修改：
1. `vendor/steam-depot-downloader-mod/src/error.rs`
2. `vendor/steam-depot-downloader-mod/src/progress.rs`
3. `vendor/steam-depot-downloader-mod/src/download.rs`
4. `src/main.rs`

### 步骤 4：构建验证

```powershell
cargo build --release
```

应无错误通过编译。

---

## 注意事项

1. **版本锁定**：本 vendored 版本基于 crates.io `steam-depot-downloader-mod 0.2.0`。如果上游发布新版本，需重新下载源码并再次应用本文档的修改。
2. **Rust 版本**：建议锁定 `rust-toolchain.toml`，避免不同 rustc 版本导致 ABI 布局差异（特别是跨 `cdylib` 插件时）。
3. **unsafe 提示**：`download.rs` 中的延迟探测使用了 `unsafe` 裸指针转换，这是必要的 FFI 交互，请勿随意删除 `unsafe` 块。
4. **中国 CDN 节点**：修改后的 `error.rs` 允许 403 旋转，但前提是 `FALLBACK_CDN_HOSTS` 列表中已包含中国节点（如 `dl.steam.clngaa.com`、`st.dl.bscstorage.net` 等），否则轮询不到可用节点。

---

## 变更历史

| 版本 | 日期 | 变更说明 |
|------|------|---------|
| 0.2.0-vendor | 2026-12-25 | 基于 crates.io 0.2.0 做 vendored 补丁，添加 403 转转、延迟探测、CdnLatencyProbed 事件 |
