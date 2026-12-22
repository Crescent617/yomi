"""python 模式的自动注入钩子。

PYTHONPATH 上的 `sitecustomize` 模块在解释器启动时（site 阶段）被自动
执行：把 `yomi.tools` 挂进 builtins，编排脚本里 `tools.xxx` 零 import
直用（pi codemode 同款 DX）。

- 门控在 `YOMI_SESSION_ID` 上——只有 yomi shell 工具 spawn 的 python
  进程（及其子进程）会注入；普通人机 python 不受影响。
- `python -S` 会跳过 site 阶段（shell 工具描述已写明编排脚本不要加 -S）；
  届时退回显式 `from yomi import tools` 仍可用（sdk 包与注入无关）。
- 静默失败：注入是便利层不是能力层，sdk 本身装坏时让真实 import
  报错给出正确定位。
"""

import os

if os.environ.get("YOMI_SESSION_ID"):
    try:
        import builtins

        from yomi import tools as _tools

        builtins.tools = _tools
    except Exception:
        pass
