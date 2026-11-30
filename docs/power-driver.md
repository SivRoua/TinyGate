# 超级电容掉电保持驱动 (tg_power)

本文档定义 TinyGate Rev A 载板超级电容掉电保持驱动的硬件接口、责任边界与 C 驱动开发实现规范。供 C 侧驱动开发、Rust 门面联调与后续维护参考。

---

## 1. 硬件规格与原理（基于 Rev A 载板）

演示外壳只露出载板 Type-C 作为外部供电入口（`VBUS_5V`），外部供电断开后，超级电容为系统争取短暂的数据保存窗口，用于紧急日志刷盘并卸载 TF 卡。

```text
VBUS_5V (5V) ──┬──> [ D1 肖特基 ] ──> SYS_RAW ──> [ TPS61023 升压模块 (5.2V) ] ──> SYS_5V
               ├──> [ D2 肖特基 ] ──> R_CHG (22Ω/2W) ──> VCAP (5.5V/0.47F C1)
               │                                           │
               │                                      [ D3 肖特基 ]
               │                                           │
               │                                           v
               │                                        SYS_RAW
               │
               ├──> Q1 (2N7002 NMOS 栅极) ──> GPIO14 (掉电检测输入，10kΩ 上拉到 3.3V)
               │
               └──> [ BAT54C 线或 ] <── GPIO18 (PWR_HOLD 供电保持推挽输出)
                         │
                         v
                    TPS61023 EN (带 4.7kΩ 下拉)
```

### 引脚定义与电气特性

| 信号名称 | ESP32-C6 引脚 | 模式 | 逻辑电平与工作说明 |
| :--- | :--- | :--- | :--- |
| **MAINS_DET** | **GPIO14** | GPIO 输入 (中断) | **外电检测**。外部 NMOS (2N7002) 反相：<br>• 外电正常 ($VBUS \approx 5V$)：NMOS 导通，Drain 端拉低 $\to$ **低电平 (0)**<br>• 外电丢失 ($VBUS \approx 0V$)：NMOS 截止，10k 上拉电阻生效 $\to$ **高电平 (1)** |
| **PWR_HOLD** | **GPIO18** | GPIO 推挽输出 | **升压供电保持**。硬件经 BAT54C 线或控制 TPS61023 EN：<br>• 开机初始化后必须立即拉高为 **高电平 (1)**，确保即使拔掉外电，电容放电回路仍维持升压输出。<br>• 紧急刷盘完成准备关机时，拉低为 **低电平 (0)**，切断供电。 |
| **CAP_SENSE** | **GPIO6** | ADC1_CH5 | **电容端电压采样**。采样超级电容当前端电压 $V_{CAP}$。量程配置衰减 `ADC_ATTEN_DB_12`，结合曲线校准输出真实电压值。 |

---

## 2. 代码归属与责任边界

依据主线 Commit `410cb0c` 划定的《Rust / C 责任边界》与 `.github/CODEOWNERS`：

- **C 驱动职责范围**：
  - `components/tg_power/CMakeLists.txt`
  - `components/tg_power/include/tg_power.h`
  - `components/tg_power/src/tg_power.c`
  - `docs/power-driver.md`
- **严禁修改的范围**：
  - **严禁修改 `src/**` 下的任何 Rust 代码**（Rust 门面 `src/drivers/board/power.rs` 与掉电编排 `src/gateway/power.rs` 归属队友 @kanaDE）。
  - **交付原则**：纯净 C 提交，不夹带临时 Rust 联调代码。

---

## 3. C ABI 接口规范 (`include/tg_power.h`)

必须保证与既有 Rust 门面绑定的三个 API 签名完全兼容，同时提供安全关机与保持释放辅助接口：

```c
#pragma once

#include <stdbool.h>
#include "esp_err.h"

#ifdef __cplusplus
extern "C" {
#endif

/**
 * @brief 初始化超级电容掉电保持与电源监测驱动
 * - 配置 GPIO14 掉电检测双边沿中断与初始电平读取
 * - 配置 GPIO18 为推挽输出并默认拉高 (使能 TPS61023 供电保持)
 * - 配置 ADC1_CH5 (GPIO6) 单次采样与曲线校准句柄
 *
 * @return esp_err_t ESP_OK 表示成功，其它表示初始化失败
 */
esp_err_t tg_power_init(void);

/**
 * @brief 查询外部供电是否已掉电
 * @return true: 外电已断开 (GPIO14=1)
 *         false: 外部供电正常 (GPIO14=0)
 */
bool tg_power_mains_lost(void);

/**
 * @brief 读取超级电容当前端电压 (单位: 伏特 V)
 * @return float 测量电压，若 ADC 未就绪返回负值或 0.0f
 */
float tg_power_rail_voltage(void);

/**
 * @brief 控制供电维持引脚 (GPIO18)
 * @param hold true: 维持供电 (高电平); false: 释放供电 (低电平)
 */
esp_err_t tg_power_hold(bool hold);

/**
 * @brief 紧急关闭系统电源
 * 释放 GPIO18，在拔掉外电时彻底切断超级电容对系统的升压供电
 */
void tg_power_shutdown(void);

#ifdef __cplusplus
}
#endif
```

---

## 4. 驱动实现规范 (`src/tg_power.c`)

### 4.1 CMake 依赖声明 (`CMakeLists.txt`)
驱动需要调用 GPIO、ADC Oneshot 与 FreeRTOS 基础库，`components/tg_power/CMakeLists.txt` 应声明：
```cmake
idf_component_register(
    SRCS "src/tg_power.c"
    INCLUDE_DIRS "include"
    REQUIRES esp_common driver esp_adc esp_hw_support freertos log
)
```

### 4.2 关键实现逻辑

1. **外电掉电检测 (GPIO14)**：
   - 内部维护静态原子状态：`static volatile bool s_mains_lost = false;`
   - 中断服务函数必须带有 `IRAM_ATTR` 修饰，在 ISR 中读取当前 GPIO14 电平更新状态：
     ```c
     static void IRAM_ATTR tg_power_gpio_isr_handler(void* arg) {
         int level = gpio_get_level(GPIO_NUM_14);
         s_mains_lost = (level == 1);
     }
     ```
   - 在 `tg_power_init()` 中安装 GPIO 中断服务 `gpio_install_isr_service(0)`，并捕获 `ESP_ERR_INVALID_STATE`（允许其他驱动先行安装 ISR 服务）。
   - 初始化结束前，先主动执行一次 `gpio_get_level(GPIO_NUM_14)` 确立上电初始状态。

2. **供电保持 (GPIO18)**：
   - 配置为推挽输出（`GPIO_MODE_OUTPUT`），禁用上下拉。
   - `tg_power_init()` 成功时立即执行 `gpio_set_level(GPIO_NUM_18, 1)`。
   - `tg_power_shutdown()` 执行 `gpio_set_level(GPIO_NUM_18, 0)`。

3. **ADC 电压采样 (GPIO6 / ADC1_CH5)**：
   - 使用 ESP-IDF v6.1 最新的 `esp_adc/adc_oneshot.h`：
     - Unit: `ADC_UNIT_1`
     - Channel: `ADC_CHANNEL_5`
     - Attenuation: `ADC_ATTEN_DB_12` (支持最高约 3.1V 满量程)
   - 校准方案：优先尝试 `adc_cali_create_scheme_curve_fitting()`，若芯片 eFuse 未烧录曲线则回退至原始线性换算。
   - 分压比宏定义：
     ```c
     #define TG_POWER_DIVIDER_RATIO (1.0f) // 若载板存在硬件分压需按实际比值修正
     ```
   - 转换公式：读取毫伏值 $V_{mV}$ 后，换算为伏特：$V_{rail} = \frac{V_{mV}}{1000.0f} \times TG\_POWER\_DIVIDER\_RATIO$。

---

## 5. 验证与交付流程

### 5.1 编译检查（无侵入式验证）
在 Linux 交叉编译机 (`192.168.5.11`) 执行：
```bash
cargo check --target riscv32imac-unknown-none-elf
```
确保 C 驱动改动在 ESP-IDF CMake 与 Rust `esp-idf-sys` 绑定阶段一次编译通过，无符号丢失。

### 5.2 Git 提交与 PR 规范
- **分支名**：`fix/c-power-supercap`
- **Commit 规范**：
  ```text
  feat(tg_power): implement mains loss interrupt, power hold and adc voltage sensing

  - Add GPIO14 rising/falling edge ISR to detect external power loss
  - Assert GPIO18 high on startup to maintain boost circuit power hold
  - Implement ADC1_CH5 (GPIO6) oneshot voltage sampling for supercapacitor
  - Keep C ABI compatible with Rust board power facade
  ```
- **PR 交付**：提交 PR 合入 `main`，并在 PR 中说明 C 侧已就绪，提醒 Rust 侧 @kanaDE 可以在上层编写掉电刷盘业务逻辑。
