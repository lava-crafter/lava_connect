# Changelog

## 0.1.0 — development preview

- Rust workspace、v1 protobuf、共享 QUIC/TLS Core 和核心事件模型。
- mDNS LAN 定位、会话绑定双端验证码、持久化信任、重连、撤销。
- 双向 UTF-8 / PNG 剪贴板协议、大小限制、防回环、单设备能力授权。
- Slint Linux UI、Wayland clipboard、系统托盘、headless 与 systemd 模板。
- Compose Android UI、JNI 和前台连接服务，普通模式剪贴板。
- Linux → Android 接收剪贴板直接尝试后台写入文字/PNG；异常时保留最新内容并回前台重试，后台读取仍受限。
- 可选 Android 后台自动读取剪贴板（KDE Connect 方式：监听 ClipboardService 拒绝日志并用透明 Activity 读取）；Shizuku 13.1.5 用于一键授予 `READ_LOGS` / 悬浮窗权限，敏感内容不自动发送（未做真机验收）。
- 核心自动测试、构建脚本、CI 和手动验收说明。
- 配对码改为双方各出随机数、一方先承诺后公开，修复中间人可以把两端的码凑成相同的问题；陌生设备发起的配对限制次数。**两端都要更新才能新配对**，已配对的设备不受影响。
- 通过 IPv4 / IPv6 地址手动添加设备并配对（QUIC 端点改为双栈），地址持久化后无需 mDNS 即可自动重连；两端可在设置中选择监听端口（默认固定 UDP 45893，`0` 为随机），并显示本机地址。
- 最多 16 个本地同步组、逐设备成员及组隔离；旧信任库迁移和旧协议 peer 默认组兼容（本轮最终验证及多机真机组验收待完成，见 [状态](docs/release-status.md)）。

- Android 实现和 Lava Note 之间的 `com.lavacrafter.sync` 契约，并向对端公布 `DATA_SYNC`：Lava Note 可以经已配对的设备同步，每设备默认关闭。设备详情里的「允许 Lava Note 同步」只在本机的 Lava Note 支持同步、对端也支持时显示（开发中，未真机验收）。构建需要相邻目录的 `lava_plugin_api`，AGP 升级到 9.5.1。
- 扩展屏第一期（开发中，未真机验收）：Android 平板作为 KDE Plasma 6 Wayland 的扩展屏。协议新增 `DISPLAY_HOST` / `DISPLAY_SINK` 能力（默认关闭）、`DisplayRequest` / `DisplayStop` 和第二条 QUIC 视频流；Linux 使用 KWin 虚拟输出 + GStreamer H.264（NVENC / VA-API / x264 / OpenH264 自动选择），触摸和鼠标经 fake_input 注入且限制在虚拟屏内；Android 使用 MediaCodec 低延迟解码。有 uinput 权限时，触摸经绑定到虚拟屏的 uinput 虚拟触摸屏注入，Plasma 可识别为触摸屏并切换触摸模式（附可选 udev 规则）。平板旋转或窗口大小变化时按新形状重新建立扩展屏，画面按比例显示，不再出现只占一半或拉伸。新增 `--second-screen-test` 和 `scripts/install-dev-desktop.sh`；desktop 文件 `Exec` 改为绝对路径并声明 `X-KDE-Wayland-Interfaces`。
- Wi-Fi 直连第一版（开发中，未真机验收）：已配对设备两端都打开「Wi-Fi 直连」后，可把连接迁到 Wi-Fi Direct，不经过路由器；扩展屏开始前自动迁移，失败回落 LAN。协议新增能力 `WIFI_DIRECT = 7`（默认关闭）、Hello 的 `link_roles` / `link_token` 和 `LinkPropose` / `LinkAccept` / `LinkHostReady` / `LinkClose`。Android 10+ 用 `WifiP2pManager` 按 core 给定的网络名和密码建组；Linux 通过 NetworkManager 以临时连接加入（不改默认路由和 DNS，不抢占正在使用的 Wi-Fi）。
- 链路选择（开发中，未真机验收）：扩展屏开始前先测量局域网是否够用（按扩展屏码率发 1 秒），不够才建立 Wi-Fi 直连并测量，更好才切换；每个地点的结论记住 7 天；可设为「总是使用直连」；两端显示所选连接的原因和测得的速率。同一设备可同时保持局域网和直连两条连接，直连断开时立即改用局域网；运行中的扩展屏随连接切换继续，不会退出。协议新增 `PathSelect`、`ProbeRequest` / `ProbeData`、`DisplayOpen.resume`、Hello 的 `wired` / `place`，每连接双向流上限 4。
- 数据同步权限（开发中，两个平台都还不公布）：协议新增能力 `DATA_SYNC = 8`，每设备默认关闭，两端都打开并都公布该能力才就绪；信任库每设备新增可选字段 `data_sync`（仍是 version 2，旧版本能读，没打开过的设备文件不变；但旧版本下次写信任库时会丢掉这个字段，降级再升级后数据同步要重新打开）；`Device` 新增 `data_sync_supported` / `data_sync_enabled` / `data_sync_ready`，`CoreConfig` 新增 `data_sync`。
- 数据同步通道（开发中，两个平台都还不公布 `DATA_SYNC`，所以用户看不到变化）：`DisplayMessage` 新增 `SyncOpen`，之后整条流是应用的原始字节；core 新增 `CoreHandle::open_sync` / `take_sync`、`SyncChannel` 和 `CoreEvent::SyncIncoming`；每连接双向流上限从 4 提到 8。`SyncChannel::into_socket` 把通道接到 Unix socket，JNI 新增 `syncOpen` / `syncTake`（返回文件描述符）和事件 `sync_incoming` / `sync_ended`。
- `Ready.allowed` 中不认识的能力改为忽略而不是断开连接，上限从 8 个值提到 16 个，以后新增能力不再让本版本断线（发送方仍只向公布了该能力的 peer 发送）。

真实设备验收和独立安全审计未完成，不是稳定版发布声明。
