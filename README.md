<h1 align="center">
  <img src="docs/assets/readme-hero.webp" width="960" alt="dlna-lite · UPnP AV / DLNA，NAS 与电视在局域网播放媒体">
</h1>

<p align="center"><strong>让电视直接播放 NAS 上的视频、音乐和照片</strong></p>
<p align="center"><strong>简体中文</strong> · <a href="README.en.md">English</a></p>
<p align="center">
  <a href="#快速开始">快速开始</a> ·
  <a href="#兼容性">媒体格式兼容性</a> ·
  <a href="#配置与接入">配置与接入</a> ·
  <a href="#公开评测">公开评测</a>
</p>

dlna-lite 是为 NAS 和家庭局域网设计的 **Rust UPnP AV / DLNA 媒体服务器**。把共享目录加入配置，支持 UPnP 的播放器即可在局域网发现服务、浏览媒体，并通过 HTTP 读取原始文件。首次索引在后台建立，日常文件变更按路径增量更新，重启时复用 SQLite 索引。

## 快速开始

在仓库根目录复制示例配置，在 `[library]` 中将 `roots` 改为已有的媒体目录。相对路径以配置文件所在目录为准。安装当前稳定版 Rust 后，从源码启动。 [示例配置](dlna-lite.example.toml)

```sh
cp dlna-lite.example.toml dlna-lite.toml
# 编辑 dlna-lite.toml 中的 [library].roots
cargo run --locked --release -- dlna-lite.toml
```

让播放器与服务器接入同一局域网。以 VLC 为例，在「播放列表 → 本地网络 → 通用即插即用」中打开 `dlna-lite`。自动发现使用 IPv4 SSDP（UDP 1900），浏览和播放使用配置中的 HTTP 端口（默认 TCP 8200）。多网卡时，可将 `server.advertise_ip` 设为播放器可达的服务器 IPv4 地址。

## 兼容性

### 41 个样本实测

2026 年 12 月 7 日，Windows x64 版 dlna-lite 从空库扫描同一批 **41 个样本**。41 个全部入库并通过 HEAD、完整 GET 和单段 Range，返回字节与原文件一致。Windows VLC 3.0.24 解码 **36 个**，其余 **5 个**由 Pillow 或 Microsoft Edge 从同一 HTTP 资源解码。表中 ReadyMedia（minidlna） 1.3.3 的结果来自同批文件在 WSL2 Alpine 3.25 上的测试。 [复测记录](docs/benchmark-results.json)

| 样本 | 两者均经 VLC 解码 | dlna-lite 额外通过客户端解码 | dlna-lite 入库 / 解码（Windows） | ReadyMedia（minidlna） 入库 / 解码（Alpine） |
| --- | --- | --- | ---: | ---: |
| 视频（12） | MP4（H.264、H.265、AV1）、MOV、MKV、WebM、AVI、MPEG-TS、MPEG-PS、WMV、3GP | Ogg Theora（`.ogv`） | 12 / 12 | 11 / 11 |
| 音频（13） | MP3、M4A（AAC、ALAC）、ADTS AAC、FLAC、WAV、Ogg Vorbis、WMA | AIFF、Opus（`.opus`）、AC-3、DTS、WavPack（`.wv`） | 13 / 13 | 8 / 8 |
| 图片（16） | JPEG、渐进式 JPEG | PNG、APNG、GIF、动画 GIF、BMP、TIFF、TGA、AVIF、HEIC、JPEG 2000、WebP、ICO、SVG、JPEG XL | 16 / 16 | 2 / 2 |
| **合计（41）** | | | **41 / 41** | **21 / 21** |

本轮 VLC 解码了 HEIC。WebP、ICO、JPEG XL 和 JPEG 2000 由 Pillow 解码，SVG 由 Microsoft Edge 渲染。WavPack 用 VLC 验证了播放和跳转，WMA 以 `audio/x-ms-wma` 发布，HEIC 以 `image/heic` 发布。ReadyMedia（minidlna） 把 WebM 样本发布为 `video/x-matroska`，dlna-lite 发布为 `video/webm`。实体电视、机顶盒和 NAS 硬件待实机验证。 [逐样本结果](docs/benchmark-results.json)

dlna-lite 另有九个常用样本通过 VLC 的 SSDP 发现、目录浏览和解码验证。文件类型探测采用 Photos 的内容优先方法，JPEG 读取 SOF 尺寸和 EXIF，MP4/MOV 与 MKV/WebM 读取容器时长和分辨率，音频读取可用的时长和标签。 [解析实现](docs/IMPLEMENTATION.md#文件类型与媒体元数据--file-identification-and-metadata)

### ReadyMedia（minidlna） 1.3.3 声明的媒体类型

ReadyMedia（minidlna） 的 `GetProtocolInfo` 声明 JPEG、H.264/MPEG-4 Part 2、MPEG-PS/TS、WMV、3GP、MP3、WMA、AAC 和 LPCM 的 DLNA profile，并列出 AVI/DivX、MKV、FLV、MOV、TiVo MPEG、WAV、FLAC 和 DSD 的通用 MIME。末尾 Ogg、RealMedia、RMVB 和 WebM 的四项因缺少逗号连在一起。dlna-lite 声明 `audio/mpeg`、`video/mp4`、`image/jpeg` 及 `audio/*`、`video/*`、`image/*`，每条资源给出具体 MIME。 [ReadyMedia（minidlna） 声明](https://sourceforge.net/p/minidlna/git/ci/v1_3_3/tree/upnpglobalvars.h#l84) · [dlna-lite 声明](src/protocol.rs#L9)

| 类别 | ReadyMedia（minidlna） 扫描器接受的后缀 |
| --- | --- |
| 视频 | `.mpg`、`.mpeg`、`.avi`、`.divx`、`.asf`、`.wmv`、`.mp4`、`.m4v`、`.mts`、`.m2ts`、`.m2t`、`.mkv`、`.vob`、`.ts`、`.flv`、`.xvid`、`.mov`、`.3gp`、`.rm`、`.rmvb`、`.webm`，启用 TiVo 时另有 `.tivo` |
| 音频 | `.mp3`、`.flac`、`.wma`、`.asf`、`.fla`、`.flc`、`.m4a`、`.aac`、`.mp4`、`.m4p`、`.wav`、`.ogg`、`.pcm`、`.3gp`、`.dsf`、`.dff` |
| 图片 | `.jpg`、`.jpeg` |
| 播放列表、外挂字幕 | `.m3u`、`.pls`，`.srt`、`.smi` |

后缀决定 ReadyMedia（minidlna） 是否尝试解析，具体编码兼容性取决于文件内容和播放器。 [ReadyMedia（minidlna） 扫描器](https://sourceforge.net/p/minidlna/git/ci/v1_3_3/tree/utils.c#l394)

### UPnP 控制点 · async-upnp-client 0.49.1

| 验证项 | 控制点实测 |
| --- | --- |
| SSDP 发现、设备与服务描述 | 通过 |
| 排序分页、UPnP 类搜索、含中文和 `&` 的标题 | 通过 |
| 媒体 HEAD、单段 Range（206）和缓存重验证（304） | 10/10 |
| GENA 初始通知与新增文件通知 | 2/2 |

目录使用一个根容器，条目平铺展示。支持按标题和 UPnP 类排序，搜索使用单条件。 [协议与兼容范围](docs/IMPLEMENTATION.md#播放与兼容范围--playback-and-compatibility)

## 配置与接入

| 用途 | 配置 |
| --- | --- |
| 设置共享目录和设备名称 | `library.roots`、`device.name`，可用 `device.icon` 添加 PNG 或 JPEG 图标 |
| 控制首扫和手动全量核对的速度 | `library.scan_files_per_second` 默认 `0`（不限速），设为正值可限制每秒检查的文件数 |
| 接入已有媒体目录 | SQLite 可设 `database.scan = false` 由外部应用维护 `media` 表，也可用 `--features postgres` 读取 PostgreSQL 的 `dlna_media` 视图，或从 Rust 注入 `catalog::Catalog` |
| 刷新目录和订阅变更 | 配置 `auth.admin_token_env` 后可用 Bearer token 调用 `POST /admin/refresh`，例如补入停机期间的变更。目录变更通过 GENA 和 Rust 观察者发布 |
| 限制媒体文件访问 | `auth.media_user` 和 `auth.media_password_env` 可开启 HTTP Basic，需播放器支持 |

管理 token 至少为 24 个无空格的可打印 ASCII 字符。HTTP 上的 Basic 和 Bearer 凭据以明文传输，适用于受信局域网。外部目录轮询、PostgreSQL TLS 配置和 Rust 接口见部署文档。 [数据接入、通知与部署](docs/IMPLEMENTATION.md)

Go 宿主可以通过 purego 加载原生 C ABI 共享库，由实例句柄管理服务的启停。 [构建与 Go 示例](docs/IMPLEMENTATION.md#native-c-abi--purego)

## 公开评测

### 首次建库 · 默认配置

Windows x64 上以默认配置将 3,000 个媒体文件录入全新 SQLite 库，从启动到全部条目可浏览的中位数为 **0.68 秒**。共运行三次，保留文件系统缓存。 [逐轮数据](docs/benchmark-results.json)

### 索引、重启与全量核对 · dlna-lite 对比 ReadyMedia（minidlna）

2026 年 12 月 7 日，dlna-lite 原生发布构建与 ReadyMedia（minidlna） 1.3.3（Alpine 包 1.3.3-r5）在同一套 WSL2 Alpine 3.25 环境全速扫描同一批样本（30 个 MP4、270 个 MP3、2,700 张 JPEG，合计 120.5 MiB）。首次建库用空数据库，重启沿用已有索引，各跑三轮取中位数。空闲和新增文件各测一次。保留文件系统缓存，HTTP 走回环。 [测试脚本](scripts/bench_minidlna.py) · [复现步骤](docs/IMPLEMENTATION.md#readymediaminidlna性能对照--readymedia-minidlna-benchmark) · [原始记录](docs/benchmark-results.json)

[![dlna-lite 与 ReadyMedia（minidlna）的 30,000 文件全量核对，以及 3,000 文件建库、重启、空闲和新增入库指标](docs/assets/benchmark-readymedia-zh.png)](docs/assets/benchmark-readymedia-zh.png)

| 指标 | dlna-lite | ReadyMedia（minidlna） |
| --- | ---: | ---: |
| 全量核对 30,000 张 JPEG（ms，五轮中位数） | **368.86** | 11,856.40 |
| 空库启动至 HTTP 就绪（ms） | **107** | 241 |
| 空库启动至全部文件入库（s） | **0.411** | 2.751 |
| 首次建库 CPU 时间（ms） | **370** | 2,490 |
| 首次建库采样峰值 RSS（MiB） | **11.5** | 38.7 |
| 首次建库存储层写入（MiB） | **0.88** | 4.23 |
| 已有索引重启至 HTTP 和索引就绪（ms） | **57** | 215 |
| 35 秒空闲窗口采样峰值 RSS（MiB，单次） | **10.4** | 20.4 |
| 新增一张 JPEG 至入库（ms，单次） | 64 | 61 |

**在线核对与软链防循环**

dlna-lite 可以在服务运行时全量核对已有索引。在表中的无变更测试里，dlna-lite 计 `POST /admin/refresh` 的往返时间，ReadyMedia（minidlna）计 `minidlnad -r` 启动至扫描完成且 HTTP 就绪的时间。离线变更测试中，dlna-lite 还检出了保留原修改时间的大小变化和同一秒内的修改时间变化。 [测试口径和离线变更检出结果](docs/IMPLEMENTATION.md#全量核对--full-reconciliation)

共享根目录内的扫描和递归监听跳过软链接。增量索引也逐级检查事件路径的父目录，避免指回祖先的链接造成重复遍历或重复入库。 [软链回归检查](src/catalog.rs#L597)

全部入库以 HTTP 设备描述可读、数据库达到样本数为准，ReadyMedia（minidlna）还须等扫描子进程退出。结果对应这批样本及两个服务各自的索引工作。峰值 RSS 包含活跃扫描子进程，存储层写入来自 Linux 进程 I/O 计数 `write_bytes`。

dlna-lite 有一轮首扫用时 5.80 秒。新增 JPEG 从复制完成计时，包含文件事件合并及 SQLite 写入。两边的 3 ms 差值小于本轮约 50 ms 的轮询间隔。 [原始记录](docs/benchmark-results.json)

### HTTP 原文件读取 · dlna-lite 对比 ReadyMedia（minidlna）

在 WSL2 Alpine 3.25 的 ext4 上，通过 HTTP 回环传输同一份 134.5 MiB MP4。并发大文件由 Linux 内核在 `sendfile` 中等待可写，每批最多 128 MiB。两边服务使用同一组 8 个 vCPU，cURL 使用另一组。下表为九轮中位数，CPU 包含服务端线程和子进程。 [测试口径](docs/IMPLEMENTATION.md#http-原文件读取--http-file-serving) · [逐轮数据](docs/benchmark-results.json)

[![dlna-lite 与 ReadyMedia 的并发下载吞吐和每 GiB CPU 时间](docs/assets/benchmark-streaming-zh.png)](docs/assets/benchmark-streaming-zh.png)

| 场景 | dlna-lite | ReadyMedia（minidlna）1.3.3 |
| --- | ---: | ---: |
| 热缓存四连接完整下载 · 吞吐（MiB/s） | **6,782** | 5,980 |
| 热缓存单连接完整下载 · 吞吐（MiB/s） | 1,401 | **1,414** |
| 驱逐客户机页缓存后单连接 · 吞吐（MiB/s） | **1,632** | 1,583 |
| 热缓存四连接 · 1 MiB Range · 吞吐（MiB/s） | **417** | 326 |
| 热缓存四连接完整下载 · CPU（ms/GiB） | **112** | 226 |
| 热缓存单连接完整下载 · CPU（ms/GiB） | **182** | 206 |
| 驱逐客户机页缓存后单连接 · CPU（ms/GiB） | 377 | **337** |
| 热缓存四连接 · 1 MiB Range · CPU（ms/GiB） | **1,064** | 6,558 |

四连接完整下载另测 12 轮，dlna-lite 和 ReadyMedia 的吞吐中位数分别为 **5,347** 和 **3,803 MiB/s**，服务端 CPU 时间分别为 **130** 和 **285 ms/GiB**。

### 交付与索引占用

Linux 默认交付的可执行文件先用 `strip --strip-unneeded` 去除符号，再用 `upx -1` 快速压缩。以 Alpine 3.25 x86_64 为例，dlna-lite 内置 SQLite 的默认交付文件为 **3.34 MiB**，计入动态库为 **4.15 MiB**。 [打包口径与测量方法](docs/IMPLEMENTATION.md#readymediaminidlna性能对照--readymedia-minidlna-benchmark)

[![默认 dlna-lite 交付文件及系统 SQLite 对照，包含压缩后可执行文件、所需动态库和 SQLite 索引大小](docs/assets/benchmark-footprint-zh.png)](docs/assets/benchmark-footprint-zh.png)

| 指标（MiB） | dlna-lite（系统 SQLite） | ReadyMedia（minidlna）1.3.3 |
| --- | ---: | ---: |
| 交付可执行文件（strip + UPX `-1`） | 2.27 | **0.14** |
| 交付可执行文件加动态库 | **4.67** | 101.27 |
| 动态库合计 | **2.39** | 101.13 |
| SQLite 主文件 | **0.83** | 4.22 |

对照测试使用同一套 Alpine 3.25 x86_64 环境和 UPX 5.3.1。动态库按 `ldd` 解析出的实际文件去重，包含可复用的系统库。SQLite 主文件在同一批 3,000 个文件建库并正常退出后测量，各取三个空库的中位数。 [原始字节数及依赖清单](docs/benchmark-results.json)

### Linux 文件事件合并

在同一目录使用同一张 JPEG，每种操作测七轮。从最后一个文件复制完成开始，以 2 ms 间隔检查 SQLite 是否已写入本批文件。每个批次触发一次目录版本更新。 [逐轮数据](docs/benchmark-results.json)

[![Linux 的三组文件复制入库延迟，标出各轮实测、中位数和 458.1 ms 的长尾试次](docs/assets/benchmark-file-events-zh.png)](docs/assets/benchmark-file-events-zh.png)

| 操作 | 入库延迟中位数（ms） |
| --- | ---: |
| 普通单文件复制 | 61.9 |
| 保留时间戳的单文件复制 | 62.0 |
| 连续复制 8 个文件 | 62.1 |

八文件批次有一次用时 458 ms。文件属性变更会保留关闭状态，本批所有路径关闭后使用 25 ms 窗口。 [事件合并实现](docs/IMPLEMENTATION.md#数据库与观察者--database-adapters-and-observers)

### 大目录 · Rust 独立运行与 Go 嵌入

Windows x64 发布构建，使用预填充的 100,000 条 SQLite 记录。交替运行 Rust 可执行文件和通过 purego 加载 Rust 共享库的 Go 程序，各取三轮中位数。排序分页和按类搜索每次最多返回 32 条。单轮启动耗时分别为 554–735 ms 和 442–618 ms。 [逐轮数据](docs/benchmark-results.json) · [大目录回归检查](docs/IMPLEMENTATION.md#回归验证--smoke-test)

[![Rust 独立运行与 Go 嵌入的 100,000 条目录实测对比，精确值见下表](docs/assets/benchmark-native-zh.png)](docs/assets/benchmark-native-zh.png)

| 指标 | Rust 独立运行 | Go + purego |
| --- | ---: | ---: |
| 载入目录并启动（ms） | 567.63 | **509.08** |
| 首次排序分页（ms） | 99.52 | **71.31** |
| 后续同排序分页中位数（ms） | 0.57 | **0.55** |
| 按标题搜索（ms） | 34.16 | **19.60** |
| 按 UPnP 类搜索（ms） | 18.81 | **13.64** |
| 整组 CPU 时间（ms） | 843.75 | **609.38** |
| 进程峰值工作集（MiB） | **108.38** | 110.47 |

[移植参考](docs/DLNA_RUST_PORT.md) · [MIT 许可证](LICENSE) · [头图山景照片（Unsplash）](https://images.unsplash.com/photo-1464822759023-fed622ff2c3b)
