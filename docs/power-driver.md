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
| **CAP_SENSE** | **GPIO6** | ADC1_CH6 | **可选电容端电压采样**。经载板分压后接入 GPIO6，使用 `ADC_ATTEN_DB_12` 和 ADC 曲线校准。 |

GPIO6 对应 ADC1_CH6，GPIO5 对应 ADC1_CH5。ESP32-C6 在 12 dB 衰减下的校准有效测量范围为 0–3.3 V。VCAP 电容额定 5.5 V，接入 GPIO6 前必须完成板级分压验证，确保整个工作范围和容差下都在允许电压内。ADC 衰减不会保护引脚免受过压。默认固件保留 GPIO6，供电检测和保持输出可以独立使用。 [Espressif ESP32-C6 数据手册](https://documentation.espressif.com/esp32-c6_datasheet_en.pdf)

---

## 2. 代码归属与责任边界

依据主线 Commit `410cb0c` 划定的《Rust / C 责任边界》与 `.github/CODEOWNERS`：

- **C 驱动职责范围**：
  - `components/tg_power/CMakeLists.txt`
  - `components/tg_power/include/tg_power.h`
  - `components/tg_power/src/tg_power.c`
  - `docs/power-driver.md`
  - `components/tg_power/test/` 下的 C 驱动宿主测试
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
 * - 分压比已配置时，初始化 ADC1_CH6 (GPIO6) 单次采样与曲线校准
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
 * @return float 测量电压，未启用、采样失败或输入饱和时返回负值
 */
float tg_power_rail_voltage(void);

/**
 * @brief 控制供电维持引脚 (GPIO18)
 * @param hold true: 维持供电 (高电平); false: 释放供电 (低电平)
 */
esp_err_t tg_power_hold(bool hold);

/**
 * @brief 紧急关闭系统电源
 * 释放 GPIO18。外电存在时，硬件线或回路仍可维持升压供电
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
    REQUIRES esp_common esp_driver_gpio esp_adc esp_hw_support freertos log
    PRIV_REQUIRES esp_hal_gpio
)
```

### 4.2 关键实现逻辑

1. **外电掉电检测 (GPIO14)**
   复用共享 GPIO ISR 服务，允许其他组件先安装。驱动先注册 GPIO14 的处理函数，再启用双边沿。初始采样和 ISR 更新使用同一临界区。ISR 位于 IRAM，通过 GPIO HAL 内联读取电平，在其他组件以 IRAM 模式安装中断服务时也可运行。

2. **供电保持 (GPIO18)**
   初始化先把 GPIO18 的输出锁存值设为高，再配置为无上下拉的推挽输出。之后即使检测或 ADC 初始化失败，保持输出仍为高，调用方可重试。重复初始化不会重新拉高已主动释放的保持引脚。关机调用释放 GPIO18，业务刷盘和卸载由 Rust 侧完成。

3. **ADC 电压采样 (GPIO6 / ADC1_CH6)**
   板上分压已核实时，用构建变量 `TG_POWER_DIVIDER_RATIO` 指定 `VCAP / GPIO6` 的实测比例。空值关闭采样。CMake 仅接受能把 5.5 V 降到 3.3 V 以下的数字比值，实际硬件仍需留出电阻容差裕量。启用后使用 12 位 ADC1 单次采样和 12 dB 衰减。优先使用 eFuse 曲线。只有 SDK 返回曲线校准不可用时才退回按 3.3 V 满量程计算的近似线性值。结果以毫伏换算为伏特并乘以分压比。

---

## 5. 验证与交付流程

### 5.1 编译检查（无侵入式验证）
在 Linux 交叉编译机 (`192.168.5.11`) 通过仓库的 ESP-IDF 目标验证 CMake、Rust 绑定与完整固件链接。

```bash
sh components/tg_power/test/run-host-tests.sh
cargo clean -p esp-idf-sys
cargo build --locked --target riscv32imac-esp-espidf
```

改变分压配置前，重新生成 ESP-IDF 的 CMake 缓存。以下命令以 2:1 分压为编译示例，上板时使用载板实际验证的比值。

```bash
cargo clean -p esp-idf-sys
TG_POWER_DIVIDER_RATIO=2.0 cargo build --locked --target riscv32imac-esp-espidf
```

宿主测试模拟 GPIO14 双边沿、GPIO18 保持、初始化重试、ADC 校准与线性回退。设备验收需测量 GPIO6 输入与换算值，并记录断开、恢复外电和释放保持三个阶段的电平。

### 5.2 Git 提交与 PR 规范
- **分支名**：`fix/c-power-supercap`
- **Commit 规范**：
  ```text
  feat(tg_power): implement mains loss interrupt, power hold and adc voltage sensing

  - Add GPIO14 rising/falling edge ISR to detect external power loss
  - Assert GPIO18 high on startup to maintain boost circuit power hold
  - Implement ADC1_CH6 (GPIO6) oneshot voltage sampling for supercapacitor
  - Keep C ABI compatible with Rust board power facade
  ```
- **PR 交付**：提交 PR 合入 `main`，并在 PR 中说明 C 侧已就绪，提醒 Rust 侧 @kanaDE 可以在上层编写掉电刷盘业务逻辑。
