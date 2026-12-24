# v0.1 架构

同步组及其持久化、成员管理和切组事件语义见[同步组说明](groups.md)。组配置与设备信任共存于 `trusted_devices.json` version 2；旧 bare device map 在加载时迁移，首次写入保存新格式。任何信任/组持久化错误均 fail closed：核心断开或停止，修复存储后重启。

```text
Compose → ViewModel → Repository → ConnectService → JNI ┐
                                                       ├→ lava-core → QUIC / mDNS
Slint → controller → Linux clipboard platform layer ───┘
```

- `protocol/connect.proto` 是唯一线上协议定义；`crates/protocol` 构建生成 Prost 类型。
- `crates/core` 拥有身份、信任库、能力授权、配对状态机、连接、发现、重连和防回环。
- `CoreHandle` 启动专用 Rust 线程 / Tokio runtime，命令和网络消息都有有界队列；快照供 UI 使用，剪贴板事件供平台层消费。stop 关闭端点并 join 工作线程。
- 身份目录独占文件锁避免 GUI/headless 或重复 Android 初始化创建两套竞争会话。信任库临时文件 + fsync + rename 更新；存储失败不开放新信任。
- Linux UI 不执行网络和阻塞剪贴板命令。controller 在线程中调用 `wl-copy` / `wl-paste`，限制数据大小和执行时间。ksni 托盘负责显示/隐藏 UI；关闭窗口不停止共享核心，显式退出才停止。
- 两端 UI 各自实现、共享一套设计语言（来源 lava_note 的 MD3 Expressive 设计包），令牌、组件对照和平台差异见[界面设计](ui-design.md)。
- Android 生命周期由 Kotlin 服务控制，Rust 不启动/停止 Android 组件。JNI 只做类型转换和安全句柄注册。平台监听不能绕过 Android 剪贴板权限模型。
- JNI 的 JSON bytes 使用 Base64（不是整数数组），避免图像在 Java 堆上膨胀为数百万个装箱对象；线上 protobuf 仍使用原始 bytes。
- 文字和图片共用一个有界双向 control stream。扩展屏使用第二条双向流（视频 + 输入），由 `crates/core/src/display.rs` 管理：大数据不走 JSON 事件，应用通过 `CoreHandle::take_display` 取得 `DisplayChannel`（有界队列，非阻塞发送，带超时接收），队列满或帧排队超过 60 ms 时丢到下一个关键帧。会话挂在连接上而不是地址上，以后加入 Wi-Fi 直连等新链路时只是新的候选地址来源。
- Linux 扩展屏（`linux/app/src/display/`）：每个请求一条线程，KWin `zkde_screencast` 虚拟输出 → PipeWire → GStreamer H.264（硬件编码优先，x264 兜底）→ core；输入经 `org_kde_kwin_fake_input` 注入，坐标钳制在虚拟输出内。
- `crates/core/src/runtime.rs` 是 actor 本身：会话和连接、发现、配对、`Ready`，以及把命令、控制流消息和额外流路由到各服务。每个服务在 `runtime/` 下一个文件：`clipboard.rs`（剪贴板和同步组）、`second_screen.rs`（扩展屏会话）、`link.rs`（Wi-Fi 直连）、`select.rs`（链路选择）、`sync.rs`（数据同步权限和通道的准入、数量限制；字节由 `crates/core/src/sync.rs` 搬运，两个方向各有 256 KiB 缓冲，满了就等待，不丢数据；`crates/core/src/sync_socket.rs` 把通道接到一对 Unix socket，另一端作为文件描述符交给别的进程，每条通道两个线程）。控制流之后的每条双向流按首条消息归属一个服务，分派表是 `runtime/streams.rs` 的 `ExtraStream`：新的流类型加一个变体，在 `ExtraStream::open` 和 `Actor::extra_stream` 各加一行。
- Wi-Fi 直连（`crates/core/src/runtime/link.rs`）：core 决定何时把与某台设备的连接迁到 Wi-Fi Direct、谁建组、生成凭据并协商；平台只负责建组 / 加入（Android `WifiP2pManager`，Linux NetworkManager），通过 `LinkRequested` / `LinkReleased` 事件和 `LinkPrepared` / `LinkJoined` / `LinkFailed` 命令与 core 交互。加入方在组上拨号并携带一次性 token，两端据此用新连接替换旧连接；链路断开后由常规重连回到 LAN。详见 [Wi-Fi 直连](wifi-direct.md)。
- 链路选择（`runtime/select.rs`）：一个会话可有主连接和另一种路径上的备用连接。发起扩展屏的一方按纯函数 `decide()` 决定测量、建立直连、切换或留在局域网，测量流请对端按需求速率发送 1 秒；结论按地点记在信任库。扩展屏会话挂在设备上，换连接时由主机用 `DisplayOpen.resume` 在新连接上继续。详见 [链路选择](link-selection.md)。
- Android 数据同步（`android/.../sync/`）：和 Lava Note 之间用 `lava_plugin_api` 的 `com.lavacrafter.sync` 契约，两个方向各一个绑定服务，通道以文件描述符传递，内容不经过 Kotlin。`SyncTransportService` 由 Lava Note 绑定，给出受信任的设备和它们的变化，并打开通道；它和 `ConnectService` 在同一进程，通过 `SyncPeers` 相连。绑定它不会启动核心：没有启动过时 `localDeviceId` 抛异常，Lava Note 稍后重试；核心停止时设备变为离线，不报移除，因为 Lava Note 会忘记被移除的设备。对端开的通道由 `LavaNoteReceiver` 交给 Lava Note：先从核心取走，再绑定它的接收服务，绑定保持到核心报告 `sync_ended`。
- Android 扩展屏：`DisplayActivity` + `MediaCodec` 低延迟解码，JNI 把帧直接写入 direct `ByteBuffer`；输入编码为定长二进制记录。设计与路线图见[扩展屏](second-screen.md)。

首次配对仅交换认证证书、Hello、配对请求与用户确认。双方确认后写入受信任指纹并发送 Ready；只有本地信任 + 远端 Ready 的会话才可传输授权能力。重连复用固定的身份和授权，不再次显示验证码。
