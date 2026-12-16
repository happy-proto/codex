# 0037 MCP OAuth 元数据发现重试

已有凭据也要先解析授权服务器元数据。短暂的传输故障可能令 MCP 在初始化握手之前退出，
握手重试无法覆盖这个阶段。对所有通过 OAuth HTTP 适配器发现元数据的 MCP 服务统一处理。

- [OAuth 适配器](../../codex-rs/rmcp-client/src/oauth_http_client.rs) 只为原始无正文 GET 重试。
  每次调用最多追加三次，依次等待 500、1000、2000 毫秒。重定向不重置次数，
  每次等待和后续请求都受原有截止时间限制。剩余时间不足时保留当前失败；
  取消会直接丢弃请求或等待。OIDC 候选沿用外层共享时限。
- [本地 HTTP 执行器](../../codex-rs/exec-server/src/client/route_aware_http_client.rs)
  在错误转成字符串前，通过仅当前请求生效的 Tokio 任务局部变量记录超时、连接重置或中止、
  管道断开、中断和暂时不可用等有类型的错误。TLS、代理认证及策略拒绝不按连接失败重试。
  远端执行器没有传递底层类型时只识别显式超时。DNS 故障仅在返回可恢复类型时重试。
- HTTP 只重试 502、504。503 保持原有的 OIDC 候选顺序，其他响应、正文读取失败、
  元数据解析及 issuer 校验仍走原路径。POST 即使重定向为 GET 也不参与本机制。
  调试日志仅记录分类、重试次数及耗时，不打印地址、凭据或原始错误。
- [回归测试](../../codex-rs/rmcp-client/src/oauth_http_client_security_tests.rs)
  通过模拟执行器、本地 TCP 连接重置及 HTTP 服务检查计数、取消、时限、非只读请求、回退和 issuer。
  在 Actions 的 release 测试组执行 `codex-rmcp-client` 的 `oauth_http_client::` 与 `oauth_discovery::` 用例。

同步时核对上游是否已有发现请求重试，避免叠加。若执行器开始传递结构化失败原因，
优先复用其类型，移除临时的任务局部分类。不得将未知错误文本作为可重试依据。
