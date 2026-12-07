# 数据接入、通知与部署 / Integration, events, and deployment

## 数据库与观察者 / Database adapters and observers

`catalog::Catalog::snapshot` 返回一致的 `Vec<catalog::Entry>`。记录包含稳定的正整数 `id`、服务器本机绝对 `path`、`title`、`mime`、字节 `size` 和 Unix 秒 `modified_unix`。根目录和播放文件由服务校验。

`catalog::Catalog::snapshot` returns a consistent `Vec<catalog::Entry>`. Entries carry a stable positive ID, an absolute path on the server, title, MIME type, size in bytes, and modification time in Unix seconds. The server enforces shared-root access.

从 Rust 调用 `server::serve(config, Some(Arc::new(adapter)), observers, shutdown)` 可注入适配器。`observers` 接受 `Box<dyn Fn(Change) + Send + Sync>`，启动时接收当前版本，之后接收 `revision` 和 `media_count`。写入端可以等待轮询或在事务提交后调用授权的 `POST /admin/refresh`。失败的快照保留上一次发布状态。慢订阅或观察者可合并中间版本，因此 `revision` 表示应刷新目录。

Call `server::serve(config, Some(Arc::new(adapter)), observers, shutdown)` to inject an adapter. Each `Box<dyn Fn(Change) + Send + Sync>` observer receives the current `revision` and `media_count` at startup and on changes. Writers can wait for polling or call the authorized refresh endpoint after commit. Failed refreshes preserve the published catalog. Slow consumers can coalesce revisions, so treat each notification as an invalidation signal.

自管 SQLite 先加载已有索引并提供 HTTP，首次建库和旧库升级在后台完成。首扫和手动全量核对默认不限速。将 `library.scan_files_per_second` 设为正值可限制每秒检查的文件数。Linux 根据 SQLite 中记录的目录路径恢复 inotify 监听，重启时无需枚举媒体目录。监听器按路径合并创建、修改、删除与重命名，只在事件丢失、共享目录配置变化或手动刷新时核对整棵目录。停机期间的修改通过手动刷新补入。SQLite 外部适配器用 `PRAGMA data_version` 判断是否需要重新加载目录。

Managed SQLite loads the persisted catalog before serving HTTP, then builds or upgrades the index in the background. First builds and manual reconciliation run uncapped by default. Set `library.scan_files_per_second` to a positive value to cap the scan rate. Linux restores inotify watches from directory paths stored in SQLite, without enumerating media directories at startup. Filesystem events update the affected paths. A lost watch event, changed share configuration, or manual refresh reconciles the full tree. Use a manual refresh for changes made while the service was stopped. The external SQLite adapter uses `PRAGMA data_version` to reload only after a database change.

扫描按目录层序流式读取目录项。核对时，旧媒体记录只在内存保留待核对的 ID，遇到文件再按路径查询 SQLite 中的元数据指纹。共享根目录内的软链接不会被扫描或递归监听，增量事件也会检查路径中的父目录。Linux 同一批路径都收到写入关闭事件后，使用 25 毫秒窗口合并相邻变更。修改时间等属性事件保留该路径的关闭状态，后续内容写入会清除它。仍有未确认写完的变更时，使用 250 毫秒窗口。

The scanner streams directory entries breadth-first. Reconciliation keeps only the IDs of unchecked media rows in memory and looks up each file's metadata fingerprint in SQLite by path. Scans and recursive watches skip symlinks within a share. Incremental indexing also checks the parent directories in event paths. On Linux, a batch can use a 25 ms quiet window once every path has received a close-write event. Attribute changes preserve that state, and subsequent content writes clear it. Changes that are still pending use the 250 ms window.

## 文件类型与媒体元数据 / File identification and metadata

类型识别参考 Photos 的内容优先规则和 Magika 的有限字节取样。新增或变更文件先读取最多 4 KiB，明确的内容签名优先于文件后缀。图像读取尺寸与可用的 EXIF 方向、拍摄时间，MP4/MOV 和 Matroska/WebM 读取容器时长和尺寸，音频读取时长、标题、艺术家和专辑。元数据解析有独立的 512 KiB 读取预算。SQLite 用文件大小和纳秒级修改时间缓存解析结果，DIDL 按 `Filter` 返回可用字段。[Photos 类型探测](https://github.com/IceWhaleTech/ZimaOS-Photos/blob/6ddf5186d40b69d52a1544958ef0318cdc13e079/internal/filetype/detector.go) · [Magika](https://github.com/google/magika)

File identification follows Photos' content-first approach and borrows limited byte sampling from Magika. A new or changed file is sampled up to 4 KiB before considering its extension. Images contribute dimensions and available EXIF orientation and capture time. MP4/MOV and Matroska/WebM contribute duration and dimensions. Audio files contribute duration, title, artist, and album. Metadata parsing has a separate 512 KiB read budget. SQLite caches results by size and nanosecond modification time, and DIDL honors the client's `Filter`.

WavPack 根据首块签名和长度识别，时长和可用标签由 Lofty 读取。ASF 读取流类型和播放时长，纯音频的 WMA 发布为 `audio/x-ms-wma`。HEIC 根据容器品牌发布为 `image/heic`。

WavPack is detected from the first block signature and length. Lofty reads its duration and available tags. ASF stream types and duration come from the header, and audio-only WMA is published as `audio/x-ms-wma`. HEIC brands are published as `image/heic`.

`.jpg` 和 `.jpeg` 先取样 512 字节，再按内容判定类型。JPEG 按标记读取首个扫描段之前的尺寸和 EXIF，可跳过较长的 XMP 等段。

Files ending in `.jpg` or `.jpeg` start with a 512-byte sample and are still classified by content. JPEG probing follows markers before the first scan to get dimensions and EXIF, skipping longer segments such as XMP.

Photos 的预览路径读到 SOF 就取得宽高，完整元数据路径读取首个扫描段之前的标记，再解析 EXIF 的 TIFF IFD。dlna-lite 只取 SOF 的宽高和 EXIF 的方向与时间，并通过定位跳过其余大段。Linux 追踪中，普通和渐进式 JPEG 各读取 512 字节、调用一次，带长 XMP 和后置 EXIF 的样本读取 1,249 字节、调用两次。 [Photos 预览解析](https://github.com/IceWhaleTech/ZimaOS-Photos/blob/6ddf5186d40b69d52a1544958ef0318cdc13e079/internal/service/gallery_service.go#L2194) · [Photos JPEG 元数据](https://github.com/IceWhaleTech/ZimaOS-Photos/blob/6ddf5186d40b69d52a1544958ef0318cdc13e079/internal/metadata/rich_metadata.go#L403) · [追踪记录](benchmark-results.json)

Photos reads frame dimensions from the SOF marker for previews. Its rich metadata path reads the segments before the first scan and parses EXIF through the TIFF IFD. dlna-lite reads dimensions, orientation, and date and seeks past unrelated large segments. In the Linux trace, ordinary and progressive JPEGs each took one 512-byte read. A sample with long XMP before its EXIF took two reads totaling 1,249 bytes. [Photos preview parser](https://github.com/IceWhaleTech/ZimaOS-Photos/blob/6ddf5186d40b69d52a1544958ef0318cdc13e079/internal/service/gallery_service.go#L2194) · [Photos JPEG metadata](https://github.com/IceWhaleTech/ZimaOS-Photos/blob/6ddf5186d40b69d52a1544958ef0318cdc13e079/internal/metadata/rich_metadata.go#L403) · [Trace results](benchmark-results.json)

Windows 热缓存微基准对已打开的文件重复探测，普通、渐进式、带后置 EXIF 的 JPEG 分别中位 3.66、3.77、8.66 微秒（每批 3,000 次，共七批）。从复制完成到 SQLite 可见分别为 279.7、287.1、289.6 毫秒（各七次中位数），主要耗时是 Windows 上 250 毫秒的文件事件静默窗口。 [微基准数据](benchmark-results.json)

A Windows microbenchmark repeatedly probed each already-open file in the warm filesystem cache. Ordinary, progressive, and late-EXIF JPEGs took 3.66, 3.77, and 8.66 microseconds per probe respectively, using the median of seven batches of 3,000 probes. The median copy-to-index latencies over seven trials were 279.7, 287.1, and 289.6 ms respectively. The 250 ms quiet window for Windows filesystem events accounts for most of that latency. [Microbenchmark results](benchmark-results.json)

MP3 元数据读取复用开头的类型识别样本，并用独立的 1 KiB 缓冲处理样本以外的定位。往返于帧头与文件尾标签时，已有字节可以继续使用。Matroska 和 WebM 通过 EBML 的 `DocType` 区分，按需扩大样本，读到首个 Cluster 头即停止，最多检查 128 KiB。旧索引中的 WebM 记录会在对应文件事件或手动刷新时重新识别。

MP3 metadata parsing reuses the signature sample and keeps a separate 1 KiB buffer for seeks outside it. Seeking between frame headers and tags near the end can reuse bytes from both regions. The EBML `DocType` distinguishes Matroska from WebM. Sampling extends as needed until the first Cluster header or the 128 KiB limit. A matching file event or manual refresh rechecks WebM entries from older indexes.

### PostgreSQL

```toml
[database]
kind = "postgres"
dsn_env = "DLNA_LITE_POSTGRES_DSN"
# ca_file = "postgres-ca.pem"
```

用 `cargo run --release --features postgres -- dlna-lite.toml` 启动。用环境变量配置 PostgreSQL 连接串。连接要求 TLS，默认使用宿主信任库校验证书，也可用 `ca_file` 添加私有 CA。给数据库账号授予 `dlna_media` 的 `SELECT` 权限，视图返回 `id`、`path`、`title`、`mime`、`size`、`modified_unix` 六列。

Run with `cargo run --release --features postgres -- dlna-lite.toml` and supply a PostgreSQL connection string through the configured environment variable. Connections use TLS with the host trust store. Set `ca_file` to add a private CA. Grant `SELECT` on the `dlna_media` view, which must expose `id`, `path`, `title`, `mime`, `size`, and `modified_unix`.

## UPnP 发现与通知 / UPnP discovery and events

DLNA 播放器用 SSDP（IPv4 UDP `239.255.255.250:1900`）发现媒体服务。自动发现由程序处理，Avahi 和 mDNS 无需配置。设备在配置指定的网卡发送 `ssdp:alive`、回应 `M-SEARCH`，退出时发送 `ssdp:byebye`。对于网卡自动选择不正确的主机，设置 `server.advertise_ip`。

Players discover the media server over SSDP (IPv4 UDP `239.255.255.250:1900`). The server uses `ssdp:alive`, `M-SEARCH` responses, and `ssdp:byebye`. DLNA discovery requires no Avahi or mDNS setup. Set `server.advertise_ip` to choose a different local interface.

订阅建立后，服务向订阅者发送一次初始 GENA `NOTIFY`。目录变化再发送 ContentDirectory 的 `SystemUpdateID`。允许的回调是订阅来源 IP 上的 HTTP URL，通知按 SID 顺序发送，续订和取消绑定来源 IP。ConnectionManager 通知初始连接状态。原生观察者与 GENA 共享同一个目录版本。

The server sends an initial GENA `NOTIFY`, then publishes ContentDirectory `SystemUpdateID` when the visible catalog changes. HTTP callbacks must use the subscriber's source IP. Notifications are ordered per SID, and renewals and cancellations must come from the same IP. ConnectionManager sends initial connection state. GENA and native observers use the same catalog revision.

## 播放与兼容范围 / Playback and compatibility

支持一个根容器、分页浏览、标题和类排序、标题与 UPnP 类的单条件搜索，以及 ConnectionManager v1 的三个必需动作。文件通过 `GET`、`HEAD` 和单段 byte Range 提供，媒体编码由播放器解码。先用 MP4（H.264/AAC）、MP3 和 JPEG 在目标设备验证发现、浏览、播放和拖动。

The server supports a single root container, paged browsing, title and class sorting, single-predicate search, and the three required ConnectionManager v1 actions. It streams files via `GET`, `HEAD`, and single byte ranges. The player decodes the media. Start device validation with MP4 (H.264/AAC), MP3, and JPEG.

连续使用同一排序浏览完整目录时，服务复用媒体 ID 的排序结果。媒体增删、标题或类别变更时会重新计算。生成大型目录回包时，文件与 Range 请求可并行处理。HTTP 客户端可用 `If-Modified-Since` 重新校验已缓存的文件，文件未更新时服务返回 `304`。

Repeated browsing of the full catalog in the same sort order reuses a sorted list of media IDs. Changes to membership, titles, or classes invalidate that order. File and Range requests can proceed while the server generates a large catalog response. HTTP clients can revalidate a cached file with `If-Modified-Since` and receive `304` when it is current.

播放资源的 DIDL `protocolInfo` 与 HTTP `contentFeatures.dlna.org` 都声明字节范围和原始文件传输。图片使用 `Interactive`，音视频使用 `Streaming`。

DIDL `protocolInfo` and HTTP `contentFeatures.dlna.org` both advertise byte ranges and original-file delivery. Images use `Interactive` transfer mode. Audio and video use `Streaming` mode.

Linux 的 HTTP/1 完整 GET 和单段 Range 使用半同步传输。Tokio 等待非阻塞套接字可写。阻塞线程用 `sendfile` 直接传输已校验的文件，连续处理短写，遇到套接字背压时交回 Tokio，SIGPIPE 在每批发送期间屏蔽一次。如果内核或文件系统拒绝 `sendfile`，从当前偏移量继续用缓冲区传输。其他平台和 HTTP 版本使用缓冲传输。 [实现](../src/server/sendfile.rs)

Full GET and single-range requests over HTTP/1 on Linux use a semi-synchronous path. Tokio waits for the nonblocking socket to become writable. A blocking worker handles short writes with repeated `sendfile` calls, yields to Tokio at socket backpressure, and masks SIGPIPE once per write batch. If the kernel or filesystem rejects `sendfile`, buffered transfer resumes at the current offset. Other platforms and HTTP versions use buffered transfer. [Implementation](../src/server/sendfile.rs)

## Native C ABI / purego

Go 宿主可以用 purego 加载原生共享库。`dlna_lite_start` 接收原有 TOML 配置，等待 HTTP 监听就绪，返回实例句柄和实际端口。首次索引仍在后台进行。`dlna_lite_stop` 消费句柄并等待服务退出，宿主随后可以卸载库。媒体和网络 I/O 留在 Rust 进程内的服务线程中。

A Go host can load the native shared library with purego. `dlna_lite_start` takes the standard TOML configuration, waits for HTTP readiness, and returns an instance handle and the bound port. The first scan runs in the background. `dlna_lite_stop` consumes the handle and waits for the service to exit before the host unloads the library. The Rust service handles media and network I/O inside the host process.

以下命令使用快速开始中准备好的配置，从仓库根目录编译并运行 Linux 示例。选择与宿主架构及 libc 匹配的共享库。purego 0.10.0 的 Linux `CGO_ENABLED=0` 加载路径使用 glibc 的 `libdl.so.2`。

Run the following from the repository root with the configuration prepared in Quick start. Build the shared library for the host architecture and libc. On Linux, purego 0.10.0 with `CGO_ENABLED=0` loads glibc's `libdl.so.2`.

```sh
cargo rustc --locked --release --lib --features native-abi --crate-type cdylib
cd examples/purego
CGO_ENABLED=0 go run . ../../target/release/libdlna_lite.so ../../dlna-lite.toml
```

macOS 使用 `libdlna_lite.dylib`，Windows 使用 `dlna_lite.dll`。将 `DLNA_LITE_LIBRARY` 指向编译好的库，设置 `CGO_ENABLED=0`，在示例目录执行 `go test -v` 可验证启动、端口冲突、媒体 Range 和重启。ABI 声明、内存与句柄约定见头文件。

Use `libdlna_lite.dylib` on macOS and `dlna_lite.dll` on Windows. Set `DLNA_LITE_LIBRARY` to the built library and `CGO_ENABLED=0`, then run `go test -v` from the example directory to check startup, port conflicts, media ranges, and restart. The header defines the ABI and buffer and handle ownership. [C header](../include/dlna_lite.h) · [Go example](../examples/purego)

## 回归验证 / Smoke test

用 Python 运行以下检查。它覆盖原生服务的 SQLite 扫描、外部写入、GENA 与观察者、权限、SOAP 及媒体 Range。局域网允许组播时可加 `--ssdp`，验证实际的 IPv4 `M-SEARCH` 响应。

Run the following check with Python. It covers SQLite scanning, externally written rows, GENA and observers, authorization, SOAP, and media ranges. Add `--ssdp` on a multicast-capable LAN to test IPv4 `M-SEARCH` responses.

```sh
cargo build --locked
python scripts/smoke.py
```

加 `--large-catalog` 可验证 100,000 条记录的加载、排序分页和搜索，以及 30,000 条记录的单次全量浏览。

Add `--large-catalog` to check loading, sorted pagination, and search with 100,000 rows, plus a single unpaged response with 30,000 rows.

## ReadyMedia（minidlna）性能对照 / ReadyMedia (minidlna) benchmark

在同一台 Linux 或 NAS 上安装 `minidlnad`，准备包含可播放 `video.mp4`、`audio.mp3` 和 `image.jpg` 的样本目录，再运行下面的命令。脚本会在 `--work-parent` 指定的卷里生成临时媒体库，两边各用自己的数据库。JSON 报告记录 HTTP 就绪时间、全部样本入库时间、已有库重启、35 秒空闲窗口和新增文件入库延迟，以及各阶段的 CPU 时间、采样峰值 RSS 和进程 I/O 计数。首次建库使用空数据库，文件系统沿用当时的缓存状态。

Install `minidlnad` on the same Linux host or NAS and provide three playable fixtures named `video.mp4`, `audio.mp3`, and `image.jpg`. The script creates a disposable corpus on the volume selected with `--work-parent` and gives each server its own database. Its JSON report includes HTTP readiness, time to index all files, warm startup, a 35-second idle window, new-file indexing latency, CPU time, sampled peak RSS, and process I/O counters. The first-index phase starts from an empty database and uses the current filesystem cache.

`rchar` 和 `wchar` 是读写系统调用的累计字节，`read_bytes` 和 `write_bytes` 是内核为进程计账的存储层 I/O 字节。采样 RSS 包含活跃的扫描子进程。

`rchar` and `wchar` count bytes passed through read and write system calls. `read_bytes` and `write_bytes` count storage I/O bytes attributed to the process by the kernel. Sampled RSS includes live scanner children.

`executable_bytes` 记录传入脚本的可执行文件大小，`database_bytes` 记录服务退出后 SQLite 主文件的大小。动态依赖通过 `ldd` 解析，按实际文件去重后汇总，其中包含系统提供的库。实际增量安装量取决于目标机器已有的依赖。

`executable_bytes` is the size of the input executable. `database_bytes` is the size of the SQLite main file after the server stops. The shared-library totals count each file resolved by `ldd` once and include system libraries. The additional space needed to install either server depends on which dependencies are already present.

Linux 默认交付使用去符号后再快速压缩的 ELF。对发布构建执行 `strip --strip-unneeded`，再用 `upx -1 -o packed input` 生成交付文件，并用 `upx -t packed` 验证。体积表以压缩后的可执行文件为准，合计项再加上解析出的动态库字节数。

The default Linux delivery uses a stripped and packed ELF. Apply `strip --strip-unneeded` to the release build, then run `upx -1 -o packed input` to produce the deliverable with the fast preset and `upx -t packed` to verify it. The size table uses the packed executable, and the combined totals add the resolved shared-library bytes.

```sh
cargo build --locked --release --no-default-features --features server
python3 scripts/bench_minidlna.py --fixtures /path/to/fixtures --work-parent /path/on/test-volume
```

脚本默认显式设置 dlna-lite 的扫描上限为 `0`，两边均按全速建库。可用 `--scan-files-per-second` 单独测量 dlna-lite 的限速行为。首扫计时至 HTTP 设备描述可读且媒体记录达到样本数，ReadyMedia（minidlna）还须等扫描子进程退出。

The script explicitly sets the dlna-lite scan cap to `0` by default. Both servers then index at full speed. Use `--scan-files-per-second` to measure dlna-lite's throttled behavior. First-index timing ends when the HTTP device description responds and the index contains all fixtures. For ReadyMedia (minidlna), the script also waits for the scanner child process to exit.

### 全量核对 / Full reconciliation

在 WSL2 Alpine 3.25 的 ext4 卷上，将 30,000 张 JPEG 分布在 300 个目录，保留文件系统缓存。对已有索引做五轮无变更核对，dlna-lite 通过运行中的 `POST /admin/refresh` 计时，中位数为 **368.86 ms**。ReadyMedia（minidlna）1.3.3 从 `minidlnad -r` 启动到扫描完成、HTTP 就绪的中位数为 **11,856.40 ms**。两边都检出了离线增删和跨秒修改时间变更。dlna-lite 还检出了保留修改时间的文件大小变化，以及同一秒内的修改时间变化。 [逐轮数据](benchmark-results.json)

The test used 30,000 JPEGs across 300 directories on ext4 under WSL2 Alpine 3.25 with the filesystem cache retained. The median of five full reconciliations with no media changes was **368.86 ms** for dlna-lite, timed through `POST /admin/refresh` on the running server. ReadyMedia (minidlna) 1.3.3 took **11,856.40 ms** from `minidlnad -r` launch to scan completion and HTTP readiness. Both detected offline additions, deletions, and modification times that crossed a second boundary. dlna-lite also detected size changes with the original modification time and modification-time changes within the same second. [Per-run results](benchmark-results.json)

### HTTP 原文件读取 / HTTP file serving

在 WSL2 Alpine 3.25 的 ext4 卷上，用 HTTP 回环对照 dlna-lite 零拷贝路径在合并工作线程调度前后的表现，以及 ReadyMedia 1.3.3。三种构建通过 ContentDirectory Browse 获取同一份 141,007,690 字节 MP4 的地址，校验完整文件 SHA-256 和 24 个字节段。热缓存每轮依次下载 8 次完整文件、用四连接下载 16 次完整文件、再用四连接请求 96 个 1 MiB 字节段。共九轮，轮换服务顺序。吞吐使用 cURL 输出到 `/dev/null` 的整轮墙钟时间，包含客户端启动。字节段首字节时间包含 HTTP 响应头。

CPU 由 Linux cgroup v2 的 `cpu.stat` 以微秒计量，包括服务端所有线程及 ReadyMedia 的派生进程。驱逐缓存组在每轮单连接 GET 前执行 `fsync` 和 `POSIX_FADV_DONTNEED`，作用于 Linux 客户机页缓存。该组的 `read_bytes` 中位数约为文件大小的 81%。最初的缓冲版对照使用 `/proc` 的计时节拍，记录也在同一份数据中。 [逐轮数据和构建校验值](benchmark-results.json)

`perf` 的 CPU 采样中，`finish_task_switch` 占比从 6.12% 降到 3.73%。单独追踪四次串行完整下载，dlna-lite 的 `futex` 调用从 1,662 次降到 66 次，`rt_sigprocmask` 从 544 次降到 10 次。连续短写使 `sendfile` 从 272 次增至 1,102 次。ReadyMedia 在这组追踪中每次请求各调用一次 `fork` 和一次 `sendfile`。 [CPU 样本和系统调用计数](benchmark-results.json)

Both dlna-lite sendfile builds and ReadyMedia 1.3.3 served the same 141,007,690-byte MP4 from ext4 over WSL2 Alpine 3.25 loopback. The test obtained each URL through ContentDirectory Browse and verified the full-file SHA-256 and all 24 range payloads. Each warm round ran eight serial full downloads, sixteen full downloads with four clients, and ninety-six 1 MiB ranges with four clients. The server order rotated over nine rounds. Throughput uses wall time and includes cURL startup. Range time to first byte includes the HTTP response headers.

Linux cgroup v2 `cpu.stat` measures CPU time in microseconds across each server's threads and child processes. The cache-evicted workload used `fsync` and `POSIX_FADV_DONTNEED` on the media file before each single GET, affecting guest pages. Median `read_bytes` was about 81% of the file size in that workload. The earlier buffered-build comparison used `/proc` CPU ticks and remains in the same data file. [Per-run results and build checksums](benchmark-results.json)

The `perf` CPU sample share for `finish_task_switch` went from 6.12% to 3.73%. A separate trace of four serial full downloads showed that dlna-lite's `futex` calls fell from 1,662 to 66 and `rt_sigprocmask` calls fell from 544 to 10. Consecutive short writes increased `sendfile` calls from 272 to 1,102. ReadyMedia called `fork` and `sendfile` once each per request in that trace. [CPU samples and syscall counts](benchmark-results.json)

吞吐复测给阻塞线程的每次发送设了 32 MiB 上限。只有一路媒体传输时，遇到背压可以额外轮询一次，超时设为 1 ms。复测继续使用同一份 MP4 和 cgroup v2 CPU 计数。服务端使用相同的八个 vCPU，cURL 使用另一组八个 vCPU。每轮对单连接完整下载 8 次、四连接完整下载 16 次、四连接请求 96 个 1 MiB 字节段，三种构建轮换顺序，每个负载测九轮。缓存驱逐仍作用于 Linux 客户机。此前的 CPU 剖析数据使用当时的构建和调度条件。 [实现](../src/server/sendfile.rs) · [吞吐复测逐轮数据](benchmark-results.json)

The throughput follow-up caps each worker dispatch at 32 MiB. When only one media transfer is active, the worker can poll once at backpressure with a 1 ms timeout. The test reused the same MP4 and cgroup v2 CPU counters. The servers shared the same eight vCPUs, and cURL used a separate group of eight vCPUs. Each round ran eight serial full downloads, sixteen full downloads with four clients, and ninety-six 1 MiB range requests with four clients. The server order rotated over nine rounds per workload. Cache eviction applies to the Linux guest. The earlier CPU profiles use the builds and scheduling conditions from that run. [Implementation](../src/server/sendfile.rs) · [Throughput follow-up data](benchmark-results.json)

四连接专项优化允许 2–4 路媒体并发且当前响应至少剩 2 MiB 时，由阻塞线程执行最多 128 MiB 的 `sendfile`。发送等待由 Linux 的 `SO_SNDTIMEO` 控制，设置值为 2 ms。HTTP 读取继续使用非阻塞调用。九轮复测与前面的负载和 CPU 统计口径相同。四连接专项又单独测了 12 轮，每轮完成 16 次完整下载。 [实现](../src/server/sendfile.rs) · [逐轮数据与系统调用计数](benchmark-results.json)

With two to four media transfers active and at least 2 MiB remaining in the response, the blocking worker can call `sendfile` for up to 128 MiB. Linux uses the 2 ms `SO_SNDTIMEO` setting when waiting for socket space. HTTP reads stay nonblocking. The nine-round comparison used the same workloads and CPU counters described above. A separate twelve-round repeat ran sixteen full downloads per round with four clients. [Implementation](../src/server/sendfile.rs) · [Per-run data and syscall counts](benchmark-results.json)
