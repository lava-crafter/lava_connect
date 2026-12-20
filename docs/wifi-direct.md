# Wi-Fi 直连链路（计划：Android ↔ Linux，供扩展屏和以后的文件传输使用）

**状态：步骤 1–4（路线 A）已实现，尚未真机验收（步骤 0 待做）。** 2026-12-10 起草并实现。

目标：两台已配对设备之间不经过路由器直接通 Wi-Fi。用于：

- 扩展屏：经路由器转发时每个包要在空中传两次，抖动和占用都翻倍；直连延迟更低、更稳。
- 没有可用 LAN：户外、酒店 / 校园网开了客户端隔离、只有网线的台式机配平板。
- 以后的文件传输：大文件吞吐。

不是新的网络栈：直连只给现有 QUIC core 提供**另一条可拨的地址**。身份、配对、TLS 指纹固定、能力授权全部不变；
`docs/second-screen.md`「链路无关」一节已经为此预留了 `Device.link`。

范围：第一期 Android（API 29+）↔ Linux（NetworkManager + wpa_supplicant）。Android ↔ Android 用同一套 Android 代码，顺带可用，但不在第一期验收。

## 先把分工说清楚

Rust core 不碰无线电：Android 只能用 Java 的 `WifiP2pManager`，Linux 要走 NetworkManager D-Bus，都是平台层的事。
与扩展屏的分工相同：

| 层 | 负责 |
|---|---|
| core（`crates/core/src/runtime/link.rs`，`runtime` 的子模块，直接操作会话表） | 何时升级、谁建组谁加入、协商消息、超时 / 重试 / 失败记忆、用直连地址拨号并替换旧连接、断链回落、向 UI 报告链路状态 |
| Android（`android/.../link/WifiDirectLink.kt`） | 权限、建组 / 加入、监听组状态、前台服务生命周期内持有组、空闲拆除 |
| Linux（`linux/app/src/link.rs`） | 通过 NetworkManager 加入或建立直连、监听设备状态、拆除；不需要 root |

## 几个开源项目怎么做的

| 项目 | 做法 | 对我们的启发 |
|---|---|---|
| Google Nearby Connections（Quick Share 内核，Apache-2.0） | 先用任何能用的介质（BLE / LAN）建立加密连接，再在这条连接里交换凭据，**升级带宽**到 Wi-Fi 直连或热点，成功后切过去，旧链路断开 | 直接照搬「升级」模型。它的 Linux 实现用 NetworkManager 做热点，Wi-Fi Direct 因 NM 不支持所需的 GO 流程而没有实现——和下面的路线分析一致 |
| KDE Connect | `LinkProvider`（LAN、蓝牙）各自产生 `DeviceLink`，一台设备可同时挂多条链路，按优先级选用；没有 Wi-Fi Direct | 链路来源 + 优先级的抽象；我们第一期只保留一条活跃连接，更简单 |
| gnome-network-displays（GPL-3.0） | Miracast 发送端，Linux 通过 NM 的 `Device.WifiP2P`（`StartFind` / `Peers`）找对端，再激活一个 `wifi-p2p` 连接 | Linux 走 NM P2P 的现成写法；它的 issue 里有大量网卡 / 驱动兼容问题，说明必须先做真机验证 |
| MiracleCast（LGPL） | 绕开 NM，直接控制 wpa_supplicant 的 P2P，并自己在组接口上跑 DHCP | 完全控制需要 root；作为最后的备选，第一期不做 |
| NearShare / rquickshare（Quick Share 的 Linux 客户端） | 没有共同 Wi-Fi 时的 Direct 模式依赖 NetworkManager 建热点 | 说明「Linux 只依赖 NM、不要 root」是可行的产品边界 |
| LocalSend、scrcpy | 只用 LAN / USB | 无 |

## Linux 端的路线选择

本机实测：Intel AX201（iwlwifi）、NetworkManager 1.58.1 使用 wpa_supplicant 后端，已有 `p2p-dev-wlo1`，
NM 暴露 `org.freedesktop.NetworkManager.Device.WifiP2P`（`StartFind`、`StopFind`、`Peers`）。
关键限制：**NM 不能直接建立自主 GO 组**，只能向一个指定的 P2P 对端发起连接，由 GO 协商决定角色；wpa_supplicant 的 D-Bus 在 Arch 上默认只允许 root。

| 路线 | Linux 做法 | 平板做法 | 优点 | 代价 | 结论 |
|---|---|---|---|---|---|
| **A. 平板建组，Linux 当普通客户端加入** | NM 普通 Wi-Fi 连接，SSID / 密码来自协商 | `createGroup(WifiP2pConfig.Builder)` 指定 `DIRECT-xx-…` 和密码，自己做 GO | 只用最普通的 NM 接口；两端**都没有系统弹窗**；不需要对端 MAC | Linux 的这块网卡离开原来的 Wi-Fi（台式机走网线时无所谓，笔记本会断网） | **先实现** |
| **B. 真正的 P2P 连接** | NM `wifi-p2p` 连接指向平板的 P2P 地址 | 同时向 Linux 的 P2P 地址发起 `connect`，`groupOwnerIntent = 15` 让平板当 GO | 网卡同时保留原来的 Wi-Fi（iwlwifi 支持站点 + P2P 并发） | 双向同时发起才能避免平板弹「连接邀请」，需真机验证；网卡 / 驱动兼容性参差 | 第二个实现，用于在 Wi-Fi 上的笔记本 |
| C. 绕开 NM 直接控制 wpa_supplicant | 自主 GO、指定频道 | 用 Builder 加入 | 控制最完整 | 需要 root 帮手，还要自己管 DHCP，与 NM 抢设备 | 不做 |

两条路线在 core 里只是 `role` 和参数不同，协商消息、拨号、替换逻辑完全共用。

## 升级流程（有 LAN 时）

```text
已有 LAN 连接（已信任、双方 Ready）
  → core 按策略决定升级（例如平板点「作为扩展屏连接」时）
  → 发起方 core 生成 SSID / 密码 → 控制流 LinkPropose{link_id, ssid, passphrase, 谁建组}
  → 对方检查授权后回 LinkAccept
  → 平板 core: LinkRequested{role=host} → Android 按给定 SSID / 密码建组 → LinkPrepared{组地址, 频率}
  → 控制流 LinkHostReady{link_id, 地址, 端口, 频率, token}
  → Linux core: LinkRequested{role=join} → NM 加入 → LinkJoined
  → Linux core 用平板的组地址（Android GO 通常为 192.168.49.1）拨号，Hello 带 link_token
  → 两端核对 token：新连接作为备用连接加入（见 [链路选择](link-selection.md)）
  → 由链路选择决定是否切过去（PathSelect）；手动「直接连接」立即切；局域网连接保留为备用
失败（任一步超时 20 s）：LinkClose，保持 LAN，记录失败，该设备 10 分钟内不再自动尝试
```

- **何时建立直连**由 [链路选择](link-selection.md) 决定：扩展屏开始前先测局域网，不够才建立直连并测量，更好才切换。运行中切换时扩展屏在新连接上继续（`DisplayOpen.resume`），不会重新开始。
- **直连断开**：平台报告 `LinkFailed`（或 QUIC 超时）→ core 关闭该连接，立即改用备用的局域网连接；没有备用时由现有重连逻辑回到 LAN。
- **空闲拆除**：因扩展屏自动建立的链路，扩展屏结束 2 分钟后拆除，省电，也让 Linux 网卡回到原来的网络；手动「直接连接」的链路保持到手动断开。
- 自动尝试失败后 10 分钟内扩展屏直接走 LAN；手动尝试失败则提示原因。

## 没有 LAN 时（第二阶段）

两端没有共同网络就无法协商，需要事先约定：

- 首次成功升级后，两端在信任库里为这一对设备保存一个随机的 `link_secret`（只经过已认证的控制流传输）。
- 平板上点「直连」：用 HKDF(`link_secret`) 派生出 SSID 后缀和密码建组。SSID 只含随机样子的后缀，不暴露设备名或 id。
- Linux 端在该设备离线时周期性（或在用户点「直连」后）扫描这个 SSID，看到就按路线 A 加入，然后照常拨号、校验指纹。
- 未配对设备的首次配对仍要求 LAN 或手动输入地址；以后可以用二维码携带 SSID / 密码 / 地址来做首次直连配对。

## 协议（v1 additive）

- 能力 `WIFI_DIRECT = 7`（5、6 已留给键鼠控制），每设备授权、默认关闭。Hello 的 `capabilities` 含 7 表示支持，
  新字段 `link_roles` 说明能建组（`LINK_HOST`）还是能加入（`LINK_JOIN`）；两端都能建组时 id 较小的一方建组。
  与扩展屏一样，`Ready.allowed` 只对 Hello 里公布了 7 的设备发送 7：旧版 core 收到未知值会断开（`runtime.rs` 的 `Body::Ready` 分支，新版已放宽到 1–4 和 7）。
  链路消息同理只发给公布了 7 的设备（旧版收到未知消息体会断开）。
- 控制流新增：
  - `LinkPropose{link_id, ssid, passphrase, proposer_hosts}`：发起方生成凭据并指明谁建组。
  - `LinkAccept{link_id}`；对方不允许、角色不一致或已有链路时回 `LinkClose` 拒绝，不断开连接。
  - `LinkHostReady{link_id, address, port, frequency_mhz, token}`：组已建好，加入方据此加入并拨号。
  - `LinkClose{link_id, reason}`：任一方结束或放弃。
- `Hello` 新增可选 `link_token`（32 位十六进制）：在直连上拨出的连接携带它。
- **重复连接合并规则修改**（`runtime.rs` `network_event` 的 `Session` 分支）：现在按「较小 id 发起的连接」保留。
  新规则：携带当前有效 `link_token` 的连接优先，其余情况不变。两端看到的是同一个 token，所以仍能收敛到同一条连接。
  token 一次性，用过或 `LinkClose` 后作废，防止旧 token 抢占。
- 同一时刻每台设备最多一个进行中的升级；收到对方的 `LinkOffer` 而自己也在发起时，按较小 id 一方的为准。

## core 与平台层的接口

与扩展屏一样走 `Command` / `CoreEvent`，链路事件同样不会因事件队列满而丢失。平台能力在启动时通过 `CoreConfig.wifi_direct`（`LinkSupport{host, join}`）告诉 core。

| 方向 | 名称 | 内容 |
|---|---|---|
| core → 平台 | `LinkRequested` | `link_id`、角色（`host` / `join`）、SSID、密码、频率（加入方为建组方报告的频率） |
| core → 平台 | `LinkReleased` | `link_id`、原因：拆组或离开；每个 `LinkRequested` 恰好对应一个 |
| 平台 → core | `LinkPrepared` | 建组方：组已建好，本机在组内的地址和频率 |
| 平台 → core | `LinkJoined` | 加入方：已在组内，core 开始拨号 |
| 平台 → core | `LinkFailed` | 原因（权限、不支持、找不到网络、组消失…）；建好后断开也用它 |
| 应用 → core | `StartLink` / `StopLink` | 用户手动开始（保持到手动结束）或结束 |

`Device` 增加：`link`（`lan` / `wifi_direct`）、`direct_supported` / `direct_enabled` / `direct_ready`（与扩展屏的三个字段同义）、`direct_state`（`idle` / `connecting` / `up`）、`direct_frequency_mhz`。

mDNS 解析结果中出现在链路上见过的对端地址会被过滤，链路结束后不会去拨一个已失效的组地址。

## Android 实现

- 权限：API 33+ `NEARBY_WIFI_DEVICES`（`usesPermissionFlags="neverForLocation"`），API 29–32 需要 `ACCESS_FINE_LOCATION`；`CHANGE_WIFI_STATE`。只在第一次用到时请求。
- API < 29 不公布 `WIFI_DIRECT`（`WifiP2pConfig.Builder`、`requestDeviceInfo`、`setGroupOperatingFrequency` 都是 29+）。
- `link/WifiDirectLink.kt`：`initialize` 一个 `Channel`，注册 `WIFI_P2P_CONNECTION_CHANGED` 等广播；建组前先 `removeGroup` 清掉残留组。
- 频道：已连 Wi-Fi 时让组跟随当前站点的频率（同频，避免网卡在两个频道之间分时切换导致抖动）；未连时优先 5 GHz。实际频率上报给 core 显示。
- 组只在 `ConnectService` 前台服务存活期间持有；服务停止即拆组。
- 应用的 QUIC 端点已绑定 `[::]`，P2P 接口的子网路由对普通应用可用，不需要 `bindSocket`（步骤 0 确认）。
- 路线 B：`connect(WifiP2pConfig{deviceAddress = Linux 的 P2P 地址, wps = PBC, groupOwnerIntent = 15})`，与 Linux 端同时发起。

## Linux 实现

- `link/nm.rs`：用已有的 zbus 调 NetworkManager，不新增 root 权限（普通桌面用户的 polkit 已允许 `network-control`）。
- 路线 A：`AddAndActivateConnection2`，`802-11-wireless.ssid`、`wifi-sec.psk`、`connection.autoconnect=false`、
  `ipv4.never-default=true`、`ipv4.ignore-auto-dns=true`、`ipv6.method=link-local`，标志 `volatile` / in-memory：
  **不改变本机默认路由和 DNS**，也不在用户的已保存网络里留下记录。用完 `DeactivateConnection`。
- 网卡正连着别的 Wi-Fi 时，路线 A 会断掉它，所以第一版直接报告失败（扩展屏回落 LAN），以后由路线 B 解决；台式机走网线时不受影响。
- 关闭省电（`802-11-wireless.powersave = 2`），`ipv4.may-fail = false`（core 拨的是组主的 IPv4 地址）。
- 路线 B：`StartFind` 找到平板的 P2P 地址后激活 `wifi-p2p` 连接（同样 `never-default`），NM 在 `p2p-wlo1-0` 上做 DHCP。
- 能力检测：有 `wifi` 设备才公布路线 A，有 `wifi-p2p` 设备才公布路线 B。

## 文件传输要提前定下的事

文件传输以后单独写计划，但链路层先满足它：

- 链路切换会换掉 QUIC 连接（quinn 没有多路径，也不做连接迁移），所以传输必须**可续传**：按 `transfer_id` + 偏移量恢复，校验整体哈希。
- 现在每个连接最多 2 条双向流（控制 + 扩展屏），键鼠控制计划再加一条。文件传输需要放宽上限，并统一「额外流首帧分派」（键鼠计划已提出）。
- 大文件开始前可以触发同样的升级；策略在 core 里统一。

## 授权与界面

- 每台已信任设备一个「Wi-Fi 直连」选项：关闭 / 需要时（扩展屏、大文件）/ 总是（离线时也尝试）。第一期标为实验功能，**默认关闭**，两端都打开才会升级。
- 设备详情显示当前链路和频率；Linux 设置里可选用哪块无线网卡、允许路线 A 断开当前 Wi-Fi 与否。

## 实施步骤

- [ ] **0. 真机验证**：平板 + 本机 AX201。代码已按路线 A 写好，验证可直接用应用（两端打开「Wi-Fi 直连」后点「直接连接」）。
  - 路线 A：平板用调试页建 Builder 组，Linux `nmcli` 加入；量 `iperf3` 吞吐、`ping` 抖动，跑扩展屏对比 LAN。
  - 路线 B：两端同时发起，确认平板不弹窗、谁当 GO、地址怎么分配。
  - 平板锁屏 / 应用切后台 / 前台服务被杀时组是否保持；平板 STA 与 GO 是否同频。
  - 结论写回本文；路线 A 不通则整个计划需重新评估。
- [x] **1. core**：状态机、协议消息、Hello 字段、合并规则、超时 / 失败记忆、`Device` 字段；`crates/core/tests/link.rs` 在 loopback 上由测试扮演两端平台（组地址 127.0.0.1）。
- [x] **2. Android**：权限、建组 / 加入、广播监听、频道选择、JNI 事件 / 命令。
- [x] **3. Linux**：NM 路线 A、能力检测、与 core 对接。
- [x] **4. 策略和界面**：扩展屏开始前升级、空闲拆除、两端开关和「直接连接 / 断开直连」按钮、链路状态显示。
- [ ] **5. 路线 B**（笔记本保留 Wi-Fi）。
- [ ] **6. 无 LAN 启动**：`link_secret`、派生 SSID、离线扫描加入。
- [x] **7. 文档**：`protocol.md`、`security.md`、`architecture.md`、`second-screen.md`、`testing.md`、`CHANGELOG.md`（步骤 5、6 完成时再补）。

自动测试：旧版 peer 不被断开；token 连接替换 LAN 连接且两端收敛到同一条；过期 / 重用 token 被拒；直连断开后回落 LAN；
同时发起升级只保留一个；失败退避；未信任 / 未授权设备不能触发升级。
真机测试：扩展屏 LAN 与直连延迟对比、拔掉路由器后的表现、锁屏、频繁进出、台式机网线 + 平板、笔记本 Wi-Fi + 平板（路线 B）。

## 已知限制和待验证

- **异频**：平板连着 2.4 GHz 路由器、Linux 要求 5 GHz 等情况下，网卡只能分时切换频道，延迟可能比走路由器还差。上报频率，必要时不升级。
- **路线 A 占用网卡**：Linux 只有一块无线网卡且正在用 Wi-Fi 上网时会断网。
- **OEM 差异**：部分 Android 设备会在省电或锁屏时拆组，或限制同时连 Wi-Fi 与 P2P。
- **NM 版本**：`wifi-p2p` 需要 NM ≥ 1.16、wpa_supplicant 后端（iwd 后端没有 NM P2P）。
- **Android 16 Wi-Fi Direct R2**（`isWiFiDirectR2Supported`、USD 服务发现、配对引导）：以后可以用来做无 LAN 的发现，第一期不依赖。

## 安全

- Wi-Fi 直连的 WPA2 只是链路加密，**不承担身份信任**：在直连上拨出的连接仍校验已固定的 TLS 指纹，未配对设备无法通过直连获得任何能力。
- SSID 和密码只经过已认证的控制流传输，每次升级随机生成（无 LAN 模式用 `link_secret` 派生）；日志不记录密码和 `link_secret`。
- 不改变本机默认路由和 DNS；直连接口上只有我们的 QUIC 端口在听。
- 只有已信任、双方 Ready、两端都打开直连的设备能触发对方建组或加入网络；升级请求有速率限制。

## 参考

- [Google Nearby（Linux 平台实现说明，第三方 fork 的文档）](https://deepwiki.com/kidfromjupiter/nearby/2.3-linux-platform-implementation)
- [NetworkManager `wifi-p2p` 设置](https://developer.gnome.org/NetworkManager/1.31/settings-wifi-p2p.html)、[`Device.WifiP2P` 接口](https://developer.gnome.org/NetworkManager/1.24/gdbus-org.freedesktop.NetworkManager.Device.WifiP2P.html)
- [gnome-network-displays](https://gitlab.gnome.org/GNOME/gnome-network-displays)、[MiracleCast](https://github.com/albfan/miraclecast)
- [AOSP Wi-Fi Direct](https://source.android.com/docs/core/connect/wifi-direct)、[Android 16 `WifiP2pManager` API 变更](https://developer.android.com/sdk/api_diff/36/changes/android.net.wifi.p2p.WifiP2pManager)
- 只参考思路；若复制代码，按 `third_party/README.md` 登记并确认许可证。
