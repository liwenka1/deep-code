# 测试指南

从仓库根目录执行以下命令，使用 [rust-toolchain.toml](./rust-toolchain.toml) 固定的 Rust 工具链。
脚本需要 Bash；打包及 Node 脚本测试另需 Node.js 和 npm。

## 日常检查

```sh
bash scripts/preflight.sh
bash scripts/check-packaging.sh
node --test scripts/run-service-canary.test.mjs
```

- `preflight.sh`：格式、Clippy、公开及私有 rustdoc、workspace 全部 targets 测试和 doctest。
- `check-packaging.sh`：安装器测试、发布资产与平台矩阵、实际 npm 包内容。
- `run-service-canary.test.mjs`：真实服务检查脚本自身的离线契约测试。

这三项共同覆盖常规本地检查，不调用付费模型或执行 SWE-bench 真实评测。
CI 配置见 [.github/workflows/ci.yml](./.github/workflows/ci.yml)。

开发和测试共用 Cargo 的调试配置。`target/debug` 默认保留回溯需要的源码行号，增量编译照常启用。用调试器检查局部变量时，可为本次命令打开完整调试信息，例如 `CARGO_PROFILE_DEV_DEBUG=2 cargo test --locked -p deep-code-agent --lib`。

`preflight.sh` 在有 Python 3 时会查询 Cargo 构建卷的剩余空间，低于 5 GiB 时提醒。需要查看 dev/test 产物的文件数和估算大小时，运行 `bash scripts/preflight.sh --disk-usage`。逐文件统计由 Cargo 的 `--dry-run` 提供，遵循当前 target 和 build 目录配置。确认需要腾出空间后，可手动运行 `cargo clean --profile dev`。使用共享构建目录时，这会清理该目录中其他项目共用的调试产物，下次构建会重新编译。

## 按模块验证

| 模块 | 命令 | 主要范围 |
| --- | --- | --- |
| Agent | `cargo test --locked -p deep-code-agent --lib` | 模型协议、工具与权限、会话存储、图片、子代理、沙箱和 LSP |
| HTTP runtime | `cargo test --locked -p deep-code-runtime --lib` | 认证、SSE、审批和事件协议 |
| TUI / CLI | `cargo test --locked -p deep-code-tui` | 输入与渲染、命令、会话切换和 headless 行为 |
| Eval | `cargo test --locked -p deep-code-eval --lib` | 逐题保存、断点续跑、归档及报告 |

调试单个场景时可在 `cargo test` 命令后添加测试名过滤条件；确认输出实际运行了目标测试，
避免将匹配零项当作验证通过。具体回归场景以对应模块的测试源码为准。
SWE-bench 的运行、归档和官方评分见 [Eval 使用说明](./crates/deep-code-eval/README.md)。

## 跨文件任务复演

在有 Git、Python 3、Node.js 和 npm 的本机运行。工作区和专用配置都创建在临时目录。

```sh
cargo build --locked -p deep-code-tui
python3 scripts/task-demo.py
python3 scripts/task-demo.py --replay
python3 scripts/task-demo.py --control
```

交互模式打开真正的 TUI。按终端给出的三句话提交迁移目标、在运行中补充保留标签和注释的要求，再于重开后提交修正指令。第一次看到失败后输入 `/handoff`，连续按两次 Ctrl+C，脚本会重新打开同一会话。自动模式在三个进程中复演，核对压缩、原话、启动时的脏文件、三次写入、两次测试的退出码和工作树版本，再独立运行四个 Node 测试。两种模式使用固定本地模型响应和真实工具，临时配置在接受文件编辑的基础上预授权 shell/job，命令沙箱关闭联网。

用 `python3 scripts/task-demo.py --fixture <尚不存在的路径>` 可以单独创建相同初始提交，终端会打印两轮原始提示。进入工作区后用自己的 DeepSeek 配置发送这两条提示，可测模型自主定位、编辑和成本。对比时保持工具授权一致。

`--control` 模式让模拟模型在真实 `npm test` 返回后固定回答 Done，在红、绿工作区各执行一次并保存原始 NDJSON。默认构建的最终报告必须记录实际退出码。用 `--binary <旧版本可执行文件>` 观察历史版本时，脚本也接受缺少 `task` 的旧报告。

Ubuntu CI 自动执行 `--replay` 和 `--control`。复演在第一轮结束时要求接口和 CLI 的测试通过、receipt 调用方保持原样且对应测试失败。续聊完成后要求四项测试全部通过，用户未提交的注释、无关文件和原测试都保留下来。可以用 `python3 -m unittest discover -s scripts -p 'test_inventory_task.py'` 单独验证评分，包括测试全绿但用户注释丢失的反例。

### 对照两个本地版本

使用 Node.js 24、npm、Git 和 Python 3。构建 CLI 后，可以先让同一个二进制在两份独立工作区里跑一遍，验证完整流程。离线模式使用本地脚本回复，运行结束会打印报告目录。

```sh
python3 scripts/compare_inventory.py --baseline target/debug/deep-code --offline
```

比较实际能力时，准备两份固定的本地可执行文件，并在环境中设置 `DEEPSEEK_API_KEY`。以下命令会调用真实 DeepSeek。默认只跑一组，每组是两个版本各完成一项两轮任务。可用 `--runs 3` 重复三组，每组交替先跑旧版或候选版。

```sh
python3 scripts/compare_inventory.py --baseline /path/to/baseline/deep-code \
  --candidate target/debug/deep-code --out eval-out/inventory-comparison
```

每次运行创建新的工作区、HOME 和会话，两个版本都用 `deepseek-flash`、`high`、相同的命令授权和每轮 24 步预算。默认每轮限时 180 秒，可通过 `--timeout` 一起调整。评分在两轮之间和续聊后分别检查工作树，核对实际执行测试的退出码，并比较测试启动时和本轮结束时的工作树指纹。工具选择和编辑顺序由模型决定。模型给用户的文字说明保存在每轮的 `print.result` 中，供人工查看。

`--out` 指定的目录必须尚未存在。总报告 `report.json` 记录二进制 SHA-256、每次运行的耗时、工具调用次数和人民币估算费用。缺少用量时费用显示为 `null`。每份运行目录保留已执行轮次的原始事件、标准错误、独立测试输出、会话工作区，以及相对初始未提交状态的 `changes.patch`。

先看报告中的 `pairs` 和 `counts`。例如 `baseline_only` 表示只有旧版通过，打开同组候选版的 `result.json` 可找到失败的验收项。`unscored` 表示该组证据不足，如服务报错或缺少终态。未跑完的组保留为 `pending`。有未评分或缺失的组时退出 2。所有组均可评分时，候选版全部通过退出 0，有失败退出 1。Ubuntu CI 只跑离线对照。

某轮缺少任一工作树指纹时，该项在 `checks` 中为 `null`，轮次列在 `unverified_checks`。完成两轮验收后，有已确认的失败项就判为 `fail`，明细列在 `failed_checks`。其余项都通过、仅缺指纹时，该版本和配对结果均为 `unscored`。例如旧版少报指纹、新版确认测试后又改了代码，报告会保留新版的失败项，并在配对结果中注明旧版缺少证据。已测得的工具调用次数和费用仍保留。

## 真实服务验证

独立的 [Real services (canary)](./.github/workflows/service-canary.yml) 工作流每周运行，
也可在 Actions 手动触发。它验证真实 DeepSeek SSE、搜索与抓取、子代理，以及本机 rust-analyzer。

配置仓库 secret `DEEPCODE_CANARY_API_KEY` 后才运行真实 API 检查；缺少密钥或手动设置
`live_api=false` 时跳过这些检查，仅运行 LSP。工作流绿色不能代替确认每项是否实际执行。
带密钥的工作流只在定时或手动选定的可信代码上运行，不接收 PR 触发；手动运行前应审查目标版本。

本地检查需要 GNU `timeout`；LSP 另需 `rustup component add rust-analyzer`：

```sh
cargo test --locked -p deep-code-agent --lib --no-run
bash scripts/run-service-canary.sh lsp

# 配置 DEEPSEEK_API_KEY 后按需运行；以下命令会产生真实 API 调用费用。
bash scripts/run-service-canary.sh sse
bash scripts/run-service-canary.sh web
bash scripts/run-service-canary.sh subagent
```

真实服务测试标记为 `#[ignore]`，普通 `cargo test` 不会自动运行。请求、输出和时间预算由
测试及 [canary 脚本](./scripts/run-service-canary.sh) 定义；使用独立低额度密钥并设置账户预算。

## 验收范围

- 模拟客户端和本地子进程测试验证协议与程序行为；真实提供方的图文理解仍需单独验收。
- TUI 自动化测试之外，交互改动还需在真实终端验证输入、粘贴、审批、取消和会话恢复。
- 本机检查通过只代表当前平台；Linux、macOS、Windows 的原生行为需分别验证。
  Linux/macOS preflight 要求沙箱可用；Windows 本地可能跳过缺少权限的符号链接测试，
  CI 通过 `DEEPCODE_REQUIRE_SYMLINKS=1` 要求这些测试实际执行。
- 原生安装与发布验收见 [RELEASING.md](./RELEASING.md)。
  [Verify Install (canary)](./.github/workflows/verify-install-canary.yml) 可检查已发布版本的五平台安装，
  不会发布新版本。
