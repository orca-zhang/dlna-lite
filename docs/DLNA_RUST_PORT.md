# ZimaOS-Search DLNA 的 Go 实现与 Rust 移植

`e676a278` 是回退提交 `f5d8c23e` 的直接父提交。线上入口由 `main.go` 创建 `internal/dlna.Server`，再由 `HTTPServer` 注册路由。同包的 `Server.Browse` 是另一套直接调用接口，播放器请求走 `HTTPServer.resolveBrowseFiles`。`internal/refactor/dlna_server.go` 的播放端点返回 `501`，应以 `internal/dlna` 为移植基准。[启动入口](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/main.go#L77) · [HTTP 路由](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L291) · [另一套实现](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/refactor/dlna_server.go#L297)

在 ZimaOS-Search 仓库根目录运行以下命令，可导出三份 Go 实现和对应的三份测试。归档用于阅读，文件仓库和类型探测仍引用历史项目的内部包。

```powershell
git archive --format=zip --prefix=internal/dlna/ --output=dlna-go-e676a278.zip e676a278:internal/dlna
```

## 发现与 HTTP 路由

Go 版在搜索服务启动后创建独立的 DLNA HTTP 监听。`ZIMAOS_ENABLE_DLNA` 默认关闭，`ZIMAOS_DLNA_PORT` 默认 `8200`。设备类型是 `urn:schemas-upnp-org:device:MediaServer:1`，设备描述公布 `ContentDirectory:1` 和 `ConnectionManager:1` 两个服务。设备名是 `<hostname> - ZimaOS MDS`，`LOCATION` 指向 `http://<局域网 IPv4>:<端口>/device.xml`，IP 默认取首个启用的非回环网卡的 IPv4。[配置入口](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/main.go#L148) · [设备描述与发现](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/server.go#L37)

Go 版使用 `go-ssdp v0.1.0`，组播组是 `239.255.255.250:1900`。库对 `MAN: "ssdp:discover"` 和 `ST` 为 `ssdp:all`、`upnp:rootdevice` 或 MediaServer 类型的搜索发单播响应，固定返回 MediaServer `ST`、`USN: upnp:rootdevice` 和 `max-age=3600`。项目没有调用库的 `Alive()` 或 `Bye()`，HTTP 绑定错误也只在后台记录。Rust 版先成功绑定 HTTP 再开启发现，使用持久设备 UUID 统一设备描述的 UDN 与 SSDP 的 USN，按搜索目标返回对应的 `ST` 和 `USN`。多网卡时按接收接口给出客户端可达的 `LOCATION`，并在启动、续期和停机时发送相应的 `ssdp:alive` 或 `ssdp:byebye`。[Go 调用](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/server.go#L89) · [SSDP 库](https://github.com/koron/go-ssdp/blob/v0.1.0/advertise.go#L103) · [组播配置](https://github.com/koron/go-ssdp/blob/v0.1.0/internal/multicast/udp.go#L41)

| 方法和路径 | Go 版响应 |
| --- | --- |
| `GET /device.xml`、`GET /upnp/device.xml` | 同一份设备描述，列出两个服务的 `SCPDURL`、`controlURL` 和 `eventSubURL` |
| `GET /ContentDirectory.xml`、`GET /ConnectionManager.xml` | SCPD 服务描述，列出支持的 SOAP 动作和状态变量 |
| `POST /upnp/control/ContentDirectory1` | `Browse`、`Search`、`GetSearchCapabilities`、`GetSortCapabilities`、`GetSystemUpdateID` |
| `POST /upnp/control/ConnectionManager1` | `GetProtocolInfo`，旧 handler 对任意 POST 返回这份响应 |
| `SUBSCRIBE`、`UNSUBSCRIBE /upnp/event/{service}1` | `ContentDirectory` 和 `ConnectionManager` 的事件订阅，旧版也接受发往对应 `/upnp/control/{service}1` 的订阅请求 |
| `GET /media/{id}` | 按正整数 ID 查文件并返回原始字节 |
| `GET /upnp/debug/eventing` | JSON 事件统计，包括活跃订阅、通知次数、重试次数、按服务计数和 `system_update_id` |

[路由注册](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L291) · [ConnectionManager 与媒体 handler](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L1179)

## 媒体目录与原文件

1. **数据来源**。Go 版通过 `FileRepository.GetByID` 和 `ListByType` 或 `ListByTypeCursor` 读取现有元数据。候选类型依次是 `video`、`audio`、`img`、`other`，按有效媒体项累计最多 1,000 条，按 ID 去重后升序排列。`filetype.DetectMetadata` 会利用已有的检测结果，例如将旧索引里 `Type=other`、`DetectedMIME=video/mp4` 的记录识别为视频。Rust 目录只需为协议提供稳定 ID、允许共享的路径、标题、类型、MIME、大小和修改时间。接原索引时保留 ID 与已有检测结果，独立运行时从配置的共享目录构建同样的数据。[文件仓库接口](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/db/repository.go#L9) · [目录读取](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/library.go#L16) · [类型探测](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/filetype/detector.go#L74)
2. **SOAP 解析**。按 `SOAPACTION` 分派，解析 XML 元素的本地名，旧请求也允许 query 参数覆盖 SOAP Body。`ObjectID` 或 `ContainerID` 默认 `0`，`StartingIndex` 默认 `0`，`RequestedCount` 默认 `100`，`Filter` 默认 `*`。Go 版未知动作通常返回空的 HTTP `501`。Rust 版可按服务和动作精确匹配并返回 UPnP SOAP Fault，同时限制 XML 请求体大小。[动作分派](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L583) · [参数解析](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L1211)
3. **Browse 与 Search**。`0` 是唯一容器，文件 ID 为 `file:<整数>`，查单文件也兼容纯数字 ID。Go 版对根 `BrowseMetadata` 和 `BrowseDirectChildren` 都返回文件列表，文件的 `BrowseMetadata` 返回一条，文件的 `BrowseDirectChildren` 返回空。Rust 版的根元数据应返回 `id="0"`、`parentID="-1"` 的容器，根的子项再返回文件。搜索只查根，流程是取候选、匹配表达式、排序、最后分页。`RequestedCount=0` 表示返回剩余全部，`NumberReturned` 是当前页数量，`TotalMatches` 是分页前数量，旧版的 1,000 条上限在搜索和排序前生效。[Browse 与 Search 实现](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L1413)
4. **搜索与排序能力**。Go 版声明的 `SearchCaps` 为 `dc:title,upnp:class`，`SortCaps` 为 `dc:title`。搜索实现还处理 `res@size`（也接受 `@size`）和 `dc:date`，支持 `and` 优先于 `or`、括号、字符串 `contains`、类层级 `derivedfrom`、`exists` 和比较运算。排序接受逗号分隔的 `+`、`-` 字段，实际支持标题、类和日期，同值按 ID 升序。Rust 版按实际完成的字段公布能力，并为非法条件返回 Fault。日期在入库时统一时间单位，旧实现搜索会猜测秒和毫秒，排序却直接比较原始 `ModTime`。[能力常量](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L152) · [搜索解析](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L1548) · [时间与排序](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L2028)
5. **DIDL-Lite**。每个 `<item>` 携带 `id="file:N"`、`parentID="0"`、Go 版的 `restricted="0"`。视频用 `object.item.videoItem`，音频用 `object.item.audioItem.musicTrack`，图片用 `object.item.imageItem.photo`。默认输出 `dc:title`、`upnp:class` 和 `<res size="…" protocolInfo="http-get:*:<MIME>:*">绝对 URL</res>`。显式过滤能选 `dc:date` 和资源属性，Go 版没有时长数据。序列化两次，先对标题和 URL 等字段做 DIDL XML 转义，再把整个 DIDL 文档作为 SOAP `<Result>` 的文本输出。Rust 版使用标准 `urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/` 默认命名空间，旧代码用的是 `urn:schemas-dlna-org:metadata-1-0/DIDL-Lite/`。[DIDL 与 Filter](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L2197) · [SOAP 响应](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L2325)
6. **播放与拖动**。Go 版 `GET /media/{id}` 对非法 ID 返回 `400`，缺失记录或文件返回 `404`，再由 Echo `c.File` 交给 `http.ServeContent` 处理 Range 等 HTTP 文件语义。路由只显式注册 `GET`。Rust 版提供 `GET` 和 `HEAD`，复用现成的文件响应，验收 `200`、Range `206`、越界 `416` 和相应响应头。打开前验证 ID 确实在可见的共享目录索引里，并确保文件解析后仍在授权根目录内。旧实现直接按仓库 ID 取路径，Browse 的媒体筛选没有覆盖这个入口。[Go 媒体 handler](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L1195) · [Echo 文件响应](https://github.com/labstack/echo/blob/v4.11.4/context_fs.go#L11)

`ConnectionManager.GetProtocolInfo` 的 Go 版 `Source` 和 `Sink` 都是 `http-get:*:audio/mpeg:*,http-get:*:video/mp4:*,http-get:*:image/jpeg:*`。纯媒体服务端可以将 `Sink` 留空，让 `Source` 和 DIDL 资源的协议及 MIME 保持一致。文件直出，播放器负责解码。[Go 响应和常量](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L152)

## 目录更新与 GENA 订阅

- **更新号**。Go 版优先注册媒体变更监听，其次注册通用仓库变更监听。收到回调时递增 `SystemUpdateID` 并通知 ContentDirectory 订阅者。没有监听器时按请求重算最多 1,000 项的 FNV-1a 哈希，覆盖 ID、修改时间、更新时间、大小、类型和名称。Go 版对 `GetSystemUpdateID`、Browse/Search 的 `UpdateID` 和事件使用同一个值。Rust 可在发布目录变化后递增同一个 `u32` 版本号，符合 SCPD 的 `ui4` 声明。按媒体可见性的前后状态判断变化，覆盖文件从媒体改成非媒体的情况。[更新跟踪](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L197) · [快照哈希](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L2353) · [媒体变更来源](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/service/search_sync_repo.go#L87)
- **订阅状态**。新建 `SUBSCRIBE` 带 `CALLBACK: <http://…>`、`NT: upnp:event`，返回 `200`、`SID` 和 `TIMEOUT`。续订用 `SID` 和可选 `TIMEOUT`，取消用同一服务的 `SID`。旧版对无效订阅前提返回 `412`，续订或取消混带 `CALLBACK` 或 `NT` 时返回 `400`。默认 30 分钟，最大 24 小时，过期后清理。[订阅处理](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L707) · [过期与超时](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L864)
- **通知投递**。新建后异步发初始 `NOTIFY`，带 `NT: upnp:event`、`NTS: upnp:propchange`、`SID`、从 `0` 开始的 `SEQ`，请求体为事件命名空间下的 `<e:propertyset>`。ContentDirectory 发 `SystemUpdateID`，ConnectionManager 初始发 `SourceProtocolInfo` 和 `SinkProtocolInfo`。Go 版每次通知最多尝试 3 次，单次默认超时 5 秒，指数退避从 200 毫秒起、上限 2 秒，重试沿用同一 `SEQ`。网络错误、`408`、`429` 和 `5xx` 可重试，其他 `4xx` 直接移除订阅，连续 3 个通知周期失败也会移除。Rust 版按 SID 保序并限制回调目标为允许的局域网接收端，限制并发和订阅数。[投递策略](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L897) · [通知报文](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http.go#L1157)

## ZimaOS 管理接口

当前 OpenAPI 的 `/dlna` 与 `/dlna/config` 带 `/v2/zimaos` 前缀。`PUT /dlna` 接受 query `status=enable|disable`，状态 GET 枚举是 `enabled|disabled`。配置 GET/PUT 的字段是 `friendly_name`、`media_dir`（目录数组）和 `port`。历史 DLNA 服务用环境变量启停，搜索 API 的 `/stats` 只汇报 `enabled`、`running` 和 `eventing`。接入 ZimaOS 设置页时，可把这两个管理接口映射到 Rust 服务的配置和实际运行状态。播放器使用上面的 UPnP 路由。[管理 API 定义](https://github.com/IceWhaleTech/ZimaOS-Search/blob/93bff57db38ed715771b5918bf7fbe3fa0f5897a/api/zimaos/zimaos/openapi.yaml#L700) · [配置字段](https://github.com/IceWhaleTech/ZimaOS-Search/blob/93bff57db38ed715771b5918bf7fbe3fa0f5897a/api/zimaos/zimaos/openapi.yaml#L1655) · [Go 搜索 API 统计](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/api/handler.go#L289)

## Rust 实现顺序与验收

1. **先验证直连播放**。用一个共享目录和少量媒体验证设备描述、两份 SCPD、根和文件的 `BrowseMetadata`、根子项分页及 Range。已有 Axum/Tokio 时可用 `tower_http::services::ServeFile` 处理文件响应，用 XML 库解析 SOAP 和生成 DIDL，用 `UdpSocket` 加入 IPv4 组播。[历史 Browse 用例](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http_test.go#L277) · [历史文件 ID 用例](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http_test.go#L511)
2. **从同网段设备验证发现**。分别发 `ST: ssdp:all`、`ST: upnp:rootdevice` 和 MediaServer 搜索，从响应的 `LOCATION` 读取设备描述，再通过 DIDL 的绝对 URL 播放和拖动。测试从另一台设备进行，覆盖服务端发布的实际 IP 和端口。历史 `TestDLNAServer` 只检查启动及进程内 `Browse`。[历史启动用例](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/server_test.go#L11)
3. **补齐搜索和事件**。用三条可区分的媒体记录复用 Go 测试的断言，检查搜索先匹配、再排序、最后分页，测试含 XML 特殊字符的标题和 `other` 行的类型识别。对 GENA 验证初次订阅 `SEQ=0`、续订、媒体新增或删除后的 `UpdateID` 变化，以及取消订阅后停止通知。[历史搜索用例](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http_test.go#L597) · [旧类型识别用例](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/library_test.go#L11) · [历史订阅用例](https://github.com/IceWhaleTech/ZimaOS-Search/blob/e676a278042f64fef1a8f1062078746218364227/internal/dlna/http_test.go#L1222)

下面的直连检查可在 PowerShell 里运行。将 `$dlnaBase` 改成服务地址，`$dlnaResource` 填 Browse 返回的、大小至少为 16 字节的媒体 URL。Browse 应返回 `NumberReturned=1` 和 XML 转义后的 DIDL `<Result>`，最后一个请求应返回 `206`、`Content-Length: 16` 及 `Content-Range: bytes 0-15/<文件大小>`。

```powershell
$dlnaBase = 'http://127.0.0.1:8200'
$dlnaResource = "$dlnaBase/media/1"
$dlnaBrowse = @'
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Body>
    <u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">
      <ObjectID>0</ObjectID>
      <BrowseFlag>BrowseDirectChildren</BrowseFlag>
      <Filter>*</Filter>
      <StartingIndex>0</StartingIndex>
      <RequestedCount>1</RequestedCount>
      <SortCriteria></SortCriteria>
    </u:Browse>
  </s:Body>
</s:Envelope>
'@
curl.exe -fsS "$dlnaBase/device.xml"
$dlnaResponse = Invoke-WebRequest -UseBasicParsing -Method Post `
  -Uri "$dlnaBase/upnp/control/ContentDirectory1" -ContentType 'text/xml; charset=utf-8' `
  -Headers @{ SOAPAction = '"urn:schemas-upnp-org:service:ContentDirectory:1#Browse"' } `
  -Body $dlnaBrowse
$dlnaResponse.Content
curl.exe -fsS -D - -o NUL -r 0-15 $dlnaResource
```
