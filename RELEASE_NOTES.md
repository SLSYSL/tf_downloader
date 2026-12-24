# tf_downloader v1.1.1

## 新增：文件校验阶段显示磁盘读取速度

在再次下载同一目录时，程序会先对已有文件进行逐块校验（Steam 风格 verify），此时磁盘读取速度会显示在 GUI 进度行和日志面板中：

```
100.0% · 已就位 5.0 GB / 5.0 GB（网络传输 0 B）· 磁盘 120.5 MB/s
```

GUI 日志面板会逐条记录每个文件的磁盘校验速度：

```
磁盘校验 2073851\xxx.pak：读取 1.0 GB，耗时 8500 ms，120.5 MB/s
```

## v1.1.0 已有功能（保留）

### 核心修复：不再卡在“网络不可用”

- 目录 API（`api.steampowered.com`）不可达时，不再在已失效的接口上反复打转；改为切换到内置备用 CDN 列表并持续使用，每 3 次失败重新探测一次目录 API。
- 重试间隔从 30 秒缩短为 10 秒。
- 把已验证可解析的中国 CDN 节点（`dl.steam.clngaa.com`、`st.dl.bscstorage.net`、`trts.baishancdnx.cn`、`xz.pphimalayanrt.com`）排在备用列表最前面，优先尝试就近下载。
- 中国 CDN 节点返回 403（无 CDN auth token）时，改为旋转到下一个服务器继续尝试，不再直接中止下载。

### 下载速度提升（适配 1Gbps 宽带）

| 参数 | 修改前 | 修改后 |
|------|--------|--------|
| `max_downloads`（并发下载块数） | 32 | **128**（支持 `--max-downloads <N>` 调节）|
| `FILE_PARALLELISM_MAX`（并发文件上限） | 256 | **512** |
| `COPY_PARALLELISM`（磁盘 staging 复制并行度） | 4 | **16** |

### CDN 选择优化（仿 depotdownloader C# 原版逻辑）

- 连接前对每个 CDN 节点做 TCP 握手延迟探测，按延迟从低到高排序，延迟最低的节点优先连接。
- 探测结果写入 GUI 日志面板。

### GUI 体验改进

- 新增可滚动日志面板（`ui.scroll().stick_to_end()`），始终显示在窗口底部，新日志自动滚到最新条目。

### 命令行新增参数

```
--max-downloads <N>   并发下载块数（默认 128，宽带大的可调大，如 256）
```

## 使用示例

```cmd
:: 基础用法（128 并发）
G:\Games\tf_downloader.exe --dir G:\Games\TheFinals

:: 1Gbps 宽带，调大并发
G:\Games\tf_downloader.exe --dir G:\Games\TheFinals --max-downloads 256

:: 带代理
G:\Games\tf_downloader.exe --dir G:\Games\TheFinals --proxy http://127.0.0.1:7890 --max-downloads 256
```

## GitHub 仓库

https://github.com/SLSYSL/tf_downloader
