# 打印完成通知测试报告（2026-06-01）

## 结论

通过。

- 主动查询：已在本机已部署服务 `http://127.0.0.1:631` 上验证，任务最终进入 `completed`。
- 主动推送：已使用已部署二进制 `C:\printdog\printdog.exe` 启动隔离测试实例验证，成功收到 `completed` webhook。
- webhook 签名：已校验 `X-Printdog-Signature`，HMAC-SHA256 结果匹配。

## 测试环境

- 系统：Windows，本机测试。
- 已部署服务：`C:\printdog\printdog.exe service run --config C:\printdog\printdog.toml`
- 已部署服务地址：`http://127.0.0.1:631`
- 已部署服务配置：`print_mode = "dry-run"`，`security.require_auth = false`
- 本次 webhook E2E 使用隔离测试实例，避免修改 `C:\printdog\printdog.toml`。
- 注意：当前环境存在代理变量，测试脚本会为测试 daemon 设置 `NO_PROXY=localhost,127.0.0.1`，避免本机 webhook 被代理拦截。

## 可复跑测试用例

脚本：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass `
  -File .\scripts\test_print_completion_notifications.ps1 `
  -PrintdogExe C:\printdog\printdog.exe `
  -ServerPort 18646 `
  -WebhookPort 18745
```

脚本覆盖：

1. 生成隔离 `printdog.toml`，配置 `dry-run` 打印和全局 `[webhook] url`。
2. 启动本地 webhook 接收器。
3. 启动 `C:\printdog\printdog.exe` 测试实例。
4. 上传一个最小 PDF 到 `POST /jobs`。
5. 轮询 `GET /jobs/{id}`，直到任务进入终态。
6. 等待 webhook 回调。
7. 校验回调的 `event`、`job.id`、`job.status`。
8. 校验 `X-Printdog-Signature` HMAC 签名。

## 用例 1：正式服务主动查询

目标：验证客户通过文件/任务 ID 主动查询打印结果。

步骤：

1. 向正式服务 `http://127.0.0.1:631/jobs` 上传测试 PDF。
2. 读取创建响应中的 `job.id`。
3. 调用 `GET /jobs/{id}` 轮询状态。
4. 断言状态变为 `completed`。

结果：

```json
{
  "ok": true,
  "server_url": "http://127.0.0.1:631",
  "job_id": "job_f03d2be000d64ae2a8f8d1a513d02f4d",
  "query_status": "completed",
  "completed_at": "2026-05-31T17:39:15.434Z"
}
```

判定：通过。

## 用例 2：主动推送 webhook

目标：验证 PrintDog 在打印完成后主动 POST 客户 API。

测试实例：

- 二进制：`C:\printdog\printdog.exe`
- 测试服务：`http://127.0.0.1:18646`
- webhook 接收地址：`http://127.0.0.1:18745/printdog/callback`
- 签名密钥：`printdog-test-secret`

结果：

```json
{
  "ok": true,
  "job_id": "job_e8c9b266c1a74d029ef0f0e29be08efe",
  "query_status": "completed",
  "webhook_request_line": "POST /printdog/callback HTTP/1.1",
  "webhook_event": "completed",
  "webhook_job_status": "completed",
  "webhook_signature_valid": true
}
```

收到的 webhook 关键内容：

```json
{
  "event": "completed",
  "job": {
    "id": "job_e8c9b266c1a74d029ef0f0e29be08efe",
    "status": "completed",
    "printer": "default",
    "original_filename": "callback-test.pdf",
    "completed_at": "2026-05-31T17:38:48.127Z"
  }
}
```

请求头包含：

```text
Content-Type: application/json
X-Printdog-Signature: t=1780249128,v1=74a1f827540216e0e2b3d07ba266332c4696052faedf4dc91e4f14d3e1580c9b
```

判定：通过。

## 产物位置

- 测试脚本：`scripts/test_print_completion_notifications.ps1`
- 正式服务主动查询记录：`target/test-runs/print-completion-notifications/installed-631-query/result.json`
- webhook E2E 记录：`target/test-runs/print-completion-notifications/20260601-013847/result.json`
- webhook 原始请求：`target/test-runs/print-completion-notifications/20260601-013847/webhook-request.json`

## 注意事项

- 正式服务 `C:\printdog\printdog.toml` 当前没有配置全局 `[webhook] url`。为了不改正式配置，主动推送用隔离实例测试。
- 每任务传入的 `webhook_url` 会拒绝 localhost/private/internal 地址，这是 SSRF 防护；本机 webhook 测试应使用全局 `[webhook] url` 或一个公网可达地址。
- 若机器设置了代理环境变量，测试本机 webhook 时需要设置 `NO_PROXY=localhost,127.0.0.1`。
