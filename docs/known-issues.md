# Known Issues

更新：2026-12-01

范围：`main`（7a7958b）+ `audit/agents-compliance`。本清单只记录**尚未解决**的问题；已修正项见文末。

责任边界按 `docs/architecture.md`：C 组件问题由 C 侧处理，Rust 主线问题由 Rust 侧处理。不要为了让本清单变短而跨边界改对方的文件。

## C / `components/tg_zigbee`（owner：C 组件侧）

### P0 `s_routes` 与 `s_bind_requests` 的跨上下文竞态

- 位置：`tg_zigbee.c` 的 `remember_route()`、`identity_at()`、`tg_zigbee_bind()`、`bind_result()`。
- 现状：`s_routes` / `s_bind_requests` 同时被 SDK 回调和 app 任务读写，没有临界区。8 字节 IEEE 的 `memcpy` 不是原子操作，可能读到撕裂的路由；`bind_result()` 也可能读到正在初始化的 slot。
- 影响：地址切换或 bind 高峰时可能误判身份、绑错设备、丢回调。
- 建议：给两张表分别加 `portMUX` 临界区，回调侧不要获取 SDK 锁；所有读写都在同一临界区内完成。
- 验证：C 主机测试覆盖“回调与 bind 并发”；或上板做地址切换 + bind 压测。

### P1 换短地址后 `identity_result()` 被旧路由 proof 卡 10 秒

- 位置：`identity_at()` 的 route proof 过滤 + `identity_result()` 的 `previous == ESP_ERR_INVALID_RESPONSE` 分支。
- 现状：ZDO 已返回合法新地址，但只要 `s_routes` 里同一 IEEE 的旧地址仍在 `ROUTE_PROOF_MS` 内，`identity_at()` 就返回 `INVALID_RESPONSE`，合法响应被丢弃，`remember_route()` 也不会更新。
- 影响：设备换短地址后最多 10 秒无法恢复命令路由。
- 建议：对刚收到的、目标地址匹配的 ZDO 响应，清理同 IEEE 的旧 proof 并 `remember_route()`；不要把旧 proof 放在新响应之上。
- 验证：模拟“旧地址 proof + 新地址 ZDO 响应”，确认一次成功。

### P1 `tg_zigbee_bind()` 未校验目标身份

- 位置：`tg_zigbee_bind()`；对比 `tg_zigbee_send_onoff()` 已做 `identity_at()` 校验。
- 现状：地址被复用或路由表滞后时，可能向错误设备提交 bind。
- 建议：bind 前复用 `identity_at(address, resolved)`，与传入 IEEE 不一致时返回 `ESP_ERR_INVALID_RESPONSE`。
- 验证：地址切换后 bind 错误设备，确认拒绝且不提交。

### P1 回调中调用 SDK 地址查询的前置条件未确认

- 位置：`identity_result()` 内调用 `ezb_address_short_by_extended()`；`lookup_ieee()` → `identity_at()` 也会从 ZCL 回调路径调用 SDK 地址 API。
- 风险：如果这些 API 不是回调上下文安全，可能重入或死锁。现有注释只说明“回调不获取 SDK 锁”，没有证明地址查询可安全调用。
- 建议：C 侧确认 SDK 文档/实现；若不确定，把地址解析移到服务任务，回调只入队原始地址。
- 验证：回调路径压力测试 + 上板长时间运行。

### P2 `descriptor_result()` / `endpoints_result()` 丢失 ZDO 状态

- 现状：非零 `result->rsp->status` 被压成 `ESP_FAIL`，上层只能看到“失败”。
- 建议：保留原始 ZDO status（或单独字段），便于日志和失败分类。

### P2 扩展地址事件在短地址未解析时被 Rust 丢弃

- 位置：`from_header()` 的 `EZB_ADDR_MODE_EXT` 分支；短地址保持 `0xffff`，Rust `observe()` 因 `is_peer()` 直接返回 `None`。
- 影响：只带扩展地址的 ZCL 事件可能丢失。
- 建议：C 侧尽量解析短地址；无法解析时明确标记，Rust 侧再决定是否按 IEEE 暂存。

### P2 TX_CONFIRM 的 cluster 需要上板确认

- 现状：`tg_zigbee_send_onoff()` 使用 typed OnOff 命令，未显式设置 cluster；Rust `Pending` 用 `target.cluster` 匹配 TX_CONFIRM。
- 风险：若 SDK 的 `ezb_af_user_cnf_t.cluster_id` 不是 `0x0006`，Rust 会忽略确认，命令只能超时。
- 建议：上板抓一次 TX_CONFIRM，确认 `cluster_id`、`dst_ep`、`tsn` 与请求一致；必要时在 C 侧记录或断言。

## Rust 主线（owner：Rust 侧）

### P2 命令终态落盘失败后的阻塞

- 位置：`gateway/zigbee/service.rs` 的 `RESULT_RETRY_LIMIT`。
- 现状：终态重试 30 次后停止；`completion` 仍保留，命令流水线保持阻塞，不会误报成功。
- 建议：上板观察 NVS 故障恢复策略；若需要降级，明确“结果只在内存、重启丢失”的产品语义后再改。

### P2 宿主测试不覆盖真实 C 协议栈

- 位置：`tests/zigbee-host`。
- 现状：fake `Radio` + 内存 `Store`，覆盖策略层；C 的路由/bind/队列行为不在其中。
- 建议：C 侧补 `components/tg_zigbee/test` 或主机 C 测试；上板验收按 `docs/zigbee-bringup.md` 执行。

## 已修正（不在本清单）

- `build.rs` 不再把增量 C 构建失败降级为 warning。
- `Display` 收窄为 crate 私有，UI 是唯一构造者。
- 生产路径的 `unwrap()` 已清理；UI 私有区 `expect` 注明不变量。
- 入网窗口、端点表、终态落盘重试已加上限。
- `AGENTS.md` / PR 模板的图标路径已同步到 `src/ui/mod.rs`。
- peer/pending 的粒度测试已恢复。

## 验证状态

- Build Verified：`cargo build` 通过。
- Host Tested：`tests/zigbee-host` 13 个测试通过。
- Static：`cargo clippy --all-targets` 无警告；两个 crate 的 `cargo fmt --check` 通过。
- Hardware Verified：未执行；以上 C 行为均需上板确认。
