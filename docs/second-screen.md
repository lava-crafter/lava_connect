# 扩展屏（第一期：Linux KDE Plasma 6 Wayland → Android 平板）

平板作为 Linux 的真正扩展屏：KWin 创建一块与平板分辨率、缩放匹配的虚拟输出，
桌面鼠标和窗口可以移动过去；平板上的触摸、鼠标和滚轮回传为 Linux 输入，且只能作用于这块虚拟输出。

范围：主机仅 KDE Plasma 6 Wayland（KWin ≥ 6.0，开发验证于 6.8），外屏仅 Android（API 26+，低延迟解码需 API 30+）。
传输、配对、身份认证全部沿用现有 QUIC core，不引入第二套网络栈。

## 角色与授权

| 能力 | 编号 | 含义 | 平台 |
|---|---|---|---|
| `DISPLAY_HOST` | 3 | 本机可以提供虚拟屏 | Linux |
| `DISPLAY_SINK` | 4 | 本机可以作为外屏显示对端画面 | Android |

- Hello 里公布本机支持的角色；UI 只根据能力决定是否显示「作为扩展屏连接」，不判断平台。
- 每台已信任设备单独授权，**默认关闭**。在主机上打开 = 允许该设备显示本机虚拟屏并向虚拟屏注入输入；在平板上打开 = 允许该设备把画面推到本机。
- Ready.allowed 只包含对端在 Hello 中公布过的能力（旧版本 peer 只接受 1、2，发其他值会被它断开）。
- 扩展屏会话要求：双方已信任、都已 Ready、未在配对；主机本地授权含 3 且对端 Hello 含 4、对端 Ready 含 4；平板侧对称检查。
- 关闭能力、撤销信任、断线、重复连接被合并，都会立即结束会话。

## 协议（v1 additive）

控制流（现有 Envelope）新增：

- `DisplayRequest`（平板 → 主机）：`session_id`（UUID）、期望宽高（物理像素）、`density_dpi`、`refresh_hz`、支持的编码、解码器上限（最大宽高、最大帧率）。
- `DisplayStop`（双向）：`session_id`、原因；主机拒绝请求也用它。

主机接受请求的方式是直接打开视频流：接受参数放在视频流首帧里，而不是另发一条控制消息，
因为 QUIC 不保证不同流之间的先后顺序，控制消息可能晚于视频流到达。

视频流（每连接最多一条额外双向流，由主机打开）：

- 帧 = u32 长度 + protobuf `DisplayMessage`，上限 4 MiB，与控制流的 Envelope 完全分开。
- 首帧必须是 `DisplayOpen{session_id, 实际宽高, 帧率, 编码}`，且匹配平板正在等待的请求；否则：最近刚结束的会话只重置该流，其他情况视为协议违规并关闭连接。
  在 `DisplayOpen` 之前就结束、被重置或 5 秒内没写完的流（请求被替换时主机会中途放弃）只重置该流，控制流和剪贴板不受影响；
  60 秒内超过 8 条这样的流视为异常，关闭连接。首帧格式错误或不是 `DisplayOpen` 仍是协议违规。
- 主机 → 平板：`DisplayFrame{pts_us, keyframe, data}`，H.264 Annex-B，一帧一个 access unit，关键帧带 SPS/PPS。
- 平板 → 主机：`DisplayInput{events}`、`DisplayKeyframeRequest`。
- 输入事件：触摸 down/move/up/cancel、指针移动、按键、滚轮；坐标是虚拟屏内归一化的 0..1。主机 core 校验有限值、范围、批大小（≤ 64），每秒超过 2000 个事件的部分直接丢弃。

## 延迟控制

可靠流在 Wi-Fi 抖动时会把旧帧全部排队重传，画面越来越慢。措施：

- 控制流 `set_priority(1)`，视频流 0，剪贴板和 Ping 不会被视频挤占。
- 每条流的接收窗口降到 512 KiB，限制在途数据量。
- 主机 core 的发送队列只有 2 帧；帧在队列里超过 60 ms，或队列已满，就丢弃，并一直丢到下一个关键帧，同时通知主机应用强制出关键帧。
- 平板解码出错、或首帧不是关键帧时，发送 `DisplayKeyframeRequest`。
- 主机 core 收到关键帧请求（或因帧过期开始丢帧）时置一个标志位，`next_feedback` 优先返回它；反馈队列被输入挤满也不会丢掉关键帧请求。
- KWin 只在画面有变化时才产生 PipeWire 帧；`pipewiresrc keepalive-time` 让静止画面也能定期出帧，关键帧请求才有响应。

## 应用接口

大数据不走 JSON 事件：

- 命令：`RequestDisplay`（平板）、`AcceptDisplay` / `RejectDisplay`（主机）、`StopDisplay`（双方）。
- 请求 30 秒内没有建立视频流（包括主机创建虚拟输出的时间），两端都放弃。
- 事件：`DisplayRequested`（主机）、`DisplayStarted`（双方，带实际参数）、`DisplayStopped`。
  这三种事件不会因为应用的事件队列满而丢弃：core 按顺序暂存，每 50 ms 重试（`Changed` 等事件仍可丢）。
- `RejectDisplay` 带 `session_id`，也用于结束已接受的会话（编码失败等）；只结束这一个会话，不会误伤设备随后的新请求。
  `StopDisplay` 按设备结束当前会话，只用于用户主动停止。
- 收到 `DisplayStarted` 后，`CoreHandle::take_display(session_id)` 取得 `DisplayChannel`：
  - 主机：`send_frame`（非阻塞，队列满返回 `Full`）、`next_feedback(timeout)`（输入批或关键帧请求）。
  - 平板：`next_frame(timeout)`、`send_input`、`request_keyframe`。
  - 任一端丢弃 channel 即结束会话。

## Linux 实现

- `kwin.rs`：`zkde_screencast_unstable_v1.stream_virtual_output_with_description`（v4），指针模式 embedded，
  拿到 PipeWire node；通过 `zxdg_output_v1` 跟踪这块输出的逻辑位置和大小（用户在系统设置里重新排列时会更新）。
  KWin 会给输出名加前缀（实测为 `Virtual-<name>`），所以按名字后缀或 description 匹配。10 秒内没有 `created` 则报错，并提示 kwinoutputconfig 问题（KDE bug 527401）。
  同一 bug 的另一表现：KWin 用 `kwinoutputconfig.json` 中没有 EDID 的输出共用的记录里保存的缩放，而不是请求的缩放（实测请求 960×600@2，得到 1920×1200@1）。
  画面分辨率不受影响，输入按 xdg-output 报告的实际几何映射也不受影响；只是桌面元素大小与预期不同，日志会提示用户在系统设置里调整。
- `encoder.rs`：GStreamer，`pipewiresrc path=<node> keepalive-time=250` → 编码器按顺序尝试
  `vah264lpenc`、`vah264enc`、`nvh264enc`、`x264enc`（zerolatency/ultrafast）、`openh264enc`；无 B 帧、CBR、
  关键帧间隔 2 s，`h264parse config-interval=-1` 输出 byte-stream/AU；`GstForceKeyUnit` 响应关键帧请求。
- `touchscreen.rs`：有 `/dev/uinput` 写权限时，创建一个 uinput 多点触摸屏（`INPUT_PROP_DIRECT`、Type B slot、坐标单位 = 流像素、分辨率按平板 dpi），
  再通过 KWin D-Bus（`/org/kde/KWin/InputDevice/eventN` 的 `outputName`）绑定到虚拟输出并读回确认。KWin 默认不给虚拟设备分配屏幕（KDE bug 450874），
  不绑定会落到别的屏幕，所以**绑定失败就销毁设备**，触摸退回 fake_input。这样 libinput / KWin 把它当真触摸屏：出现在「系统设置 → 触摸屏」，
  `tabletModeAvailable` 变为 true，Plasma 能自动进入触摸模式（KWin 的全局行为，主屏也会变）。读回必须关掉 zbus 的属性缓存，KWin 改属性时不一定发 PropertiesChanged。
  权限可用 `linux/packaging/udev/60-lava-connect-uinput.rules`（`uaccess`，默认不安装）。实现参考了 inputtino（MIT）和 Weylus 的思路，未复制代码。
- `input.rs`：同一触点或按键在未松开时再次按下，说明松开事件丢了（输入在负载高时会被丢弃），先补发松开再按下，避免之后每次点击都变成拖动。
  指针、按键、滚轮始终走 `org_kde_kwin_fake_input`；没有 uinput 时触摸也走它。归一化坐标映射到虚拟输出逻辑矩形并钳制在其内部，**远端无法点击主屏**。键盘不在第一期范围（fake_input v4 已有 `keyboard_key`，以后接平板实体键盘时再加）。
- 受限接口需要 desktop 文件声明 `X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,org_kde_kwin_fake_input`；
  KWin 用 `Exec` 第一个参数的规范路径匹配可执行文件，所以 `Exec` 必须是绝对路径（`/usr/bin/lava-connect`）。
  开发时用 `scripts/install-dev-desktop.sh` 生成指向 `target/` 的 desktop 文件。部分会话（例如设置了
  `KWIN_WAYLAND_NO_PERMISSION_CHECKS` 或较新的 KWin 默认放行）不做检查，开发机上即使没装 desktop 文件也可能成功。
- `--second-screen-test WxH`：不连接平板，创建临时虚拟输出并编码 8 秒，输出编码器、帧率、码率和输出位置。
- 缩放：`density_dpi / 160`，按 0.25 取整，范围 1–3；帧率钳到 60；分辨率超过平板解码器上限时等比缩小。

## Android 实现

- `DisplayActivity`：全屏沉浸、常亮；`SurfaceView` + `MediaCodec("video/avc")`，API 30+ 开 `KEY_LOW_LATENCY`。
- 方向与尺寸：不锁方向（targetSdk 36+ 在大屏上系统本来就忽略方向锁）。请求尺寸取窗口布局后的实际大小（不是整块屏幕，分屏/小窗也对），
  并等 300 ms 不再变化才发，避免在旋转动画中途测量。画面按流的宽高比居中显示、两侧留黑边，不拉伸。
  窗口形状和流的宽高比相差超过 3%（旋转、分屏调整）时，先停解码再重新请求；core 以「replaced by a new request」结束旧会话，
  `DisplaySessions` 在 `Waiting.replacing` 里认出旧会话并只关闭其句柄，界面不退出。主机等旧会话的线程删掉旧虚拟输出后再创建新的（同名输出会让位置和输入跟踪认错）。
  代价：每次旋转都会重建虚拟输出，上面的窗口会被 KWin 移回其他屏幕；不想跟随旋转可以关掉平板的自动旋转。
- JNI 直接把帧写进 direct `ByteBuffer`（前 9 字节为 pts + 标志），避免每帧分配和 JSON/Base64。
- `DisplayInput`：`MotionEvent` → 定长二进制事件批（纯函数，可单测）。
- `DisplaySessions.started` 只接受本机正在等待的那个会话，其他的交还句柄关闭（关闭即结束会话）。
- `DisplayActivity` 是 `singleTask`：对另一台设备点「作为扩展屏连接」时，在 `onNewIntent` 中结束当前设备的会话，再请求新设备。
- 解码器连续 3 次出错（期间没有渲染出任何一帧）即放弃并提示，不会无限重建。
- 设备详情：对端 Hello 含 `DISPLAY_HOST` 且双方授权时，显示「作为扩展屏连接」；能力开关增加「扩展屏」。

## 链路无关（为 Wi-Fi 直连预留）

- 扩展屏会话挂在**会话**上，不挂在地址上。链路切换 = 旧连接断开 → 会话结束 → 平板自动重新请求（从关键帧开始），不依赖 QUIC 连接迁移。
- `Device.link` 显示当前连接走的链路（`lan` 或 `wifi_direct`）。两端都打开「Wi-Fi 直连」时，平板请求扩展屏前先做一轮[链路选择](link-selection.md)：测量局域网够不够，不够才建立并测量直连。运行中换连接时主机在新连接上以 `DisplayOpen.resume` 继续同一会话（关键帧开始），画面不中断；平板按帧到达延迟判断当前连接是否跟不上，跟不上时重新选择。
- Wi-Fi 直连自带的 WPA2 不承担身份信任，身份仍只靠 TLS 证书固定。

## 路线图（不在第一期）

- 二期：平板扬声器（PipeWire 虚拟 sink → Opus → AudioTrack，作为同一视频流里的新消息）。
- 三期：xdg-desktop-portal ScreenCast(VIRTUAL) + RemoteDesktop/libei fallback；手写笔压感（在现有 uinput 路径上加数位板设备，同样绑定输出）。
- 四期：平板为主机（Shizuku shell 权限下的 VirtualDisplay、输入注入、系统音频采集；电脑键鼠经 libei 捕获）。
- Wi-Fi 直连链路：第一版已实现（路线 A），见 [Wi-Fi 直连](wifi-direct.md)。

## 参考项目与许可证

第一期代码全部自行编写，未复制第三方源代码。参考过的设计：KDE krdp / krfb-virtualmonitor（KWin 虚拟输出用法）、
moonlight-android（MediaCodec 低延迟参数）、scrcpy。若以后复制代码，须按 `third_party/README.md` 登记，
并确认许可证（GPL-3.0-only 代码会使整体分发受 GPL-3.0-only 约束，优先只参考思路）。
