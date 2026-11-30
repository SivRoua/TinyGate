# GPIO9 按键驱动 (tg_button)

本文档定义 TinyGate Rev A 载板按键驱动规范、FreeRTOS 事件驱动化设计、双击状态机与 C 驱动开发实现指南，供 C 侧驱动开发、Rust 门面联调与后续维护参考。

---

## 1. 硬件接线与电气逻辑（基于 Rev A 载板）

TinyGate Rev A 载板引出一颗物理轻触按键（丝印 `BOOT/USER`），用于网关的本地人机交互：

| 信号名称 | ESP32-C6 引脚 | 模式 | 逻辑电平与工作说明 |
| :--- | :--- | :--- | :--- |
| **USER_KEY** | **GPIO9** | GPIO 输入 (内部上拉) | 常开按键一端接 GPIO9，另一端接 GND。<br>• 松开时为 **高电平 (1)**<br>• 按下时为 **低电平 (0)**（低电平有效） |

> **注意 (Strapping 引脚)**：  
> GPIO9 也是 ESP32-C6 的 `BOOT` 引脚。芯片上电、复位及烧录结束自启时必须松开按键，避免误入下载模式。驱动在开机初始化时若检测到引脚处于按下状态，将强制抑制虚假事件，直到检测到稳定释放后才激活事件输出。

---

## 2. 兼容性与责任边界核心原则

### 2.1 运行时安全性（防 Rust 门面 Crash）
在 `src/drivers/board/button.rs` 中，现有的 Rust 门面事件解析如下：
```rust
let kind = match u32::from(raw.kind) {
    sys::TG_BUTTON_PRESS => "PRESS",
    sys::TG_BUTTON_RELEASE => "RELEASE",
    sys::TG_BUTTON_SHORT => "SHORT",
    sys::TG_BUTTON_LONG => "LONG",
    other => anyhow::bail!("Unknown button event: {other}"),
};
```
如果 C 驱动默认无条件发出 `TG_BUTTON_DOUBLE`（`raw.kind = 5`），现有的 Rust 应用即使编译通过，在运行时只要触发双击就会直接 `anyhow::bail!` 报错中断！

**兼容性铁律 1（双击 Opt-in）**：
- **默认模式（调用 `tg_button_init()` 或 `tg_button_init_with_config()`）必须完全禁用双击检测**（`double_click_ms = 0`），只产生 `PRESS`、`RELEASE`、`SHORT`、`LONG` 四种事件，确保旧版 Rust 门面运行时 100% 稳定安全。
- 只有通过扩展接口显式启用双击配置时，才开启双击状态机分支。

### 2.2 二进制 ABI 兼容性（防内存越界读取）
现有 C 头文件中 `sizeof(tg_button_config_t) == 12` 字节：
```c
typedef struct {
    int32_t gpio;
    uint32_t debounce_ms;
    uint32_t long_press_ms;
} tg_button_config_t;
```
如果直接在该结构体末尾追加字段，旧调用方（包括编译好的 Rust 绑定）传入的对象内存大小依然只有 12 字节，新驱动一旦读取第 4 个字段（偏移 12..15）就会产生越界内存读取（野值）。

**兼容性铁律 2（保留原结构体尺寸）**：
- **绝不修改 `tg_button_config_t`** 的字段和大小。
- 扩展属性通过独立的扩展结构体（`tg_button_config_v2_t`）与扩展接口（`tg_button_init_v2` / `tg_button_set_double_click`）传入。

---

## 3. C ABI 接口规范 (`include/tg_button.h`)

```c
#pragma once

#include <stdbool.h>
#include <stdint.h>
#include "esp_err.h"

#ifdef __cplusplus
extern "C" {
#endif

/* 原有事件宏（保持不变） */
#define TG_BUTTON_PRESS   1
#define TG_BUTTON_RELEASE 2
#define TG_BUTTON_SHORT   3
#define TG_BUTTON_LONG    4
/* 【可选扩展事件】仅在显式启用双击模式后才会输出 */
#define TG_BUTTON_DOUBLE  5

/* 【保持原有结构体尺寸不变 (12 字节)】绝不扩充字段 */
typedef struct {
    int32_t gpio;           /* 默认 GPIO_NUM_9 */
    uint32_t debounce_ms;   /* 滤波消抖时间，默认 30ms (范围: 10..200ms) */
    uint32_t long_press_ms; /* 长按判定阈值，默认 1000ms (范围: >=debounce_ms 且 <=60000ms) */
} tg_button_config_t;

/* 【新增扩展配置结构体】用于启用双击等新特性 */
typedef struct {
    tg_button_config_t base;  /* 基础配置 (gpio, debounce, long_press) */
    uint32_t double_click_ms; /* 双击时间窗口毫秒数 (范围: 100..1000ms，为 0 时禁用双击) */
} tg_button_config_v2_t;

typedef struct {
    uint8_t kind;             /* TG_BUTTON_* */
    uint64_t timestamp_ms;    /* 单调递增运行时间 (毫秒)，非系统时钟 */
    uint32_t held_ms;         /* 发生事件时累计的按住时长 (毫秒) */
} tg_button_event_t;

typedef struct {
    bool initialized;
    bool pressed;             /* 消抖后的瞬时逻辑电平 */
    uint32_t dropped_events;  /* 事件队列满时丢弃的事件数 */
} tg_button_status_t;

/* 原有初始化接口：严格保持原有行为，默认禁用双击 (double_click_ms = 0) */
esp_err_t tg_button_init(void);
esp_err_t tg_button_init_with_config(const tg_button_config_t *config);

/* 【新增扩展初始化接口】支持显式传入双击配置 */
esp_err_t tg_button_init_v2(const tg_button_config_v2_t *config);

/* 【新增动态控制接口】在运行时配置/启用/禁用双击检测 (传入 0 即关闭双击恢复传统模式) */
esp_err_t tg_button_set_double_click(uint32_t double_click_ms);

/* 状态读取与销毁 */
esp_err_t tg_button_get_status(tg_button_status_t *status);
esp_err_t tg_button_deinit(void);

/**
 * @brief 【保持兼容】非阻塞轮询读取按键事件
 * @return ESP_OK: 成功取出事件
 *         ESP_ERR_NOT_FOUND: 队列为空，无事件
 *         ESP_ERR_INVALID_ARG: event 为 NULL
 *         ESP_ERR_INVALID_STATE: 驱动未就绪
 */
esp_err_t tg_button_poll_event(tg_button_event_t *event);

/**
 * @brief 【新增】阻塞超时等待按键事件到达
 * @param event 输出事件副本
 * @param timeout_ms 超时时间 (毫秒)：
 *                   - 0: 等价于 tg_button_poll_event（立即返回）
 *                   - UINT32_MAX: 永久挂起阻塞，直到有按键事件产生
 *                   - 其它正数: 最多等待 timeout_ms
 * @return ESP_OK: 成功获取事件
 *         ESP_ERR_TIMEOUT: 超时时间内无事件发生
 *         ESP_ERR_NOT_FOUND: timeout_ms 为 0 且队列为空
 *         ESP_ERR_INVALID_ARG: event 为 NULL
 *         ESP_ERR_INVALID_STATE: 驱动未就绪
 */
esp_err_t tg_button_wait_event(tg_button_event_t *event, uint32_t timeout_ms);

#ifdef __cplusplus
}
#endif
```

---

## 4. 核心驱动实现指导

### 4.1 采样任务与阻塞超时实现 (`src/tg_button.c`)
- **任务架构**：FreeRTOS 独立采样任务（优先级 3，栈 2048 字节），以 `10ms` 周期轮询采样 GPIO 电平。
- **内部变量**：静态保存 `static uint32_t s_double_click_ms = 0;`。
- **阻塞等待实现**：
  ```c
  esp_err_t tg_button_wait_event(tg_button_event_t *event, uint32_t timeout_ms)
  {
      if (!event) return ESP_ERR_INVALID_ARG;
      if (!s_events) return ESP_ERR_INVALID_STATE;

      TickType_t ticks = (timeout_ms == UINT32_MAX) 
                         ? portMAX_DELAY 
                         : pdMS_TO_TICKS(timeout_ms);

      BaseType_t ret = xQueueReceive(s_events, event, ticks);
      if (ret == pdTRUE) {
          return ESP_OK;
      }
      return (timeout_ms == 0) ? ESP_ERR_NOT_FOUND : ESP_ERR_TIMEOUT;
  }

  esp_err_t tg_button_poll_event(tg_button_event_t *event)
  {
      return tg_button_wait_event(event, 0);
  }
  ```

### 4.2 双击状态机设计 (`src/button_state.c`)
状态机结构体 `tg_button_state_t` 内部增加双击相关字段：
```c
typedef struct {
    bool stable;
    bool candidate;
    bool armed;
    bool long_sent;
    uint64_t candidate_since;
    uint64_t pressed_since;
    uint32_t held_ms;
    uint32_t debounce_ms;
    uint32_t long_ms;
    /* 双击扩展字段 */
    uint32_t double_click_ms;       /* 0 表示禁用 */
    bool waiting_second_click;      /* 是否处于等待第二次按下状态 */
    uint64_t first_release_since;   /* 第一次短按释放的时间戳 */
    uint32_t first_held_ms;         /* 第一次短按的按住时长 */
} tg_button_state_t;
```

**双击流转判定准则**：
1. **当 `double_click_ms == 0` 时（默认传统模式）**：
   - 短按释放确认时，**立即返回 `TG_BTN_SHORT | TG_BTN_EDGE_RELEASE`**，绝对不延迟，完全保持旧版行为。
2. **当 `double_click_ms > 0` 时（启用双击模式）**：
   - 第一次短按释放确认时：仅发出 `TG_BTN_EDGE_RELEASE`，不发 `TG_BTN_SHORT`，进入 `waiting_second_click = true`。
   - 若在 `now - first_release_since <= double_click_ms` 内检测到第二次按下且在长按前释放，则发射 `TG_BTN_DOUBLE | TG_BTN_EDGE_RELEASE`，重置等待态。
   - 若 `now - first_release_since > double_click_ms` 仍未检测到第二次按下，则发射迟滞确认的 `TG_BTN_SHORT`，重置等待态。

---

## 5. 验证与回归规范

### 5.1 纯 C 宿主单元测试 (`tests/button_state_test.c`)
宿主测试必须覆盖新旧两种模式：
```bash
gcc -std=c11 -Wall -Wextra -Werror -Icomponents/tg_button/src tests/button_state_test.c components/tg_button/src/button_state.c -o target/button-state-test
./target/button-state-test
```
需覆盖测试用例：
1. **默认模式回归（重要）**：设置 `double_click_ms = 0`，验证原有短按不带迟滞立即输出 `SHORT`，且绝不产生 `DOUBLE`（与既有 4 个单测完全对齐）。
2. **双击命中用例**：设置 `double_click_ms = 300`，在 200ms 内连续两次短按，验证发射 `DOUBLE` 且不输出 `SHORT`。
3. **双击超时退化用例**：设置 `double_click_ms = 300`，单次短按后等待 350ms，验证迟滞输出 `SHORT`。
4. **长按排他性用例**：验证长按逻辑不受双击状态机干扰。

### 5.2 交叉编译与 Rust 运行时安全验证
在 Linux 交叉编译机（`192.168.5.11`）执行：
```bash
cargo check --target riscv32imac-esp-espidf
```
并且在默认固件启动运行时，验证无论如何点击按键，现有的 `Button::poll()` 均能平稳消费事件，绝不会触发 `Unknown button event` 的 panic 报错。

---

## 6. 提交与 PR 规范

- **分支名**：`fix/c-button-event-driven`
- **Commit 标题**：`feat(tg_button): add blocking wait event and opt-in double-click state detection`
- **说明文档**：更新 `docs/button-driver.md`。
- **PR 交付说明**：在 PR 描述中清晰注明：
  > “本 PR 提供了带超时的阻塞等待接口 `tg_button_wait_event`。为避免现有 Rust 门面在运行时出现 `Unknown button event: 5` 异常并保持结构体 ABI 大小不变，双击特性设计为 Opt-in 扩展接口 `tg_button_init_v2` / `tg_button_set_double_click`，原有 `tg_button_init` 默认保持传统模式。待 Rust 侧适配 `DOUBLE` 后即可一键开启。”
