# 发版

## 人的动作只有一次

```
Actions → Release Prep → 输入新版本号（不带 v）→ Run
```

启动前在 CHANGELOG 的 `Unreleased` 节确认需要原样发布的说明。如果已审阅的条目覆盖了
本次改动，勾选 `reviewed_only` 直接使用这些说明。Release Prep 归档发布说明 →
bump 版本 → commit → 打 tag → 5 平台构建与自检 →
建 GitHub Release → 5 平台安装验证 → `npm publish`。

Release Prep 以 `main` 历史上版本号最高且已发布到 npm 的正式 tag 为基线起草
CHANGELOG。上一次准备的 tag 如果尚未发布到 npm，已审阅的条目会带入下一次发版。
起草器的版本固定在工作流里，需要升级时在验证新版已发布后更新。

**不需要人工 promote、不需要人工回退、不需要 AI 参与决策。** 一个装不上的版本
根本到不了 npm。

---

## 封版后的模型目录维护

模型目录随二进制分发。DeepSeek 调整模型名称、价格、上下文或推理档位时，可以单独发补丁版本。对照目录文件开头列出的官方资料，更新对应条目和受影响的兼容性测试。运行 `cargo test --locked -p deep-code-agent model_registry`，再用新构建的 `deep-code doctor --json` 核对用户看到的模型与计价信息。把变化记入 `CHANGELOG.md` 后，沿用上面的 Release Prep 流程。[模型目录](crates/deep-code-agent/assets/models.toml)

## 五个阶段

```
guard ──► build(×5) ──► release ──► verify-install(×5) ──► publish
  │          │             │              │                   │
拒绝非 tag  test+构建   资产+校验和    安装并运行           npm publish
           +执行产物     +自检          真产物
```

| 阶段 | 做什么 | 拦住什么 |
|---|---|---|
| `guard` | 拒绝非 tag 触发 | 误触发的 workflow_dispatch（否则会白跑半小时矩阵再报绿） |
| `build` ×5 | `cargo test` → `cargo build --release` → **执行产物** → 上传 | 编译失败；安全测试静默 skip；**产物起不来**；**glibc floor 被抬高** |
| `release` | tag↔版本↔CHANGELOG 四者一致 → 资产 → `SHA256SUMS` → **校验和自检** → 建 Release | 版本不一致；缺 changelog 节；校验和生成错或漏（它是所有安装的信任根） |
| `verify-install` ×5 | 断言宿主平台 == leg 声称的平台 → npm 12 打包并授权本地 tarball 的安装脚本 → `deepcode --version` / `--help` | 资产名不匹配；`SHA256SUMS` 与资产不一致；postinstall 失败；启动器回归；`os`/`cpu` 标签不匹配 —— **"全平台装不上"这一整类** |
| `publish` | `npm publish`（幂等） | 只有前四步全绿才跑得到 |

> `verify-install` 使用 **5** 条原生 leg，覆盖 macOS arm64/x64、Linux arm64/x64
> 和 Windows x64；其中 Intel Mac 使用 `macos-15-intel`。`install.mjs` 按**宿主机**的
> `platform`-`arch` 选资产，所以在 `macos-latest`（arm64）上仅放一条叫 `darwin-x64`
> 的 leg，仍会下载并运行 **arm64** 资产，无法证明 Intel Mac 资产可用。每条 leg
> 都会先断言宿主平台等于自己声称的平台，不一致就失败，确保验证实际覆盖对应产物。

### 三道闸门各自覆盖的真实回归

| 断言 | 它是一次真事故的回归测试 |
|---|---|
| `./deep-code-<target> --version` 能跑 | **glibc 事故**：`ubuntu-latest`(24.04, glibc 2.39) 产出的二进制在 Ubuntu 22.04 / Debian 12 / RHEL 9 / AL2023 上启动即死（`GLIBC_2.3x not found`），而 `npm i -g` 已经报成功了。`linux-x64` leg 构建**并运行**在 `ubuntu-22.04` 上，所以抬高 glibc floor 过不了这一关。 |
| 经启动器 `--version` **恰好**输出 `deepcode <版本>` | **argv[0] 事故**：启动器曾把 `argv[0]`（`deepcode-bin`，谁 PATH 上都没有的名字）传下去，于是新用户读到的第一行提示，让他去运行一个不存在的命令。 |
| `deepcode --help` 退出码为 0 | `--help` 曾落到未知参数分支，打印 `Unknown arguments: --help` 到 stderr 并 exit 2。 |

`--version` / `--help` 都是参数解析的早期分支（`crates/deep-code-tui/src/cli.rs`），
不依赖 TTY 和配置，因此在 CI 里可以直接断言。

---

## 为什么验证在 `npm publish` **之前**

`scripts/verify-install.sh` 安装的是**本地 tarball**，所以它不需要版本已经上 npm；
而它内部的 `install.mjs` 仍然会去**刚建好的 GitHub Release** 拉平台二进制和
`SHA256SUMS`。于是发布前验证等价于发布后验证，但多了一个决定性的差别：

> **装不上的版本根本不会进 npm 的 `latest`，所以没有人需要 promote 或回滚 dist-tag。**

这一点是有代价换来的结论：npm 的 OIDC trusted publishing **只管 `npm publish`**，
workflow 无法执行 `npm dist-tag add`（npm/cli#8547 至今 open）。所以"发完再自动
promote"的方案没有长生命周期 token 就做不成。把验证前移是绕开这个问题，而不是
回答它。

> ⚠️ **前提**：`npm pack` 产出的 tarball 必须与 `npm publish` 上传的一致。今天成立
> ——同一个 `files` 字段，且没有 `prepack` / `prepublishOnly` 钩子。**一旦有人加了
> 这样的钩子，这道闸门对"已发布产物"的覆盖就作废了。**

npm `latest` 指向新版本后，在没有模型或思考强度覆盖的仓库验收一次 Bot。核对工作流日志的 `deepcode --version` 与 `latest` 一致，并确认任务报告记录 `deepseek-flash` 和 `high`。

---

## 失败分支

| 哪一步红 | 后果 | 怎么办 |
|---|---|---|
| `build` / S1 | tag 已存在；GitHub Release 和 npm 都没动 | 修代码 → 发下一个 patch |
| `release` | 同上 | 同上 |
| `verify-install` | GitHub Release 已建；**npm 完全没动，用户零影响** | 产品问题 → 修 + 下一个 patch。**验证脚本自身**的问题 → Actions 里 "Re-run failed jobs"（建 Release 是幂等更新，`publish` 有幂等守卫） |
| `publish` | 极罕见 | Re-run（幂等守卫会跳过已发布的） |

---

## 回退阶梯

| 层 | 情况 | 动作 |
|---|---|---|
| 0 | `verify-install` 失败，或还没跑完 | **什么都不用做**，`latest` 没动，用户不受影响 |
| 1 | 已发布，用户装不上 | `npm dist-tag add @liwenkai/deepcode@<上一个好版本> latest` —— 秒级回滚安装路径（需你本人的 npm 登录，OIDC 做不到这件事） |
| 2 | 二进制本身坏 | 上一步**之后**再 `gh release edit v<版本> --draft`。⚠️ 顺序不能反：`install.mjs` 会去拉 `SHA256SUMS`，先撤 Release 会让新装用户撞 404 |
| 3 | 代码层修复 | 发下一个 patch（`release-prep.yml` 一条命令） |
| 4 | `npm unpublish` | **仅**前 72 小时 + **仅**恶意发布。会打断别人的 lockfile，是最后手段 |

---

## 演练（canary）

`verify-install-canary.yml` 对已发布的包运行当前安装检查，手动触发，不发布资产或修改 registry：

```
Actions → Verify Install (canary) → 输入要验证的发布版本 → Run
```

它用于发版前演练，以及定位具体平台的安装故障。检查统一要求安装成功、
`--help` 正常退出，以及 `--version` 精确输出 `deepcode <版本>`。

工作流先检出当前检查脚本，再将待测发布包检出到 `released/`，以确保实际安装的是
该发布包。两次 checkout 的顺序固定，避免工作区清理删除待测目录。

---

## 本地复现

```bash
# 打包契约检查（PR 级，无网络、秒级）——CI 的 packaging job 跑的就是这个
bash scripts/check-packaging.sh

# 用 npm 11.6.1 验证从本地 registry 按包名安装并选中最新版本（仅 macOS 和 Linux）
npm exec --yes --package=npm@11.6.1 -- node --test packages/deepcode/check-registry-install.mjs

# 用 npm 12 验证安装（会下载 GitHub Release 资产，需要网络）
npm exec --yes --package=npm@12.2.3 -- bash scripts/verify-install.sh \
  "$(node -p 'require("./packages/deepcode/package.json").version')"

# 完整本地闸门（fmt / clippy / 测试 / doctest）
./scripts/preflight.sh
```

---

## AI 在这条链路里的位置

**它不参与任何判断。** 每一道闸门都是确定性的、机器判定的：

- `cargo test` / clippy / rustdoc —— 退出码
- 产物执行 —— 退出码 + 版本字符串精确匹配
- 四者版本一致 —— 文本比对
- `SHA256SUMS` —— `sha256sum -c`
- 打包契约（`check-packaging.sh`）—— 资产映射与验证矩阵比对 + tarball 内容比对
- 安装验证 —— 宿主平台断言 + 退出码 + `deepcode <版本>` 精确匹配

`release-prep.yml` 默认用模型补充 CHANGELOG 条目。API 调用失败、草稿格式错误或缺少
发版说明时，流程会在打 tag 前停止。勾选 `reviewed_only` 会跳过起草，直接归档本次的
已审阅条目，包括仍应带入的未发布版本说明。

`release.yml` 从 tag 的 CHANGELOG 中读取对应版本节作为 GitHub Release 正文。
需要更正已发布正文时，更新 GitHub Release，并在 main 上提交文档修订。tag 保留
发版时的版本节。

---

## 已知的残余（诚实清单）

五个平台均配置了原生 runner 上的产物执行和安装验证；其中 Intel macOS 使用
`macos-15-intel`，安装演练使用相同矩阵。本地契约检查只能验证配置，实际 runner
执行结果仍需以发布工作流或对已发布版本运行安装演练的结果为准。

| 残余 | 影响 | 为什么接受 |
|---|---|---|
| `release` job 里新建的校验和自检，演练覆盖不到 | 首次发版时这一步是第一次运行 | 它是"照搬的已有代码 + 一个自检"，且失败会停在 npm publish 之前 |
| 闸门失败时 GitHub Release 已公开 | 会留下"有 Release、npm 上没有"的孤儿版本 | 用户不受影响（`latest` 没动）。修好代码后发下一个 patch；若是验证脚本自身的问题，"Re-run failed jobs" 可以走通（建 Release 是幂等更新） |
| npm 12 默认要求批准安装脚本 | 安装步骤可能退出成功，但 CLI 缺少二进制 | `verify-install` 在 npm 12 上授权本地 tarball 的安装脚本并实际启动 CLI。公开安装命令按包名授权 |
| 逻辑错误、安全边界绕过、UI 异常 | 闸门**不覆盖** | 机器只能判"能不能用"，判不了"用得对不对"。这一类靠 PR 时的 CI 与人工评审 |
| CHANGELOG 的补充草稿未经审阅 | 补充条目的文案质量与准确性 | 必须保留的说明由 `Unreleased` 提供 |
