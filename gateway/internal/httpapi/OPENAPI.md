# 刷新和验证 Gateway OpenAPI

`openapi.json` 来自同一源码版本的 Python 网关。公共路由、请求或响应模型变更时，从真实 `/openapi.json` 重新生成整个快照。Go 测试 `TestGatewayServesCompleteOpenAPIDocument` 启动完整应用并逐项比对快照与 Go HTTP 文档，报告新增但缺少文档的操作、已消失的操作或其他文档差异。

在仓库根目录开启一个专用 Bash shell。复用 Probe 的假 Provider、独立 HOME、会话目录及回环临时端口。安装使用本仓库锁定的 Python 依赖。固定 Python 哈希种子，使 FastAPI 枚举同一路由的多个方法时顺序可复现。

```bash
set -euo pipefail
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/home" "$work/tmp"
UV_PROJECT_ENVIRONMENT="$work/venv" uv sync --locked --no-install-project --no-install-package wing-cli

cat > "$work/fetch-openapi.py" <<'PY'
import asyncio
import json
import sys
from pathlib import Path

import httpx
from wing_probe import ProbeEnv


async def main():
    binary, output = map(Path, sys.argv[1:])
    async with ProbeEnv(output.with_suffix(".gateway"), gateway_bin=binary) as gateway:
        try:
            async with httpx.AsyncClient(trust_env=False) as client:
                response = await client.get(gateway.gateway_url + "/openapi.json")
                response.raise_for_status()
            output.write_text(json.dumps(response.json(), ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        finally:
            await gateway.shutdown()


asyncio.run(main())
PY

fetch_openapi() {
  env -i "PATH=$PATH" "HOME=$work/home" "TMPDIR=$work/tmp" PYTHONHASHSEED=0 \
    "$work/venv/bin/python" "$work/fetch-openapi.py" "$1" "$2"
}
fetch_openapi "$work/venv/bin/wing-gateway" "$work/python.json"
diff -u gateway/internal/httpapi/openapi.json "$work/python.json" || test "$?" -eq 1
```

`diff` 无输出表示重新生成的快照逐字节一致。有预期的契约变更时，先核对差异，再在同一 shell 中执行下方命令。只做检查时从 `make build-go` 开始。

```bash
cp "$work/python.json" gateway/internal/httpapi/openapi.json
make build-go GO_OUT="$work/bin"
fetch_openapi "$work/bin/wing-gateway" "$work/go.json"
python="$work/venv/bin/python"
"$python" -m json.tool --sort-keys --no-ensure-ascii "$work/python.json" "$work/python.sorted.json"
"$python" -m json.tool --sort-keys --no-ensure-ascii "$work/go.json" "$work/go.sorted.json"
diff -u "$work/python.sorted.json" "$work/go.sorted.json"
go -C gateway test -mod=readonly ./internal/httpapi -run '^TestGatewayServesCompleteOpenAPIDocument$'
```

整份 JSON 比对覆盖路径、方法、参数、请求体、响应和所有组件。出现只含 `200 Successful Response` 的 Go 操作时，检查路由是否应该公开，并在 Python 源中补齐对应操作后重新生成。
