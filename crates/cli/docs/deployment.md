# deployment 契约

相关：`yomi doc daemon`（进程生命周期）。

## readiness 探针

K8s readiness 探针用 `exec: ["yomi", "rpc", "hello"]`，建议配 `timeoutSeconds: 3` 兜底连接挂起：与 daemon 完成 wire 握手（真实 RPC round-trip）exit 0 为就绪，否则 exit 非 0。

- 进程死、启动未完成（listener 未 bind）、协议版本不兼容或 daemon 卡死均报未就绪。
- 不读写状态文件，异常退出（SIGKILL/OOM/断电）无残留状态问题。
- 正常关停期间握手仍成功（intake 闸不拦握手）：Pod 进入 K8s Terminating 即摘流（从 endpoints 移除，与 SIGTERM 同步），不等 readiness 失败。
