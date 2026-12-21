# 键鼠控制（计划：Linux KDE Plasma 6 Wayland → Android 平板）

**状态：计划，尚未实现。** 2026-12-07 确定采用 Shizuku + UHID 路线。

电脑鼠标推过屏幕边缘后，电脑光标隐藏，平板上出现 Android 自己的鼠标指针；可以点击、悬停、右键、滚轮、拖动，
点中输入框后用电脑键盘打字（走平板自己的输入法，包括中文）。推回边缘就回到电脑。

这不是[扩展屏](second-screen.md)：操作的是平板自己的 Android 界面，不创建虚拟屏，不传画面。

范围：控制方仅 KDE Plasma 6 Wayland，被控方仅 Android。配对、身份认证和传输沿用现有 QUIC core。

## 路线选择

普通 Android 应用不能向其他应用注入键鼠，所以平板端是决定路线的一侧。

| 平板端做法 | 鼠标 | 键盘 / 中文 | 代价 | 结论 |
|---|---|---|---|---|
| A. Shizuku + UHID 虚拟键鼠 | 系统真指针，悬停、右键、滚轮都有 | 等同实体键盘，走平板输入法 | 平板要运行 Shizuku，重启后通常要重新启动它 | **采用** |
| B. 电脑伪装成蓝牙键鼠 | 同 A | 同 A | 要改系统蓝牙配置，另外配对 | A 验证不通过时的备选 |
| C. 无障碍服务 + 自绘光标 | 只能模拟手势，无真正的悬停和右键 | 要自己写输入法 | 体验差 | 不采用 |

依据：scrcpy 的 UHID 模式是同样做法；AOSP `shell.te` 允许 shell 域读写 `uhid_device`。
选 UHID 而不是 uinput：UHID 只需 `write()`，Kotlin 用 `android.system.Os` 即可；uinput 需要 ioctl，`shell.te` 里也没有明确提到它。

## 数据流

```text
鼠标碰到边缘 → InputCapture portal（libei）截获键鼠 → QUIC 输入流
            → Android ConnectService → Shizuku UserService → /dev/uhid → 系统鼠标和键盘
返回：平板边缘悬浮条收到 hover → QUIC 输入流 → Linux 释放截获
```

## 角色与授权

| 能力 | 编号 | 含义 | 平台 |
|---|---|---|---|
| `INPUT_SOURCE` | 5 | 本机可以把键鼠送给对端 | Linux |
| `INPUT_TARGET` | 6 | 本机可以被对端的键鼠控制 | Android |

- 每台已信任设备单独授权，**默认关闭**，两端都打开才生效。会话条件与扩展屏对称：已信任、都已 Ready、未在配对、双方授权且 Hello 公布过对应能力。
- 关闭能力、撤销信任、断线立即结束会话，并松开所有按键。
- **旧版兼容**：较早的 core 收到不认识的值、或多于 8 个值的 `Ready.allowed` 会断开连接；现在的 core 最多接受 16 个值并丢弃不认识的值（`crates/core/src/runtime.rs` 的 `known_grants`）。
  所以 `ready_for` 只对 Hello 里公布了 5 / 6 的设备发送新能力，并把 5 / 6 加进 `KNOWN_GRANTS`。
- 同一台平板正在作为扩展屏时，暂停对它的键鼠控制，避免两者争用同一条屏幕边缘。

## 协议（v1 additive）

- 输入流是由 Linux 打开的一条额外双向流，只对公布了 `INPUT_TARGET` 的设备打开。
  现有 core 要求额外流的首帧是 `DisplayOpen`，否则关闭连接；因此接收端改为按首帧类型分派到扩展屏或键鼠控制。
- 流优先级 2，高于控制流（1）和视频流（0），大剪贴板不会卡住键鼠。
- Linux → Android：进入 / 离开、相对移动、按键按下 / 松开、滚轮、键盘按下 / 松开（evdev 键码）。
- Android → Linux：就绪 / 不可用（附原因，如 Shizuku 未运行）、边缘返回、心跳。
- 排队的相对移动可以合并；按下和松开保持顺序，**绝不丢弃**。
- Android 侧 core 校验数值范围和批大小，并限制速率；超限时只丢移动。

## Linux 实现（新建 `linux/app/src/control/`）

- 用 `ashpd`（portal）和 `reis`（libei 协议），两者都是 MIT。
- 开发机上已确认：KWin 6.8.4、xdg-desktop-portal-kde 6.8.4，`InputCapture` 接口 version 2，`SupportedCapabilities` 为 7（键盘、指针、触摸）。
- `CreateSession2` + `Start(persist_mode=2)`，保存 `restore_token`（一次性，每次启动后换新）。首次会弹 KDE 授权框。
  非沙盒程序可能需要先通过 `org.freedesktop.host.portal.Registry` 登记应用 ID。
- `GetZones` 后在所选一侧的最外缘设置 pointer barrier；收到 `ZonesChanged` 重新计算。
- 收到 `Activated` 才开始转发；`Release` 附带 `cursor_position`，让光标回到边缘内侧（协议规定合成器可以不采纳）。

返回和防卡死（按先后）：

1. 平板边缘悬浮条。
2. 应用自己的返回快捷键。截获期间按键都到本应用，由本应用识别，不转发给平板。
3. 平板 2 秒没有心跳或断线，自动 `Release`。
4. KDE 自带的 `Meta+Shift+Esc`（Disable Active Input Capture）。触发后需要重新 `Enable`。

## Android 实现

- 新增一个 Shizuku UserService，AIDL 只有「创建键鼠、发送输入报告、销毁」，**不提供执行命令的接口**，与现有 `ShizukuGrantService` 分开。
  `daemon(false)`，应用退出时一起结束，设备随之移除。
- 鼠标用 16 位相对位移 + 滚轮的 HID 描述符；键盘由 evdev 键码转成 HID usage。转换表和报告编码写成纯函数，便于单测。
- 边缘悬浮条：`TYPE_APPLICATION_OVERLAY`，1 像素，透明，接收 `ACTION_HOVER_ENTER`。悬浮窗权限已在 manifest 中声明，现有 Shizuku 授权流程也会授予。
  - 进入平板时指针可能就停在悬浮条上，所以要先离开悬浮条才开始生效，避免立刻弹回。
  - 按住按键拖动时不产生 hover，因此拖动不会误返回。
- 键盘设备在首次按键时才创建，闲置一段时间后移除；鼠标在首次进入时创建。

## 实施步骤

- [ ] **0. 验证（不写代码）**：平板接 adb，用 `scrcpy -KM` 试鼠标、中文输入和软键盘行为。不通过则改走路线 B。
- [ ] **1. 协议和 core**：能力 5 / 6、输入流、首帧分派、校验和限速；loopback 测试。
- [ ] **2. Android**：Shizuku UserService、HID 编码、边缘悬浮条、断线清理、JNI。
- [ ] **3. Linux**：portal 会话、边缘截获、事件转发、四种返回方式。
- [ ] **4. 界面**：两端设备详情加「键鼠控制」开关；Linux 可设平板在哪一侧（默认右侧）、指针速度和返回快捷键；Android 显示 Shizuku 状态。
- [ ] **5. 测试和文档**：更新 `protocol.md`、`security.md`、`architecture.md`、`CHANGELOG.md`。

自动测试：授权条件、旧版 peer 不被断开、断线松键、移动合并不影响按键顺序、按键转换、HID 报告编码。
真机测试：中文输入、反复进出边缘、拖动、锁屏、断网、Shizuku 中途退出、与扩展屏切换。

## 已知限制和待验证

- **软键盘**：Android 认为接了实体键盘时，手指点输入框可能不弹软键盘；插拔键盘会改变系统配置，个别应用会刷新界面。步骤 0 重点看这一点。
- **进入位置**：相对鼠标无法指定绝对坐标，第一版从指针上次停留处出现，不保证与电脑上的高度对齐。
- **指针速度**：Linux 和 Android 可能各做一次加速，用指针速度设置补偿。
- **键盘布局**：传的是物理键位，布局由平板设置决定。
- **悬浮条失效**：锁屏和会隐藏悬浮窗的敏感页面上收不到 hover，只能用快捷键返回。
- **Shizuku**：平板重启后通常要重新启动。

## 安全

打开后，这台电脑相当于插在平板上的键鼠，能操作整台平板，权限远大于扩展屏（后者只能作用于虚拟屏）。因此：

- 默认关闭，两端分别授权；所有事件走现有 QUIC / TLS 连接，不另开端口。
- Shizuku 服务接口保持最小，只接受定长输入报告。
- 日志不记录键码或任何输入内容。

## 参考

- [AOSP shell.te](https://android.googlesource.com/platform/system/sepolicy/+/refs/heads/main/private/shell.te)
- scrcpy：[键盘](https://github.com/Genymobile/scrcpy/blob/master/doc/keyboard.md)、[鼠标](https://github.com/Genymobile/scrcpy/blob/master/doc/mouse.md)
- [ashpd InputCapture](https://docs.rs/ashpd/latest/ashpd/desktop/input_capture/struct.InputCapture.html)
- [lan-mouse](https://github.com/feschber/lan-mouse)：同样用 Rust + InputCapture + reis，只参考思路；若复制代码，按 `third_party/README.md` 登记。
