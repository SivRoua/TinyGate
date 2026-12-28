# 本地规则脚本 `tgscript-v1` 与编译产物 `.tgc`

更新：2026-12-28

规则由**云端服务端编译**：`TinyGate-Server/backend/rules` 将 `.tgs` 脚本文本编译并打包为
二进制 `.tgc`（tg compiled file，即 `.tgs` 的编译产物）。网关只接收、校验并执行 `.tgc`，不再解析 `.tgs`：

```text
.tgs 源码 ──(TinyGate-Server 编译器)──> .tgc 二进制 ──(MQTT /rules, tgc-v1)──> 网关 /sdcard/rules.tgc
                                                                         └──> gateway/rules/vm.rs 执行
```

## 脚本语法

每个子句占一行，`#` 后为注释：

```text
version 1

rule dark_auto_light {
  when illuminance(zb_c8da29fffe0b5a64:1) < 500
  then set_brightness(ble_3cdc75723ee6:1, 80)
  hysteresis 80
  cooldown 10s
}

rule bright_auto_off {
  when illuminance(zb_c8da29fffe0b5a64:1) > 1200
  then set_brightness(ble_3cdc75723ee6:1, 0)
  hysteresis 100
  cooldown 10s
}
```

### 规则块

```text
rule <id> {
  when <boolean-expression>
  then <action>(<device>[:<endpoint>], <value>)
  [hysteresis <number>]
  [cooldown <seconds>[s]]
  [enabled true|false]
}
```

- `<id>`：1～48 位 ASCII 字母/数字/`_`/`-`，同一脚本内唯一。
- 最多 16 条规则，脚本 UTF-8 字节数最多 7 KiB。
- `version` 可省略，默认且仅支持 `1`。

### `when` 表达式

- 属性读取：`temperature(dev:ep)`、`humidity(dev:ep)`、`illuminance(dev:ep)`、`power(dev:ep)`、`brightness(dev:ep)`
  - 设备：`zb_<16hex>`、`ble_<12hex>`；触发表达式中可用 `*` 通配任意设备；`ep` 省略默认 `1`
  - `power` 为布尔属性，其余为数值属性
- 字面量：数字（可带负号/小数）、`true`、`false`
- 比较：`==` `!=` `<` `<=` `>` `>=`
  - 数值属性与数值比较；布尔属性/布尔值仅支持 `==`、`!=`
- 逻辑：`not`、`and`、`or`、括号；优先级 `比较 > not > and > or`
- 表达式必须在编译期类型检查通过，且至少读取一个属性

### `then` 动作

- `set_power(<device>:<endpoint>, true|false)`
  - BLE 设备必须 `endpoint = 2`（EP2 蜂鸣器）；Zigbee 设备 `endpoint` 1～240
- `set_brightness(ble_<12hex>:1, <0..100 整数>)`

动作与设备协议不匹配、数值越界会在编译阶段拒绝。

### 迟滞与冷却

- `hysteresis`：仅支持“单个数值属性的 `<` / `<=` / `>` / `>=` 比较”。
  - 例如 `illuminance(...) < 500` + `hysteresis 80` 的重新布防条件是 `>= 580`
  - 组合表达式不支持 `hysteresis`，重新布防条件为整个表达式变为 false
- `cooldown`：默认 30 秒，格式 `30s` 或 `30`

## `.tgc` 二进制格式（format version 1）

所有整数小端序；字符串为 UTF-8；末尾 4 字节为前面所有字节的 IEEE CRC32。

```text
magic            4 bytes  "TGC1"
format_version   u8       1
rules_version    u32      1
rule_count       u8       <= 16
repeat rule_count:
  id_len         u8
  id             UTF-8
  flags          u8       bit0 = enabled
  expr_len       u16
  expression     UTF-8    原 when 子句文本（状态展示）
  cooldown_s     u32
  action_kind    u8       1=set_power, 2=set_brightness
  action_device  device   tag(1=zigbee,2=ble)+字节
  action_endpoint u8
  action_value   u8       power 0/1, brightness 0..100
  trigger        program
  rearm          program

program:
  code_len       u8       1..=64
  const_len      u8       <= 32
  prop_len       u8       <= 16
  consts:  kind(0=bool,1=f32) + (1 byte | 4 bytes)
  props:   device + endpoint u8 + property_id u8
           property_id: 0 temperature,1 humidity,2 illuminance,3 power,4 brightness
  code:    每条指令 2 字节 (opcode, operand)
           opcode: 1 LoadConst, 2 LoadProp, 3 Compare, 4 Not, 5 And, 6 Or
           Compare operand: 0 Eq,1 Ne,2 Lt,3 Le,4 Gt,5 Ge
```

- 本地 TF 卡文件 `/sdcard/rules.tgc` 上限 7 KiB；远程 MQTT `tgc-v1` 解码后上限 4 KiB。
- 网关 `gateway/rules/tgc.rs` 解码时校验魔数、版本、CRC、长度、索引、动作与设备 ID；
  任何不合法都拒绝整份规则并保留旧规则。

## 服务端编译器

位置：`TinyGate-Server/backend/rules`（Go），与网关 Rust 编解码器有字节一致 fixture 测试。

```bash
cd TinyGate-Server/backend
go run ./cmd/rulec ../../rules.tgs ../../rules.tgc   # 生成 .tgc
go run ./cmd/rulec -b64 ../../rules.tgs ../../rules.tgc  # 同时打印 base64（MQTT content）
```

HTTP API（均需 Bearer Token）：

- `POST /api/v1/rules/compile`：`{"source":"<tgs>"}` → 返回 `tgc_base64`、`tgc_size`、规则摘要
- `POST /api/v1/gateways/{gateway_id}/rules`：编译后发布 MQTT `/rules`（`format: "tgc-v1"`）
- `GET /api/v1/gateways/{gateway_id}/rules`：返回最近一次 `/rules_result` 回执

## 网关侧
- 启动时只读取 `/sdcard/rules.tgc`，通过 `rules::tgc::decode_ruleset` 校验后交给 `RuleEngine`。
- `gateway/rules/vm.rs` 是无状态栈式 VM：`LoadConst`、`LoadProp`、`Compare`、`Not`、`And`、`Or`；
  无跳转/循环/变量/动态分配，单表达式 ≤64 指令、栈深 ≤8；缺失属性/类型错误/非有限值按三值逻辑判 false。
- `GET /api/v1/rules` 返回 `format: "tgc-v1"`、`rules_tgc_base64`、`tgc_size` 与规则状态；
  `PUT /api/v1/rules` 只接收 `.tgc` 二进制（`Content-Length` 或 chunked）。
- MQTT `/rules` 只接收 `format: "tgc-v1"` 的 base64 `.tgc`，`/rules_result` 回 `applied`/`rejected`；
  要求 SD 卡落盘成功才 `applied`，失败保留旧规则；相同字节幂等跳过写卡。
