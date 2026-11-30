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

## 2. 代码归属与责任边界

依据《Rust / C 责任边界》与 `.github/CODEOWNERS`：

- **C 驱动职责范围**：
  - `components/tg_button/include/tg_button.h`
  - `components/tg_button/src/tg_button.c`
  - `components/tg_button/src/button_state.h`
  - `components/tg_button/src/button_state.c`
  - `tests/button_state_test.c`
  - `docs/button-driver.md`
- **严禁修改的范围**：
  - **严禁修改 `src/**` 下的任何 Rust 代码**（Rust 门面 `src/drivers/board/button.rs` 归属队友 @kanaD3-Chan）。
  - **交付原则**：保持纯净交付，原有 ABI 100% 向前兼容，确保已有 Rust 门面能无缝编译。

---

## 3. C ABI 接口规范 (`include/tg_button.h`)

在保持既有 API 和事件宏数值不变的基础上，扩充阻塞超时等待与双击事件：

```c
#pragma once

#include <stdbool.h>
#include <stdint.h>
#include "esp_err.h"

#ifdef __cplusplus
extern "C" {
#endif

/* 保持原有事件宏定义不变，新增双击枚举 */
#define TG_BUTTON_PRESS   1
#define TG_BUTTON_RELEASE 2
#define TG_BUTTON_SHORT   3
#define TG_BUTTON_LONG    4
#define TG_BUTTON_DOUBLE  5 /* 【新增】双击确认事件 */

typedef struct {
    int32_t gpio;             /* 默认 GPIO_NUM_9 */
    uint32_t debounce_ms;     /* 滤波消抖时间，默认 30ms (范围: 10..200ms) */
    uint32_t long_press_ms;   /* 长按判定阈值，默认 1000ms (范围: >=debounce_ms 且 <=60000ms) */
    uint32_t double_click_ms; /* 【新增】双击判定窗口，默认 300ms (为 0 表示禁用双击检测) */
} tg_button_config_t;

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

/* 初始化与反初始化 */
esp_err_t tg_button_init(void);
esp_err_t tg_button_init_with_config(const tg_button_config_t *config);
esp_err_t tg_button_get_status(tg_button_status_t *status);
esp_err_t tg_button_deinit(void);

/**
 * @brief 【保持兼容】非阻塞轮询读取按键事件
 * @param event 输出事件副本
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

## 4. 核心驱动实现关键指导

### 4.1 采样任务与事件队列 (`src/tg_button.c`)
- **任务架构**：FreeRTOS 独立采样任务（优先级 3，栈 2048 字节），以 `10ms` 周期轮询采样 GPIO 电平。
- **事件缓冲**：使用长度为 16 的 FreeRTOS 队列 `xQueueCreate(16, sizeof(tg_button_event_t))`。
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
状态机与硬件解耦（无 FreeRTOS / ESP-IDF 依赖），纯入参 `(state, pressed, now)` 运算：
- **状态流转**：
  1. `TG_BTN_EDGE_PRESS`：电平经过消抖确认变低，`held_ms = 0`。
  2. `TG_BTN_LONG`：持续按住时长达到 `long_press_ms` 时触发一次长按。释放时只发射 `TG_BTN_EDGE_RELEASE`，不产生短按。
  3. `TG_BTN_SHORT` 与 `TG_BTN_DOUBLE`（迟滞判定）：
     - 当按住时长未达长按阈值即松开（短按释放）：
       - 若 `double_click_ms == 0`（禁用双击）：立即产生 `TG_BTN_SHORT`。
       - 若 `double_click_ms > 0`：进入暂存态（`waiting_second = true`），记录第一次释放时间戳；
       - 若在 `double_click_ms` 窗口内检测到第二次有效按压并释放，则产生 `TG_BTN_DOUBLE`；
       - 若超过 `double_click_ms` 仍未检测到第二次按压，则延迟输出迟滞的 `TG_BTN_SHORT`。

---

## 5. 验证与交付规范

### 5.1 纯 C 宿主单元测试 (`tests/button_state_test.c`)
宿主测试直接使用标准 C 编译器运行，无需硬件烧录：
```bash
gcc -std=c11 -Wall -Wextra -Werror -Icomponents/tg_button/src tests/button_state_test.c components/tg_button/src/button_state.c -o target/button-state-test
./target/button-state-test
```
需覆盖测试用例：
1. `short_with_bounce`：消抖后短按与释放测试
2. `one_long_no_short`：长按触发后排他性测试
3. `double_click_detection`：双击时间窗内连续触发 `DOUBLE` 测试
4. `double_click_timeout_to_short`：双击超时退化为单次 `SHORT` 测试
5. `boot_held_suppression`：启动按住防抖抑制测试

### 5.2 交叉编译回归
在 Linux 交叉编译机（`192.168.5.11`）执行：
```bash
cargo check --target riscv32imac-esp-espidf
```
确保 Rust 上层门面（`src/drivers/board/button.rs`）在未适配新 API 前完全编译通过。

### 5.3 提交与 PR 规范
- **分支名**：`fix/c-button-event-driven`
- **Commit 标题**：`feat(tg_button): add blocking wait event and double-click state detection`
- **交付说明**：在 PR 描述中 `@kanaD3-Chan`，提示其在 Rust 上层可选调用带超时的按键等待。
