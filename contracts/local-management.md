# 局域网发现与管理 v0

已配网（Wi-Fi 拿到 IP）的网关在局域网上通过 mDNS 广播管理服务，App 在同一个 Wi-Fi 下自动发现并直连。

## mDNS / DNS-SD

| 项目 | 值 |
| --- | --- |
| 服务类型 | `_tinygate._tcp.local` |
| 实例名 | `TinyGate-<MAC 后四字节>`，例如 `TinyGate-fe0b` |
| 主机名 | `tinygate-<MAC 后四字节>.local`，例如 `tinygate-fe0b.local` |
| 端口 | `8080`（HTTP） |
| TXT 记录 | `gw=<gateway_id>`、`proto=1`、`path=/api/v1`、`fw=<firmware>` |

- 仅在 Wi-Fi STA 拿到 IPv4 后启动广播与 HTTP 监听（见 `src/gateway/local_service.rs`）。
- 网关响应 PTR / SRV / TXT / A 查询，每 30 秒发送一次无请求公告；实现位于 `src/gateway/mdns.rs`。
- App 使用系统 NSD（Android NsdManager / iOS Bonjour）发现服务，再从 SRV/A 记录得到 `IP:8080`；Android 需 `INTERNET`、`ACCESS_NETWORK_STATE`、`CHANGE_WIFI_MULTICAST_STATE`。

## HTTP API

基址：`http://<ip>:8080/api/v1`。所有响应为 UTF-8 JSON，`Content-Type: application/json; charset=utf-8`。

### `GET /api/v1/info`

```json
{
  "schema_version": 1,
  "gateway_id": "tinygate-dev",
  "hostname": "tinygate-fe0b",
  "instance_name": "TinyGate-fe0b",
  "firmware": "0.1.0",
  "boot_id": "boot_57",
  "boot_counter": 57,
  "wifi_connected": true,
  "ip": "192.168.5.227",
  "port": 8080,
  "zigbee_ready": true,
  "device_count": 1
}
```

### `GET /api/v1/devices`

设备列表按 `device_id` 排序，属性完全由发现到的标准簇动态生成：

```json
{
  "schema_version": 1,
  "gateway_id": "tinygate-dev",
  "devices": [
    {
      "device_id": "zb_c8da29fffe0b5a64",
      "online": true,
      "endpoints": {
        "1": {
          "properties": {
            "temperature": {
              "value": 22.05,
              "unit": "degC",
              "label": "TEMP",
              "display_unit": " C"
            }
          }
        }
      }
    }
  ]
}
```

- `online` 来自设备入网/活动与离线事件；属性值来自各服务的动态属性观测。
- 网关直连的 BLE 控制器也会出现在列表中，`device_id` 形如 `ble_<BLE MAC>`，例如端点 `1` 的 `brightness`（0–100，单位 `%`）；`/commands` 支持 Zigbee `set_power` 与 BLE 控制器 `set_brightness`。
- `value` 可以是 boolean / number / string，单位与显示标签随属性变化，客户端不写死属性名。

### `POST /api/v1/commands`

局域网本地控制入口，复用网关命令 journal（`command::submit_local`）。请求为扁平 JSON：

请求：

```json
{
  "device_id": "zb_c8da29fffe0b5a64",
  "endpoint": 1,
  "action": "set_power",
  "power": true,
  "timeout_ms": 5000
}
```

BLE 控制器请求示例：

```json
{"device_id":"ble_3cdc75723ee6","endpoint":1,"action":"set_brightness","brightness":50,"timeout_ms":5000}
```

- Zigbee 使用 `set_power` 与 boolean `power`，endpoint 为 1–240；BLE 使用 `set_brightness` 与整数 `brightness`（0–100），endpoint 必须为 1。`timeout_ms` 100–30000，默认 5000。动作与设备协议不匹配返回 422 `UNSUPPORTED_ACTION`；参数、JSON、端点或超时无效返回 400 `INVALID_ARGUMENT`。
- 成功返回 `202 Accepted`：`{"command_id":"lan-...","status":"accepted"}`；实际执行结果通过 MQTT command_results 和设备属性后续上报体现。
- 错误统一为 `{"error":{"code":"...","message":"..."}}`：400 `INVALID_ARGUMENT`、422 `UNSUPPORTED_ACTION`、409 `IDEMPOTENCY_CONFLICT`、503 `UNAVAILABLE`。

## 安全边界

- HTTP 接口仅监听本地局域网，**当前无鉴权、无 TLS**，只用于同网段可信环境下的设备查看与调试控制；不要把 8080 端口映射到公网。
- 管理服务不读取或暴露 Wi-Fi 密码；配网凭据仍只通过 BLE 写入。

## 实现状态

| 能力 | 状态 | 位置 |
| --- | --- | --- |
| mDNS 广播/应答（PTR/SRV/TXT/A） | Hardware Verified（PC mDNS 查询与 Android NsdManager 发现均通过） | `src/gateway/mdns.rs` |
| 本地管理 HTTP API 与 Zigbee `set_power` | Hardware Verified（`info`/`devices`/`commands` 在 COM6 + 局域网实测） | `src/gateway/local_service.rs`、`src/gateway/management.rs` |
| BLE `set_brightness` 命令入口 | Implemented；Host Tested；Hardware Verified 待上板 | `src/gateway/management.rs`、`src/gateway/local_service.rs` |
| App 局域网发现 | Hardware Verified（Android 7.1.1 实机发现 `TinyGate-fe0b` 并显示 IP/固件） | `TinyGate-App` 的 `LanDiscoveryService` |
| App 管理页 | Hardware Verified（显示网关信息与动态传感器属性，3 秒轮询） | `TinyGate-App` 的 `ManagementScreen` |
| 真实可控执行器（power 设备）控制 | 待真实 Zigbee 开关设备验证（当前实测节点为传感器） | — |
