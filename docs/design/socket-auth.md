# Socket 鉴权（ws/wss 握手凭据）

## 背景

daemon 的 IPC socket 此前完全无鉴权：任何能连上 socket 的进程都能调用全部 RPC（包括跑 agent → 执行 shell）。unix socket 靠文件权限（0600）兜底，但 `ws://`/`tcp://` 一旦绑定到非 localhost 地址即裸奔。

## 决策

**鉴权沉在传输层，不进入 wire 协议。** 每种传输用与其匹配的保护手段：

| 传输 | 保护手段 |
|---|---|
| `unix://` | 文件系统权限（0600），协议无感 |
| `ws://` / `wss://` | WebSocket Upgrade 握手时校验 `Authorization: Bearer <密码>` 或子协议 `yomi.auth.<密码>`，不过即 401，连接根本不建立 |
| `tcp://` | **移除**。ws 即 tcp+HTTP 的严格超集；保留一个永远无法鉴权的传输只会留下"配了哈希却不生效"的哑巴亏 |

被否掉的备选：

- **wss URL query 传密码**：可行（同一握手回调解析），但 URL 会进日志/前端/错误消息，泄露面大。浏览器拿不到 header 时改用子协议（见下），query 不必开。
- **cookie 会话 + 登录端点**：安全性最好（HttpOnly、可吊销、可按端踢人），但要加登录路由、会话状态、Origin 白名单与登录页；单用户自用场景不划算，留作「web 端成为日常入口」时的升级路径。
- **wire 协议加 `Auth` RPC / `Hello` 带密码**：全传输统一 + 结构化错误，但要动协议、bump 版本、维护连接级门闸状态；且它多覆盖的场景（tcp 裸暴露）正是想劝退的用法。鉴权是传输层的事，不应渗进应用协议。

## 行为

- daemon：config.toml 的 `socket_auth_hash = "blake3:<hex>"` 启用鉴权（`YOMI_SOCKET_AUTH_HASH` 环境变量覆盖，便于临时/容器场景）；仅对 ws listener 生效（unix 忽略）。未设置 = 现状，完全向后兼容；但只要绑了 ws/wss listener 而未配置哈希，启动时会打 warning 提示裸奔风险与配置方法（CLI 与 GUI 内嵌 daemon 共用同一条文案 `NO_SOCKET_AUTH_WARNING`）。
- 浏览器客户端：升级请求带 `Sec-WebSocket-Protocol: yomi.v1, yomi.auth.<明文密码>`（浏览器无法给 ws 设自定义头，子协议是唯一能带走凭据又不进 URL 的通道）。服务端按规范回显 `yomi.v1`；客户端没 offer 它时服务端照常放行但不回显，浏览器会自行判连接失败（服务端留一行 debug）。两个来源都校验、任一通过即放行——一个过期的 `Authorization` 头不会压掉有效子协议。
- 客户端：`YOMI_SOCKET_AUTH=<明文密码>`，`transport::connect` 在 ws/wss 握手自动附加 `Authorization: Bearer` 头；失败报 `socket auth failed: missing or invalid token (set YOMI_SOCKET_AUTH or pass an explicit token)`（`PermissionDenied`）。也可显式传 token（`RemoteKernel::connect_with_auth`；显式值缺失或全空白时回退环境变量），token 存于客户端实例、重连复用；GUI 远程连接弹窗即走此路径（掩码输入，随地址存入 GUI 偏好，明文字段与 config 里的 API key 同级敏感）。
- 校验：`blake3(password)` hex 与配置哈希常量时间比较。定位为高熵机器 token（非人类口令），故不需要慢哈希/盐。
- 爆破防护：握手失败时 401 立即发给客户端，随后 accept 循环固定睡眠 300ms 再接受下一条连接——失败握手在 accept 循环中串行，在线爆破速率全局封顶 ~3 次/秒（与攻击并行度无关；代价是洪泛时正常连接排队，个人 daemon 可接受）。离线防护依赖密码熵：`yomi daemon auth-hash --generate` 生成 128-bit 随机 token（推荐路径），短密码会触发告警。
- 哈希生成：`yomi daemon auth-hash [密码]`（无参从 stdin 读；`--generate` 打印随机 token + 哈希）。
- wire 协议**零改动**（proto 仍为 28）：旧客户端连未启用鉴权的 daemon 完全不受影响。
- 部署形态：跨机器时 yomi 仍只 bind `ws://`，TLS 由反代（caddy/nginx）终结，客户端走 `wss://`；`Authorization` 头标准透传。明文密码只在 ws 裸传时可被嗅探——跨机器请套 TLS。需要"本机 unix + 对外 ws"双口并存时用 `YOMI_EXTRA_SOCKET`（env，单值）：主 socket 保持本机发现入口（unix 免鉴权），额外 ws 口照常全量校验——同机反代后 daemon 看到的对端虽是回环，但 ws 无回环豁免，鉴权不受影响。

## 注意点

- supervised 扩展进程继承 daemon 环境：ws 鉴权部署下，本机扩展/工具链（watchdog、doctor、`yomi rpc`）也需导出 `YOMI_SOCKET_AUTH`。

## 实现

- `kernel/src/transport/auth.rs`：`hash_password` / `auth_verifier`（常量时间比较）/ `is_valid_hash_format`（启动期格式校验）。
- `kernel/src/transport/mod.rs`：`Listener::Ws` 持 `Option<AuthVerifier>`，`accept` 用 `accept_hdr_async` 校验；`connect`/`connect_with_token` 附加 header；`SocketAddr::Tcp` 删除（裸 `host:port` 现解析为 ws）。
- `cli daemon start` / gui 内嵌 daemon：`bind` 时从 config（`socket_auth_hash` 字段，`YOMI_SOCKET_AUTH_HASH` 覆盖）构造 verifier；格式非法时 CLI 侧直接报错退出（非零码），GUI 侧打 error 日志并按未启用鉴权启动（进程内 daemon 不能退出整个应用）。
- 测试：`transport/auth_test.rs`（哈希/校验单测 + ws 握手门闸集成测试）。
