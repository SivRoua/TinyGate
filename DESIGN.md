# TinyGate 设计文档

##  食用方法：

每一条设计标明时间，废弃设计用 ~~删除线~~划掉留痕。

## example：

### 2026-11-10 示例标题

~~打算加上叮咚机打勾胶~~[2026-11-11]前面设计废除，因为出现了见缸🐎。



---

### 2026-11-10 基本设计框架

#### 1. 项目定位
基于 ESP32-C6 的多协议边缘物联网网关，实现低功耗蓝牙 (BLE) 与 Zigbee 设备接入，通过 Wi-Fi 接入云端，并提供边缘与云端双自动化控制能力。

#### 2. 硬件系统设计
- 核心主控: ESP32-C6 芯片，单芯片负责 Wi-Fi 6、BLE 5.3 以及 IEEE 802.15.4 (Zigbee 3.0) 射频时分共存。
- 电源与 UPS: ~~18650 锂电池配合动态电源路径管理芯片，实现外接供电与电池无缝切换。配备主电源掉电中断检测 GPIO 与电池电压 ADC 采样。~~ [2026-11-21] 改为超级电容掉电保持，只负责快速保存窗口；见下方“电源改为超级电容保持”。
- 本地存储: MicroSD 卡 (SPI 接口)，挂载 FATFS，用于持久化存储本地 rules.toml 规则文件、系统运行日志以及断网数据队列。
- 人机交互: 
  - 0.96 寸 OLED 显示屏 (I2C 接口，SSD1306)，显示 IP 地址、网络状态、设备数量与联动事件流。
  - 物理功能按键，用于配网触发、页面切换或规则重载。

#### 3. 网络与协议架构
- 感知层接入:
  - Zigbee: 网关作为协调器 (Coordinator) 组网，测试端利用另一块 ESP32-C6 通过多 Endpoint 技术模拟复合传感器。
  - BLE: 网关作为 Central/Observer，通过手机或多播工具模拟多个不同广播与连接设备。
- 抽象物模型: 网关内部统一抽象为标准事件结构 (设备标识、协议类型、端点、属性、数值、时间戳)。
- 云端通信: 基于 Wi-Fi 运行 MQTT 客户端，上报设备状态及告警，接收云端控制指令与规则更新。支持断网本地缓存与联网断点续传。

#### 4. 自动化双引擎设计
- 本地边缘引擎 (TOML): 
  - 运行在网关内部，基于触发-条件-动作 (TCA) 模型。
  - 解析 SD 卡中的 rules.toml，实现脱机离线状态下的局域网毫秒级自治联动。
- 云端高级引擎 (Python):
  - 运行在云端服务器，订阅 MQTT 数据流。
  - 负责跨网关协同、多源数据融合、历史时序分析及第三方 Webhook 接口联动。

#### 5. 软件工程与语言选型
- 架构分工:
  - 底层系统与通信: 采用 C 语言 (ESP-IDF)，调用官方底层库以保证 Wi-Fi、BLE 及 Zigbee 射频协议栈的稳定共存。
  - 边缘规则引擎: ~~核心规则解析与状态机计算可采用 Rust 编写为静态库，通过 C FFI 接口与 C 语言主工程链接，利用 Rust 类型安全特性解析 TOML 并执行匹配。~~
  - 人机界面任务: 建立低优先级后台异步任务驱动 OLED 刷新，避免阻塞关键射频时序。

---

### ~~2026-11-10 C <-> Rust FFI 胶水层设计与落地~~
~~- **组件架构**:~~

  - ~~将 Rust 边缘规则引擎封装为独立的 ESP-IDF 标准组件（`tiny-gate/components/rule_engine`）。~~
  - ~~在 CMake 中通过 `add_custom_command` 驱动 `cargo build --target riscv32imac-unknown-none-elf --release` 编译为 `librule_engine.a` 静态库直连主固件。~~
- ~~**内存安全与零跨界拷贝**:~~
  - ~~统一物模型采用 C ABI 兼容结构体：事件入参 `tg_event_t`、动作出参 `tg_action_t` 及通用数值标签联合体 `tg_value_t`。~~
  - ~~触发结果采用 C 函数指针回调机制 (`tg_action_callback_t`)，执行动作直接在调用者栈与上下文内派发，杜绝跨语言堆内存分配与泄漏风险。~~
- ~~**宿主/嵌入式双模支持**:~~
  - ~~硬件目标：`#![cfg_attr(not(test), no_std)]`，目标架构 `riscv32imac-unknown-none-elf`，启用 `panic = "abort"` 与 size 优化。~~
  - ~~单元测试：在 PC 宿主机直接运行 `cargo test --lib`，支持极速本地断言与 TCA 规则算法验证。~~

### 2026-11-12 以Rust为基座，esp-idf初始化C组件库

推翻先前设计，由于C是驱动层，而Rust是调用者，反而用cargo管理rust项目，用rust调用C函数更方便。因此推翻了先前C底座，rust作为组件的设计。

新的设计：rust为底座，以C为驱动层引出各设备的公开函数供rust层调用。

#### 落地实现与工程结构
- **Rust 顶层架构**:
  - 基于 `esp-idf-svc` (std 路线) + `embuild`，目标芯片 `esp32c6` (RISC-V 目标架构 `riscv32imac-esp-espidf`)。
  - 框架版本：升级至 `esp-idf-svc 0.53`，ESP-IDF 底层 SDK 全面切换至 `v6.1`，通过 `.cargo/config.toml` 配置 `ESP_IDF_VERSION = "v6.1"`。
  - 链接与运行时：通过 `.cargo/config.toml` 配置 `ldproxy` 链接器与 `build-std = ["std", "panic_abort"]`。
- **C 驱动组件下沉 (`components/c_drivers`)**:
  - 独立 ESP-IDF 标准组件结构，包含 `CMakeLists.txt`、`include/c_drivers.h` 与 `src/c_drivers.c`。
  - 模块化暴露硬件接口：电源掉电检测与保持电压采样（2026-11-21 起为超级电容方案）、OLED SSD1306 显示流、MicroSD 存储挂载、Zigbee 3.0 协调器与 BLE 接入能力。
  - 在 `Cargo.toml` 中配置 `package.metadata.esp-idf-sys.extra_components` 联动 ESP-IDF 构建体系，由 Rust `src/drivers/board/power.rs` 统一提供类型安全封装。

### 2026-11-13 网关、云端与客户端通信契约

- Rust 网关通过 MQTT/JSON 与云端通信；Web 与微信小程序通过 HTTPS/JSON 共用后端 API，WSS 提供状态通知。
- 接口、公共模型、命令生命周期、错误码及联调样例统一维护在 [contracts/README.md](contracts/README.md)。该目录是协作开发基线，不表示功能已经实现。
- 硬件/C 负责设备协议映射，Rust 负责网关消息与执行语义，云端负责 API、权限与客户端；跨边界修改共同确认并同步更新契约与样例。
- 首期通过两台 ESP32-S3 BLE 执行模拟器验证独立控制、实际反馈、超时和重复请求；当前扫描接口不能视为已完成 GATT 控制。

### 2026-11-20 屏幕只能由 UI 层更新

- **规则**：OLED 的所有更新必须经由 `crate::ui`（`Ui` 及其方法），任何业务代码不得直接持有或调用 `Display` 驱动。
- **落地**：
  - `Display` 从 `Hardware` 槽位中移除，由 `Ui::new()` 自行探测并独占整个固件周期；业务代码从类型上就拿不到屏幕驱动，旁路在编译期即被封死。
  - 旧的 `update_oled(display, ...)`（直写 `show_status`，会覆盖第 0 行）废弃，替换为 `update_status_page(ui, line1, line2)`：写状态对（第 2/4 行）、保留顶栏，同样隐藏探测降级的 `Option`。
  - `radio_bench` 不再从 `Hardware` 拆出 `Display` 自建 `Console`；`zigbee_demo` / `coexist::run` 的屏幕参数统一改为 `&mut Option<Ui>`。
- **理由**：顶栏（第 0 行）成为全局持久状态条（无线电图标 + 时间），只有 UI 层有权编排行布局；同时为后续"UI 任务 + 消息队列"的多任务演进预留唯一所有者。
- 显示屏生命周期约定：屏幕所有者（当前为 `main` 持有的 `Ui`）park 在主循环中即可停帧观察；释放所有权 = 干净关机（熄屏 + 释放 I2C）。禁止用 `forget` 保帧。

### 2026-11-21 M1 重构：网关产品主线取代演示分发

- **分层确认（C 底座 / Rust 业务）**：C 组件拥有全部底层读写；Rust 只做上层业务。`drivers/`、`radio/`、`platform/` 仅是 `tg_*` C 函数的薄封装；`gateway/` 不直接触碰硬件 API（identity 的 NVS 属业务数据持久化，走 esp-idf-svc 服务封装，是唯一显式例外）。全部验证 bench 移入 `demo` 分支（基线 c3bdc22）。
- **异步模型（embassy-on-esp-idf）**：`embassy-executor 0.10`（platform-std + executor-thread）+ `embassy-time 0.5`（官方 std driver，自起 tick 线程）+ `embassy-sync` 通道。纯 esp-hal/no_std 路线不可行——三射频共存绑定 ESP-IDF。双 executor：主 executor 跑无线电服务与定时器；UI 独立线程跑自己的 executor 并自降优先级，落实"低优先级人机界面任务"。
- **物模型与总线**：`gateway/model.rs` 按 contracts v1 定形（属性名 snake_case、值 bool/number/string、顶栏/状态行渲染约定）；`gateway/bus.rs` 单一静态 embassy 通道（32 深与 C 队列对齐），服务 `try_send`、UI `try_receive`。
- **连接身份**：`gateway/identity.rs` NVS 持久化 `boot_counter`、boot 级 `boot_id`、启动内递增 `seq`；`gateway_id` 占位 `tinygate-dev`，配网里程碑落地。
- **Zigbee 服务**：demo 的入网/发现/配置上报/在场流程迁入 `gateway/zigbee.rs`（60 s 入网窗、HA profile 端点匹配、15 s 在场判定，`gateway/presence.rs` 纯逻辑可宿主测试）；命令执行与 TX-confirm 验证留待 M2 复用 `radio/zigbee_check`。
- **Send 标记放宽**：`Display`/`Coordinator` 移除 `PhantomData<Rc<()>>` 的 !Send 断言——embassy 任务需跨 await 持有；单实例由 AtomicBool 守卫，串行契约由服务任务结构保证（executor 不迁移任务线程）。
- **critical-section 实现**：esp-idf crates 不注册 `critical-section` 符号；`src/app/runtime.rs` 以 FreeRTOS `vPortEnterCritical/vPortExitCritical` 提供全固件唯一实现，供 embassy-sync 总线使用。
- **构建修复前置**：`build.rs` 现转发 ESP-IDF configure 环境给 ninja，regen 失败降级为 warning（此前任何依赖变更都会 panic 并死锁构建）。
- **待上板验证**：std tick 线程与双 executor 定时器唤醒；ZB 图标随协调器 ready 点亮；入网窗内传感器上报 → 顶栏时钟秒级走动 + "PEER/TEMP" 状态行；复位后 `boot_counter` 递增（NVS 生效）。

### 2026-11-21 Rust 代码按产品能力重组

- **问题**：原 `src/` 仍按验证 bench 的形状划分——`drivers/`、`radio/`、`platform/` 三套平行的 C 外壳，加上根目录的 `hardware.rs`/`runtime.rs`；产品能力（接入、物模型、上云、规则）没有自己的落点。
- **新顶层**：`app/`（组合根与板级装配）、`drivers/`（全部 `tg_*` 薄封装 + 统一 Lease）、`gateway/`（产品领域与能力服务）、`ui/`（唯一屏幕写者）。详见 [docs/architecture.md](docs/architecture.md)。
- **依赖方向**：`main → app → gateway → drivers`；`ui → drivers`（仅 display）；`drivers` 不反向依赖业务。
- **产品落点**：Zigbee 服务迁至 `gateway/access/zigbee/`；物模型与事件拆为 `gateway/device.rs`、`gateway/event.rs`；后续 M2 命令、M3 上云、M4 规则分别落在 `gateway/command.rs`、`gateway/uplink/`、`gateway/rules/`，不在 `src/` 预建空模块。
- **UI 拆层**：`console/` 状态机不再依赖 `Display`，由 `ui/mod.rs` 作为后端适配；`icon.rs`、`macros.rs`、`view.rs` 分离；`Value::display` 从物模型移到 `ui/view.rs`，领域层不再知道 5x7 字体。
- **历史路径**：旧 `src/c_drivers.rs` 现为 `src/drivers/board/power.rs`；旧 `src/runtime.rs` 现为 `src/app/runtime.rs`。

### 2026-11-21 电源改为超级电容保持

- **决定**：取消 18650 锂电池与电池管理。电源路径改为超级电容保持，只提供主电源丢失后的短时保存窗口，不追求续航或持续运行。
- **产品行为**：检测到 mains loss → 立即停止射频/上云等非必要工作 → 在保持窗口内按优先级保存关键状态 → 停止业务并等待电源耗尽；恢复供电按冷启动处理，`boot_counter` 递增。
- **保存内容**：命令去重与结果、离线事件队列、日志尾、必要的设备/规则状态。保存顺序与实现由存储/命令模块提供，电源驱动不决定业务写什么。
- **不提供的接口**：电池电压、SoC、剩余续航、长时间 UPS 运行。`drivers/board/power.rs` 只暴露 `init`、`mains_lost`、`rail_voltage`；`rail_voltage` 仅用于估算保存窗口，不是电量。
- **窗口标定**：超级电容容量、掉电检测 GPIO/ADC 引脚与保存预算待硬件确认并实测；未标定前不得在代码或 UI 承诺具体毫秒数，也不得把“已发起保存”报告为“已保证落盘”。
- **落点**：`components/tg_power` 保留电源保持接口，等待板级检测与采样；Rust 门面为 `drivers/board/power.rs`；掉电编排在 `gateway/power.rs`，依赖 M3 的存储与命令日志。

### 2026-11-28 Rust / C 责任边界

- **背景**：2026-11-12 定下“Rust 底座、C 驱动”，2026-11-21 定下“C 拥有底层读写、Rust 只做上层业务”。但 `b47da04`、`3fdafd0` 由 C 侧直接改写 `src/gateway/`、`src/drivers/` 并在 `src/**` 内加入测试模块，分层只剩文档。自本条起按目录与提交人划定边界，不再靠默契。
- **归属**：
  - Rust 主线（kanaDE）：`src/**`、`Cargo.toml`、`Cargo.lock`、`build.rs`、`.cargo/**`、`rust-toolchain.toml`、`tests/zigbee-host/**`。`src/**` 内的所有 `#[cfg(test)]` 测试模块同属 Rust 主线。
  - C 组件（Reacher）：`components/**`，含 `include/` 公开 ABI 头、`src/` 实现、`CMakeLists.txt`、`Kconfig`、`idf_component.yml`；C 侧测试放 `components/<name>/test/**`（设备端 Unity）或 `tests/*_test.c`（主机 gcc）；对应驱动文档也由 C 侧维护。
  - 共享、需双方确认：`contracts/**`、`DESIGN.md`、`docs/architecture.md`、`partitions.csv`、`sdkconfig.defaults`、`components_esp32c6.lock`，以及 `Cargo.toml` 中 `extra_components` / `bindings_header` 这类跨边界构建接线。
- **硬规则**：
  1. C 侧不修改 `src/**` 下任何文件。为了测试 C 组件也不行：mock、fixture、临时打印、`#[cfg(test)]` 模块都不许塞进 `src/`。C 组件的测试落点见上。
  2. Rust 侧不直接改 `components/**` 的 C 实现。发现 C 侧缺陷走 issue 或 PR 评论，由 C 侧修复；Rust 侧只维护 `src/drivers/**` 里的 `extern "C"` 声明与类型安全门面。
  3. ABI 变更（`components/*/include/tg_*.h`、`components/platform_bindings.h`）必须成对交付：C 头文件变更与 Rust 门面适配放在同一变更集，或明确拆成“C ABI → Rust 适配”两个连续 PR。只改头导致主线编译失败不算完成，PR 描述必须写“ABI 变更”。
  4. 一个 PR 只动一侧目录。跨边界改动必须显式标注并请对方 review；禁止借 `feat(zigbee)` 之类 scope 顺带重排、格式化、改写对方目录。
  5. 判定标准是语言归属，不是目录名：Rust 代码（含 `tests/zigbee-host/**` 这类宿主测试夹具）只由 Rust 侧维护。C 侧可以运行该夹具、在 issue 里提出用例需求，但不能直接改；现有 Rust API 不可测时，由 Rust 侧先做可测性重构。
- **图标豁免（唯一例外）**：Rust 侧可以为新增或调整 OLED 图标，直接修改 `components/tg_display/src/display_canvas.c` 的 `icons[]` 半字形表与码位注释，并在同一 PR 更新 `src/ui/mod.rs` 的图标常量。范围仅限图标数据；不得顺手改 `glyph()`、字体表、`tg_canvas_*`、`display_canvas.h` 或其他 C 文件。需要扩大图标数组结构或调整码位规划时先与 C 侧确认。
  - 当前 `0x90..0xFF` 被 `tests/display_canvas_test.c` 约定为空白；扩展图标若越过 `0x8F`，由 C 侧同步调整该测试，Rust 侧不直接改 `tests/*_test.c`。
  - 除本豁免外，`components/**` 仍按第 2 条归 C 侧。
- **测试责任**：
  - C 驱动行为（SDK 调用、队列、绑定/上报、掉电采样）由 C 侧在 C 测试中证明，不能只靠 Rust 单测反推。
  - Rust 业务语义（去重、超时、状态机、UI 渲染）由 Rust 侧在 `src/**` 单测或 `tests/**` 宿主测试中证明；测试 mock 的是 `drivers` 门面，不是 C 源码。
  - 上板联调共同进行，验收记录分清各自负责项；“联调需要”不构成 `src/**` 的写权限。
- **执行**：`.github/CODEOWNERS` 对两侧目录分别要求对应 owner review，PR 模板加入边界检查项；GitHub 分支保护需开启 “Require review from Code Owners” 才会真正生效。发现越界提交时要求拆分，不合并混合提交。
- **历史处理**：`b47da04`、`3fdafd0` 已合并的混合改动不回滚；其中位于 `src/**` 的测试模块由 Rust 侧接手维护，后续修改按本条执行。若其中测试实际在验证 C ABI 语义，迁移到 `components/<name>/test/**` 或 `tests/*_test.c`，不留在 `src/`。

### 2026-11-28 Rust 主线重写：一个策略、两个 seam

- **问题**：Zigbee 的 Rust 侧有 `Service` / `Active` / `Maintenance` / `Transaction` / `Receipt` / `Operation` 六层状态，`mod.rs` 1007 行且测试混在实现里；`app` 用 `Box::leak` 和重复 `thread::Builder` 装配 executor；UI 为固定 21×8 状态页却保留终端式 console/macros；`drivers` 预建了 M3–M5 才用的 Wi-Fi/BLE/SD/电源/温度封装。
- **新结构**：
  - `gateway/zigbee/` 只有一个策略状态机 `service.rs`：peer 表、`Pending` 匹配、发现/绑定/上报/轮询、命令回读与恢复都在同一处。`mod.rs` 仅保留 `Coordinator` 任务适配。（2026-12-06 起按关注点拆分为 `service/` 子模块，策略仍只有一个，见同日条目。）
  - `drivers/radio/zigbee_event.rs` 定义 `Radio` seam；`gateway/command/model.rs` 定义 `Store` seam。策略只依赖这两个 trait，宿主测试用 fake radio + 内存 store 驱动真实策略，不碰 C/NVS。
  - `app/mod.rs` 用 `StaticCell<Executor>` 和单一 `spawn` helper；没有 `Box::leak`，UI 线程和主 executor 只装配一次。
  - `ui/mod.rs` 改为固定版式：图标 + `ViewState` 纯文本 + 一次 `Ui::draw`；删除 console/macros。原 console 分页测试随该功能一起移除，不是为通过测试而削弱断言。`gateway/model.rs` 合并原 `device.rs` 与 `event.rs`。
  - 删除主线未使用的 `drivers/net`、BLE、SD、电源、温度封装；按上表在 M3–M5 落地时加回，不预建空模块。
- **不变**：C ABI、`tg_*` 组件、contracts、命令日志格式与保留规则、Zigbee 发现/上报/回读行为都不变；C 侧文件未改动。
- **结果**：`src/` 从 41 个文件约 4.2k 行降到 26 个文件约 3.2k 行；宿主测试 13 个全过，`cargo check` 通过。`static_cell` 只用于 executor 静态槽，避免 `Box::leak`，无运行时开销。后续若继续压代码，优先删行为而不是压状态机。

### 2026-12-06 Zigbee 策略按关注点拆分

- **问题**：`gateway/zigbee/service.rs` 约 1.1k 行，peer 表、receipt 匹配、命令执行、端点配置与 ZCL 解码混在一个文件；新增状态需要在无关代码间跳转，评审也难以按关注点阅读。
- **新结构**：`service.rs` 保留 `Service` 编排、状态分发和共享时序表；按职责拆为：
  - `service/peer.rs`：`Peer`/`Endpoint`/`Phase`、在线/掉线、地址与端点查找。
  - `service/pending.rs`：`Op`/`Receipt`/`Pending` 的 TSN 与早到响应匹配。
  - `service/command.rs`：`CommandJob`、写/回读、恢复、终态与结果持久化重试。
  - `service/setup.rs`：读/绑定/配置上报/轮询的端点流水线。
  - `service/decode.rs`：ZCL 属性解码、上报参数与支持的 cluster。
- **边界不变**：仍只依赖 `Radio` 与 `Store` 两个 seam；宿主测试仍用 fake radio + 内存 store，不碰 C/NVS。子模块用显式 `#[path = "service/*.rs"]` 声明，使固件构建与 `tests/zigbee-host` 的 `#[path]` 包含解析到同一批文件，不复制源码。
- **不变**：Zigbee 行为、命令日志格式与保留规则、UI 快照与上云队列契约未改；C 侧文件未改动。
- **验证**：宿主测试 14/14；`cargo check`、`cargo clippy --all-targets`、两个 crate 的 `cargo fmt --check` 通过。上板验证未执行。

### 2026-12-27 M4 存储与本地规则、断网续传及 M5 贯穿硬件收口

- **背景**：M1–M3/M5 基础通信跑通后，仍缺少 TF 卡挂载、本地 TCA 自动规则、MQTT 断网持久化续传，以及 Board3 的超级电容掉电保护、物理按键交互、多页 OLED、状态绿灯与芯片温度遥测。
- **核心改动（Rust 主线单侧，零 `components/**` 修改）**：
  - **M4 存储与本地规则**：新增 `drivers/board/sdcard.rs`（`Lease` 单所有者）、零依赖手写 `gateway/rules/`（`rules.toml` 子集解析 + TCA 引擎，支持迟滞、冷却、目标去重与目标在线门控）、`gateway/storage/`（`rules.tmp` → `sync_all` → 字节回读校验 → `rules.bak` 安全换盘；局域网 `GET/PUT /api/v1/rules`；`bus.rs` 独立 `RULES` 通道）。
  - **M4/M3 断网续传与重连同步**：新增 `gateway/storage/spool.rs`（`/sdcard/offline.ndj` 128 KiB 有界配额 + `offline.pos` 游标，重连按 `"replayed": true` 限速回放并压缩归零，兼容 ESP-IDF FatFs 先删后建与关句柄截断语义）；MQTT 重连发布 `management::live_snapshot_events()` 实时快照以同步离线期间已连上的子设备在线态。
  - **命令日志本地槽位回收**：在 `gateway/command/mod.rs` 新增 `acknowledge_local_results()`，局域网/本地规则命令（`expires_at_ms.is_none()`）本地确认回收 NVS 64 槽位，不再向云端 MQTT 误发 `command_results`。
  - **M5 贯穿能力**：
    - 掉电检测与保持：`drivers/board/power.rs`、`gateway/power_policy.rs`（启动 `GPIO14=HIGH` 自动 `Unarmed` 防 USB 误关机，观测到外电 `LOW` 后布防并 40 ms 去抖）、`gateway/power.rs`（掉电停上云 → 同步并安全卸载 `/sdcard` → 切 OLED 紧急页 → 释放 `GPIO18`）。
    - Board3 绿灯与芯片温度：`drivers/board/led.rs`（`GPIO6`）、`drivers/board/temperature.rs`（SoC 内部温度），复用 `power_service_task` 零新增任务/栈开销，暴露至 `/api/v1/info` 与 OLED 第 2 页。
    - 物理按键与多页 OLED：扩展 `drivers/board/button.rs` 双击接口，新增 `gateway/button_service.rs`（Board3 SW1 `GPIO7`：短按切 3 页 OLED、双击开 Zigbee 60 s 入网、长按切换配网 QR）；`ui/mod.rs` 保持唯一写屏路径，首页合并温湿度使 5 属性同屏可见；`local_service.rs` 新增 `POST /api/v1/zigbee/permit_join` 并规整浮点 JSON 至 2 位小数。
- **边界不变**：严格遵守 `main -> app -> gateway -> drivers` 与 `ui -> drivers(display only)`；未改 `components/**` C 源码与 ABI 头文件。
- **验证**：
  - Host Tested：`tests/zigbee-host` **61/61 通过**。
  - Build Verified：`riscv32imac-esp-espidf` 编译通过（App 占分区 58.80%）。
  - Hardware Verified（ESP32-C6 Board3 + C6 Zigbee 节点 + S3 BLE 控制器 + Debian 暂存云）：TF 卡 4 GB 挂载、冷启动加载 2 条规则、光照自动调光、断网 6 条事件冷重启补传并压缩归零、LAN 与 Cloud 双向 Zigbee `set_power`（`0x0006`）回读确认、BLE `set_brightness` 控制、Board3 绿灯与 SoC 温度上板均实机通过。
  - 补充实机验证与优化：Board3 SW1 物理按键三态及外电 5V 拔电显示紧急告警并关机已实机通过；为降低翻页体感延迟，将双击判定窗口从 400 ms 收紧至 250 ms、按键轮询 20 ms、OLED 刷新周期 50 ms（差分跳过空闲写屏）。待完成项：切回正式云端 `39.107.159.76:8883` TLS 终验。（注：实物蜂鸣器位于 ESP32-S3 `GPIO21`，C6 节点已恢复为纯传感器固件。）

### 2026-12-28 用户友好型 OLED UI 重做

- **屏幕状态**：`HOME`（仅大号日期 + 时间：`HH:MM` 4×、`YYYY-MM-DD` 2×，UTC+8，未对时显示 `--:--`/`----------`）+ 三个信息页 `OVERVIEW` / `NETWORK` / `STORAGE`；短按 SW1 按 `HOME → 1 → 2 → 3 → HOME` 循环。
- **配网页**：全屏二维码收到短按时横向切换到配网码文本页（`PAIRING CODE` + 21 列换行的 `tg://prov?...` 原文，保留大小写）；再次短按退出到 `OVERVIEW`；长按仍开关二维码覆盖层；掉电告警页仍最高优先级。
- **自动回 HOME 与提示**：信息页 30 秒无按键事件（`bus::activity_seq` 记录每次 SW1 事件）自动回 HOME；不再在屏幕上显示按键操作手册；双击 ZB 配网的 4 秒顶部提示保留。
- **动画**：所有页面切换均使用从右到左的横向缓动滑动（260 ms，ease-in-out）；HOME ↔ 信息页时，大号时间缓动到 topbar 右侧并缩小（返回时反向放大回居中），topbar 四个状态图标从屏幕顶部缓动落下（返回时向上收起）；仅刷新帧缓冲差异页。
- **渲染实现**：新增 `src/ui/render.rs` 纯像素帧缓冲 + 5×7 字体（含小写）+ 4 个 9/11×7 状态图标（在线/离线斜线区分）+ 行/像素合成；`src/ui/mod.rs` 只负责状态机、动画时钟和 page diff 刷屏；不自绘中文，不依赖 C 字体。OLED I²C 提升到 400 kHz（`tg_display_init_with_config`）。
- **验证**：Host Tested `tests/zigbee-host` 70/70 通过（HOME 布局/大号像素统计、日期时间换算、HOME↔页时间/图标/滑动过渡端点、页间滑动 topbar 固定、配网码/二维码/告警/横幅帧）；`cargo build --target riscv32imac-esp-espidf` 通过；实机烧录 COM6 启动日志 `SSD1306 init: SDA=4 SCL=5 clock=400000`、地址 0x3C ACK、显示初始化成功，MQTT/Wi-Fi/SD 正常。动画目视与按键三态手感待人工确认。

### 2026-12-28 规则脚本 `tgscript-v1` 编译为 `.tgc`、条件表达式 VM 与 MQTT 远程下发

- **背景**：M4 本地规则原为 `rules.toml` 子集，仅支持单属性阈值比较，且只有局域网 `PUT /api/v1/rules` 入口，无法从云端下发组合条件规则。
- **编译分工**：`.tgs` 源码只存在于服务端；`TinyGate-Server/backend/rules`（Go）实现词法/语法/类型检查、trigger/rearm 字节码编译和 `.tgc` 容器编码，同时提供 `cmd/rulec` CLI 与 HTTP 下发接口。网关不再包含脚本解析器，只校验并执行 `.tgc`。
- **DSL**：`tgscript-v1` 每行一个子句的声明式脚本；`when` 支持 `and` / `or` / `not` / 括号、数值与布尔比较、`*` 通配设备；`then` 仍只允许白名单动作 `set_power` / `set_brightness`；`hysteresis` 仅用于单个数值比较，`cooldown` 默认 30s。语法、`.tgc` 格式与限制见 `docs/rules-script.md`。
- **VM**：`gateway/rules/vm.rs` 作为 `rules` 子模块，无状态栈式字节码 VM（`LoadConst`/`LoadProp`/`Compare`/`Not`/`And`/`Or`），无跳转/循环/变量/动态分配；单表达式 ≤64 指令、栈深 ≤8；缺失属性/类型错误/非有限值按三值逻辑判 false。`engine.rs` 复用属性缓存、在线门控、冷却与目标去重，按依赖属性事件评估。
- **存储与接口**：SD 卡仍复用 `rules.tmp → sync → 回读校验 → rules.bak` 原子替换，文件为 `/sdcard/rules.tgc`；网关启动只加载 `.tgc` 并校验魔数/版本/CRC/边界。`GET /api/v1/rules` 返回 `format: "tgc-v1"`、`rules_tgc_base64`、`tgc_size` 与规则状态；`PUT /api/v1/rules` 只接收 `.tgc` 二进制。
- **远程下发**：MQTT 主题 `tinygate/v1/gateways/{id}/rules` 只接收 `format: "tgc-v1"`（base64 `.tgc`，远程解码后 ≤4 KiB）与 `rules_result` 回执；服务端 API `POST /api/v1/gateways/{id}/rules` 负责编译并发布；全量替换、相同 `.tgc` 字节幂等跳过写卡、要求 SD 卡落盘成功才回 `applied`，失败保留旧规则并回 `rejected` 错误码。
- **验证**：Go `go test ./...` 通过（DSL 解析/类型错误/编译/`.tgc` 编解码/损坏拒绝，且 Go 编码结果与 Rust fixture 字节一致）；网关 Host Tested `tests/zigbee-host` 66/66 通过（跨语言 fixture 解码、VM 三值逻辑、组合条件引擎、文件轮换写入、`tgc-v1` 消息校验与回执）；`cargo check --target riscv32imac-esp-espidf` 通过。待上板验证：TF 卡 `rules.tgc` 冷启动加载、云端 `/rules` 下发 → 落盘 → 热加载 → 触发动作、断网/重启后保持、错误产物回执。

### 2026-12-27 ESP32-S3 蜂鸣器（GPIO21）BLE EP2 联动支持

- **契约设计**：在既有 S3 BLE 控制器服务 `6f1a1001-...` 下新增可选特征 `6f1a1003-...`（Read / Write / WriteNoRsp / Indicate，1 字节 `0=OFF / 1=ON`），映射为同一 BLE 设备的 **端点 2 `power` 属性与 `set_power` 动作**；旧版仅含亮度特征的 S3 节点向下兼容（EP2 缺失时回 `UnsupportedAction`）。
- **网关改动（Rust 单侧，零 C 修改）**：扩展 `ble_scan.rs`、`command/model.rs`、`journal/format.rs`（v3 `BLE_DEVICE && !BRIGHTNESS && endpoint==2` 零格式升级兼容）、`ble_command.rs`（`WritePower` + `on_power_indicated`）、`provisioning_service.rs`（自动发现/订阅/初读 `6f1a1003`）、`management.rs`、`uplink/translate.rs` 与 `rules/parser.rs`（支持 TF 卡本地规则跨协议控制 `ble_*` 端点 2 蜂鸣器）。
- **验证**：`tests/zigbee-host` 63/63 全通过；`TinyGate`（C6）与 `TinyGate-DemoClient/s3-controller`（S3）固件均编译通过，已实机烧录 ESP32-S3（`COM6`）与 C6 网关（`/dev/ttyACM0`，直连正式云端 `39.107.159.76:8883` TLS），通过正式云端 API 完成 EP1 LED 60% 调光与 EP2 `GPIO21` 蜂鸣器 `ON -> OFF` 双向回执验证（全部 `succeeded`）。
