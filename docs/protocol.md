# 协议 v1

组扩展为 v1 additive：Ready 可协商 `clipboard_groups_supported` 与 `clipboard_group_ids`；只公布当前组中将该 peer 列为成员的组。ClipboardPayload 的 `group_id` 为空表示默认组。旧 peer 只能使用默认组，禁止向其发送自定义组内容。详细成员/兼容规则见[同步组说明](groups.md)。

发现服务：`_lava-connect._udp.local.`，TXT：`id`、`name`、`platform`、`version=1`。广告不可信，仅用于定位。
连接后，广告 `id` 必须等于 TLS 对端叶证书 DER 的 SHA-256（64 位小写十六进制），Hello 中的 id 也必须一致。
QUIC 端点绑定双栈 `[::]`（`IPV6_V6ONLY=false`），同一端口同时服务 IPv4 与 IPv6；系统禁用 IPv6 时回退为仅 IPv4。mDNS 解析优先使用 IPv4 地址，IPv6 地址作为备选（链路本地地址带上收到记录的接口 scope）。
手动输入的地址（`1.2.3.4`、`1.2.3.4:5`、`2001:db8::1`、`[2001:db8::1]:5`、链路本地需带接口 `fe80::1%wlan0`；省略端口时为 45893）不预设 id：拨号后由 TLS 证书得出对端身份并自动发起配对。配对后地址写入信任库 `address` 字段，之后按该地址重连时严格校验已固定的指纹。仅一端知道地址时由该端拨号，不受 mDNS「较小 id 拨号」规则限制；双方同时拨号产生重复会话时，两端都保留由较小 id 一方发起的连接。

QUIC 使用 TLS 1.3、ALPN `lava-connect/1`，两端都必须提供证书并证明私钥持有。最多八个并发双向流：第一个是控制流，其余按首帧分为扩展屏视频流（由主机打开）、测量流和数据同步流；无单向流、无 0-RTT。每条流的接收窗口 512 KiB，控制流发送优先级高于视频流，视频流高于数据同步流。
控制流帧 = 网络字节序 u32 长度 + protobuf Envelope；长度上限 8 MiB + 4096。长度先验证后分配。

1. 首帧 Hello，协商协议版本与 text/image capabilities。v1 不接受其他版本。
2. PairRequest 开始配对，双方交换随机数后展示会话绑定六位码（见文末“配对码”）；PairConfirm 代表该端用户确认。只确认一端不保存身份、不发送剪贴板。
   UI 确认命令必须携带用户看到的 pairing_code，核心再次比较当前会话，拒绝失效弹窗确认。
3. 两端确认后持久化信任，互发 Ready（允许的 capabilities）。已信任重连直接交换 Ready。`Ready.allowed` 最多 16 个值，接收方丢弃不认识的值、不断开；更早的版本遇到不认识的值会断开，所以发送方仍只把扩展能力发给在 Hello 中公布了它的 peer。
4. Clipboard 包含 UUID、origin_device_id、MIME、bytes、毫秒时间戳、SHA-256(MIME + NUL + bytes)。接收时校验授权、来源、大小、类型、哈希，拒绝未授权消息并关闭连接。
5. Ping 保持应用流活性；QUIC 自带保活和空闲超时。未授权/未完成配对会话 120 秒后断开。
6. 扩展屏（v1 additive）：能力 `DISPLAY_HOST = 3`（Linux）、`DISPLAY_SINK = 4`（Android），每设备默认关闭。Ready.allowed 只向在 Hello 中公布了对应角色的 peer 发送 3/4，因为 v0.1 peer 遇到未知值会断开。平板发 `DisplayRequest`，主机接受时直接打开视频流，首帧 `DisplayOpen` 携带实际宽高、帧率和编码（QUIC 不保证不同流之间的顺序，所以接受参数不走控制流）；拒绝或结束都用 `DisplayStop`。视频流帧 = u32 长度 + protobuf `DisplayMessage`，上限 4 MiB。未授权或不匹配的视频流：最近结束的会话只重置该流，其他情况关闭连接。完整设计见[扩展屏](second-screen.md)。

7. Wi-Fi 直连（v1 additive）：能力 `WIFI_DIRECT = 7`，每设备默认关闭；Hello 新增 `link_roles`（`LINK_HOST` 能建组 / `LINK_JOIN` 能加入）和 `link_token`。`Ready.allowed` 与链路消息只发给 Hello 中公布了 7 的 peer。控制流新增 `LinkPropose`（发起方生成 `DIRECT-xy-…` 网络名和密码，指明谁建组）、`LinkAccept`、`LinkHostReady`（组地址、端口、频率、一次性 token）、`LinkClose`。加入方加入组后向组地址拨号，Hello 带 token；两端凭同一 token 认出这条连接并用它替换原连接（无 token 的连接不能替换直连连接）；过期或不匹配的 token 连接直接关闭。完整设计见 [Wi-Fi 直连](wifi-direct.md)。
8. 链路选择（v1 additive，只与公布了 7 的 peer 使用）：一台设备可同时有两条连接（主连接 + 另一种路径上的备用连接），两条上来的消息都接受，只在主连接上发送。直连连接建好后先作为备用；`PathSelect{direct}` 让对端把主连接换成指定的那种（对端若还没登记该连接，5 秒内补做）。额外双向流首帧可以是 `DisplayOpen` 或 `ProbeRequest{rate_kbps, duration_ms}`：后者请对端以该速率发送 `ProbeData{sent_us, padding}` 直到时长结束再结束流（速率 ≤ 100 Mbit/s，时长 ≤ 2 s，每连接 2 秒最多一次）。`DisplayOpen.resume` 表示在新连接上继续同一扩展屏会话，首帧为关键帧。Hello 新增 `wired`、`place`（Linux 端：本连接接口是否有线；默认网关 MAC + 子网的 SHA-256 前 16 字节）。详见 [链路选择](link-selection.md)。
9. 数据同步（v1 additive）：能力 `DATA_SYNC = 8`，表示这台设备上的应用能经 core 与 peer 同步自己的数据；平台在 `CoreConfig.data_sync` 打开后才在 Hello 中公布。每设备默认关闭，用 `SetCapability { capability: 8 }` 开关；允许状态存在信任库该设备的 `data_sync` 字段，不放进 `allowed`（旧版本会把 `allowed` 的每个值都发出去）；旧版本读得了这个字段，但下次写信任库时会丢掉它。本机没公布 8 时仍可关闭（不能打开），以便撤回之前存下的允许。`Ready.allowed` 只在本机公布了 8、本机允许、对端 Hello 也公布了 8 时才带 8；会话中开关会重发 `Ready`。`Device` 新增 `data_sync_supported`（两端都公布了 8）、`data_sync_enabled`（本机允许）、`data_sync_ready`（两端都允许、都公布、对端已连接）。

   数据同步流：两端都就绪后，任一端可开一条双向流，首帧是 `DisplayMessage.sync_open`（`SyncOpen { channel_id }`，由打开方生成的 UUID）。**首帧之后两个方向都是应用的原始字节，不再分帧**，core 不解析。FIN 表示这一方向结束，另一方向可以继续；不能只凭 FIN 判断对方做完了，由应用协议自己确认。拒绝和中止用 QUIC 流错误码（reset 和 stop 相同）：0 未说明，1 不允许同步，2 通道太多，3 应用拒绝、中止或 30 秒内没人取走，4 5 分钟没有数据；不认识的码按 3 处理。打开方在收到对端第一个字节之前、且开流不到 20 秒时不 reset，改用 FIN 加 stop，否则对端可能还没读到首帧，会把它算作被放弃的流。因撤销允许而结束时不发 FIN，以免没传完的内容像是传完了：先只发 stop，等对端也 stop 或过 3 秒再 reset；这期间已交给 QUIC 的字节仍可能送达。接收方按本机的允许状态检查；对端的 `Ready` 可能比 `SyncOpen` 晚到，开流后 5 秒内不因为它而关闭；已信任的设备在重新配对期间开的流只拒绝，不断开连接。每台对端每个方向最多 2 条，整机最多 8 条，超出的拒绝，不断开连接；流已结束的通道在应用释放它之前（包括没人取走时）仍占名额，因为它可能还存着没读的数据。写入成功不代表对端收下了，由应用协议确认。通道不随连接换链路，连接断开即结束，由应用重开。

剪贴板类型：UTF-8 `text/plain`、`image/png`，最大 8 MiB。
PNG 必须有完整 IHDR/IEND，尺寸限制为 1600 万像素；核心不解码图像像素，平台层负责实际解码。
最近 256 个 ID 和 hash 用于去重；30 秒内相同 hash 不从本地 watcher 重发。此窗口也会抑制相同内容的重复手动发送。
平台实际写入前提交 MarkClipboardApplied 刷新该 hash 的抑制窗口；Android 收到后直接尝试后台写入，抛出异常则保留最新内容，回前台重试时再次刷新窗口。已有 PNG 不重新编码，保留同一 hash。
远端内容不被转发给第三台设备。payload 不会进入日志。

配对码（v2）：双方各出一个 32 字节随机数，指纹较小的一方先承诺、后公开，中间人因此无法先看到码再调整自己的输入。

1. 任一方发起时发 `PairRequest`。指纹较小的一方在其中带承诺 `commitment = SHA-256("lava-connect pairing commitment v2" ‖ binding ‖ 自己的指纹 ‖ 随机数)`；另一方发的 `commitment` 为空。指纹较小的一方收到空的请求时，也用带承诺的 `PairRequest` 回应。
2. 指纹较大的一方收到承诺后发 `PairNonce`（自己的随机数）。
3. 指纹较小的一方收到后算出码，再发 `PairNonce` 公开自己的随机数；对方核对承诺后算出同一个码。承诺对不上、重复或长度不对都关闭连接。码算出之前的 `PairConfirm` 无效。

`binding` 是 TLS exporter（label `lava-connect pairing v2`，32 字节）。码 = SHA-256(`"lava-connect pairing code v2"` ‖ binding ‖ 排序后的双方指纹 ‖ 承诺方随机数 ‖ 另一方随机数) 的前 32 位模 1,000,000，格式 `123 456`。exporter 不覆盖客户端证书，所以不能只靠它：v1 的码只由 exporter 和指纹得出，中间人可以反复改自己的证书，直到两端的码相同。

现在中间人每比较一对码（两端各一个）只有百万分之一的机会，用户仍需真实比较。为了不让它靠反复重连碰运气，未信任设备发起的配对同一时间只能有一个，每 120 秒最多接受 8 次，这样它每 120 秒最多比较约 16 对；10 秒内没有交换完随机数的配对会被关闭，不占位置。本机用户发起的不限；用户在本机点过配对的设备，120 秒内可以不受限制地反过来请求一次，所以次数被别人占满时，在两台设备上都点配对，或都输入对方的地址，仍能配上。用户发起的配对没拿到码就结束时，发起的设备会提示这样做。Hello 的 `pairing_nonces` 表示支持 v2；对没有公布它的 peer 拒绝配对，不退回 v1，否则中间人可以要求降级。已配对的旧版本照常重连。
