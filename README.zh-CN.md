# deep-code

[English](./README.md) | 简体中文

基于 DeepSeek 的终端 AI 编程助手,Rust 编写。一个小体积二进制:流式 TUI、OS 级沙箱、角色化子代理、安全优先的执行策略。

## 亮点

**小、快、自足**

- 每平台单一原生二进制(约 4–6 MB),运行时不依赖 Node/Python。预编译覆盖 macOS(arm64/x64)、Linux(x64/arm64,glibc ≥ 2.35)、Windows(x64)。
- npm 安装脚本会下载对应平台的二进制并校验 SHA-256。musl 宿主(Alpine 及多数 slim 镜像)暂不支持——安装器会检测并给出明确报错,而不是装一个跑不起来的二进制。

**安全优先的执行**

- **三档权限。** 用 Shift+Tab 循环切换。看到 YOLO 警告和按键提示后，先按 F2，再按 F7 确认进入。等待确认时再按 Shift+Tab 可跳过 YOLO，回到 `default`。
  - `default` 对没有预授权的审批项询问用户。读文件、本地搜索和命中信任规则的命令直接执行。
  - `accept_edits` 额外放行工作区编辑、`mkdir src/x` 等受限的文件操作命令，以及只授权工作区写入的子代理派遣。
  - `yolo` 自动通过其余允许自动批准的调用，并给沙箱命令联网权限。`[sandbox] network = "never"` 会拒绝显式联网请求和联网工具，并阻止沙箱内的联网。

  扩大可写范围和未授权的不可逆对外命令（如发布包、强推）在每个交互档位都需要人工批准。无人值守运行会拒绝这些请求。全局配置 `[sandbox] allow_irreversible` 可以预先授权指定类别的命令。硬拒绝适用于所有档位。
- **OS 沙箱(macOS / Linux)**——shell/job 命令在 macOS Seatbelt 或 Linux Landlock+seccomp 内运行:写入限制在工作区、你授予的根(`--add-dir`、`/add-dir`、批准过的 `request_write_root`)、命令自己的 cwd 与系统临时目录,**默认不带网络**。在 `network = "prompt"` 下，需要联网的命令（装依赖、`git push`、dev server）应声明联网。在 YOLO 以外，未获预授权的调用需要人工批准。`[sandbox] network = prompt|always|never` 可调,项目层配置只许收紧。没有可用沙箱后端时拒绝执行,而非静默裸跑。与之相对的、唯一一处刻意的例外是 `[sandbox] mode = "off"`:当边界已经由本进程之外的东西提供(容器、micro-VM、一次性 CI runner)时,它让命令裸跑而不是拒绝;只能由全局层设置,`deepcode doctor` 会报告,状态栏有常驻 `[unsandboxed]` 标记,并且被 eval 侧直接拒绝。
  在 macOS 或 Linux 上以 root 运行时，自定义 `TMPDIR` 请填写实际目录路径。沙箱会识别系统临时目录的标准别名。
  **Linux 上写入约束有多完整取决于内核**:Landlock 管辖 `truncate(2)` 的权限位从 ABI 3(Linux 6.2)才有,管辖设备 `ioctl(2)` 的从 ABI 5(Linux 6.10)才有,而内核表达不了的权限就是它从不检查的权限。这两个缺口不是同一个缺口,因此也不会被合并成一句话上报。6.2 以下(Ubuntu 22.04、Debian 12、RHEL 9):区外的其余写入照旧被拒——创建、删除、开写——所以残留风险是破坏性的(区外文件可被清空),不涉及泄露。6.10 以下(Ubuntu 24.04 及多数当前发行版):按路径的写入边界完好无损,失管的是设备节点上的 `ioctl`,能触及多少取决于你的用户能打开哪些设备,而不取决于授权了哪些路径——并且本沙箱为重定向而授权的那几个 `/dev` 节点,已经**不再**附带 ioctl 权限位(在真正强制该权限位的内核上,这会让沙箱内的 pty 分配设计性失败——expect/pexpect 一类工具——模型会被明确告知这是有意拒绝,不是能用 `/add-dir` 修的路径问题)。`deepcode doctor` 会列出具体缺口,审批面板显示"部分约束"而非"需沙箱执行",模型的工具描述里写的是**你这台机器实际存在的那个缺口**对应的那句话——真正去写的是它,所以它是最不该把缺口取整的那一层,向上向下都不行。断网保证不受影响:seccomp 直接拒绝 `socket`/`connect`,没有按内核协商的权限位;`io_uring` 在任何策略下一并拒绝(syscall 过滤器看不见 ring 提交,留着它就会把那条拒绝变成"建议");能把别的进程内存或已连好的 socket 直接递过来的那些调用——`process_vm_readv`、`pidfd_getfd` 等——和 `ptrace` 一起拒掉。无特权 user namespace 的三种拼法全部关闭——`unshare`/`setns` 直接拒,`clone(CLONE_NEWUSER)` 按参数拒,`clone3` 回 ENOSYS 让各家 libc 回退到可过滤的 `clone(2)`;实际代价:在沙箱里启动自带浏览器沙箱的工具(Puppeteer/Playwright 的 headless Chromium)需要 `--no-sandbox`——在限制无特权 userns 的发行版上它们本来就需要这个开关。
  **Windows 请务必知悉**:那里只有 Job Object 进程树收容,**既不限制文件写、也不拦网络**,`network` 设置在该平台是空操作。deny 底板与审批门仍然生效,但"越界写会被替你拒掉"在 Windows 上不成立。`deepcode doctor` 会如实报告本机究竟约束了什么。
- **deny 底板**——毁灭性命令在任何档位都硬拒、不可加白:系统根上的 `rm -rf`、磁盘格式化(`format C:`、卷 GUID/设备路径/`\\?\` 拼法、`diskpart`)、注册表删除等——包括它们的 Windows 形态。
- **模型可申请写授权**——任务确实需要授权根之外的目录时,模型可调用 `request_write_root` 并附一句理由;审批面板显示解析后的目录与该理由(明确标注为模型的说法),由你决定——符号链接拼写在你判断之前就被解析,批准落地时还会按同一解析结果复核(提示期间被偷换的路径直接拒绝),而覆盖家目录、文件系统根,或与凭据目录重叠(`~/.ssh`、AWS/GCP/Azure 三家、`~/.gnupg`、`~/Library/Keychains`、其他 agent 的 token 存放处等,以及存放 API key 的 deep-code 自身 `~/.deep-code`)的申请,在问到你之前就被驳回。这道驳回在进程内,所以三个平台都成立——而且它是这道地板自己的功劳,不是沙箱的:macOS 上 Seatbelt 确实按同一份清单拒绝授写(按解析后的路径,所以被软链的 `~/.aws` 也盖得住),但 Linux 上这道地板是两者中**唯一**的一道——Landlock 只能表达白名单,没法在已授权的根里面再挖一个 deny(见上面那条内核说明),Windows 上则根本没有文件系统约束。一处值得知道的边界:这道地板只拒绝把边界**扩**到那些路径上,它不会收窄任何东西——所以在家目录里起的会话,那些路径从一开始就是可写的。批准即时生效——无需重启——且授权随会话保存(与 `--add-dir` 同款),`-c` 恢复时会再过一遍同一道地板(session 文件就在工作区内,模型本身写得到它)。拒绝不授予任何权限,并会告诉模型别再申请同一路径,但它仍然可以再问。每次写根申请都需要当次人工批准。该面板上 `Enter` 默认落在**拒绝**。
- **不外溢的信任**——shell 的"始终允许"按命令 identity(程序 + 子命令)匹配:信任了 `git push` 不会连带放行 `git status`。会改变*执行什么/写到哪*的 flag(`--config`、`--exec-path`、`--output`、`--target-dir` 等)会击穿信任匹配、重新弹审批;按拼写指向工作目录之外的操作数同样击穿(`git diff /dev/null ~/.ssh/id_rsa` 会问,`git diff main..HEAD` 不会)——沙箱不拦读,这个拼写就是读侧的围栏。shell 元字符(`$`、反引号、重定向、花括号展开、glob 通配、子 shell)一律转审批,不做乐观解析——信任门比对的是写出来的文本,凡是 shell 会先行重写的构造一律排除在自动放行之外,不去猜;哪些字符属于这一类由一条对真 shell 的测试判定,不靠记性。免审执行的命令(信任表命中、会话记住的身份、accept-edits 的文件操作)按信任门解析出的词直接 execve,中间没有 shell(`&&` 与 `;` 由 deep-code 自己顺序执行);只有人工按文本批准的命令才带 shell 语义,因为人看到的就是那段文本。

**带真护栏的子代理**

- 用一次阻塞式 `agent` 调用把调查或实现委托给子代理;同一轮发多个调用即并行。
  六个角色——`general` / `explore` / `plan` / `review` / `verifier` 严格只读;**唯有 `implementer` 可写**,且派遣它本身就是一个审批点:人批准这次派遣,子代理的工作区写入随后免打扰进行(在写操作本会弹窗的档位上)。
  网络同样以派遣为界:子代理**默认完全无网**,除非派遣时声明 `network: true`——这本身也是一个审批点(提示写明后果:子代理读到的任何内容都可能被发往外部主机)。获授的子代理得到 `fetch_url`/`web_search`,其白名单命令带 egress 运行;命令白名单本身绝不因此变宽。子代理同时**继承本会话的权限档位**,这让会话级的策略读数(egress、沙箱开关)保持一致——但继承的是模式,不是能力。子代理自己的受门调用由**无人值守策略**裁决,而那个函数根本不读档位,所以白名单之外的 shell 命令(`git push`、`npm run e2e`)**在任何档位下都被拒,yolo 也一样**。出路有且只有两条,都是你在派遣时做的决定:`allow_commands` 指定它可以运行哪些命令身份(`["git push"]` 会额外弹一次审批并把命令名列出来),`network: true` 授予 egress。两者都没有时,拒绝文案让它把需求写进报告,由**父会话**——那里才有人、才有档位——去执行。而不可逆命令对子代理仍然无解:`allow_commands` 也掀不动那道地板,那种活由父会话做。子代理内部被拒的请求会说真话——策略自动拒绝、无人看过——并指明出路(在授权内干活,或写进报告请父会话重派),而不是冒充"用户拒绝了"。把工具调用预算用尽的子代理,会把**部分报告**随失败一起交回,父会话据此接着干,而不是从零重派;被**取消**的子代理只报告"已取消"——取消是用户自己的决定,而父会话此刻必然还在场,由它决定下一步。
- 各角色的子代理在执行任务时都继承父代理的模型和思考强度。进度实时显示在父会话，例如 `[explore] +41s step 7/50: grep_files`。
- 子代理的 token 花费折入父会话的成本统计。

**可信赖的会话**

- 持久化、`-c` 续接和 `-r` 选择恢复。`/restore` 打开轮次列表，可预览提问并查看工作区快照是否可用。按 Enter 选择恢复点，或直接用 `/restore 10` 创建新对话，带上第 10 轮结束前的消息、附件、已保存的工具结果和项目文件。副本拥有独立会话 ID 和同级工作目录。可以在两个目录中分别打开程序，续接各自的对话。支持写时复制的文件系统（APFS、Btrfs、XFS）会使用克隆保存快照。
- 接近上下文窗口时自动压缩，也可用 `/compact [关注点]`。DeepSeek 会交接目标、已改文件、决定和待办。单条指令积累大量工具输出后也能继续交接，保留用户原话、中途补充和最近两批完整的工具记录。轮内自动摘要预计能缩短请求时才会替换旧记录。可在轮次历史中查看原文，也可按 Esc 取消正在进行的交接。摘要失败会保留历史，只有会话存储接近上限时才使用机械摘要腾出保存空间。`/status` 可按所选币种查看逐请求成本、缓存节省和子代理花费。
- 超出内联窗口的 shell 输出**全量**落盘（单流 64 MB 封顶，保留开头），结果会给出文件路径。命令失败时，结果还会从末尾窗口之前的输出中摘出带行号的诊断，每个流最多四行。只要工作区仍有已保存的对话，`.deep-code/spill/` 中的日志就会保留，以便恢复归档里的工具结果。没有已保存对话的工作区会在启动时清理闲置一周的运行日志。快照和默认代码搜索都会跳过此目录。

**一个诚实的 TUI**

- 流式回复带 DeepSeek reasoning、鼠标滚动/划选复制、粘贴折叠、补全菜单。提示历史跨运行保存(按工作区保留最近 100 条,存在 `~/.deep-code/prompt-history/`,只存文字——超过 64 KB 的粘贴只留在本次会话里——模型够不着),Ctrl+R 像 readline 一样反向搜索。代码块按语言语法高亮(内置 75 种语法,按终端能力用 24-bit 或 256 色);管道表格排成真正的列——列宽感知 CJK、单元格原地换行、窗口装不下时退化为纯文本。流式中可继续输入——排队并在本回合结束后作为追问自动发出(mid-turn steering)。
- 每次 `write_file`/`apply_patch` 之后,transcript 里紧跟实际写入内容的 diff(带色 ± hunk;超过 40 行折叠,点击展开),任何权限档位都有——不再只有审批面板碰巧弹出预览时才看得到。`/diff [路径]` 以同样方式显示工作区相对 `HEAD` 的改动,并点名未跟踪文件。审批面板带真实变更预览;运行中的工具显示自己的耗时钟(`agent … · 47s`),不再像冻屏;状态行保持极简(档位、生效模型、上下文占用)。
- 多步任务由模型用 `todo_write` 维护清单,每次更新在 transcript 里显示为勾选列表(已完成划线、进行中加粗),长回合读起来是"第 3 步,共 7 步",而不是一串工具调用。
- 双语界面(English / 中文),`/lang` 热切换。端到端优雅停机:SIGTERM/SIGINT 有界收尾,进程组整树击杀——不会留下占着端口的孤儿 dev server。

**模型与思考强度**

- DeepCode 默认使用 `deepseek-flash` 和 `high` 思考强度。可用 `/model` 选择，或设置 `provider.model` 和 `provider.reasoning_effort`。

**图片理解**

- **粘贴、拖入文件、在文件菜单里打 `@`、或 `/image <路径>`,四种方式都能附加图片。** `Ctrl+V` 读取系统剪贴板,能附加它承载的任何图片——截图、Finder 里复制的文件、从别的应用复制的图片——存到 `<workspace>/.deep-code/images/`,按内容寻址,同一张图贴两次只落一个文件。**终端自己的粘贴键**也有两条路能附加图片,走哪条取决于剪贴板上**有没有文本**:Finder 复制的文件**有**(就是文件名),所以"整段粘贴恰好是一个我们打不开的图片名"会让我们回头去剪贴板取文件本体;截图或从应用里复制的图片**只有像素**,终端没有任何东西可发——而那些在这种情况下仍会转发一个**空粘贴事件**的终端,等于在告诉我们"有人按了粘贴",这是第二条路。终端若在这种情况下保持静默,就只有 `Ctrl+V` 能用,所以想要确定就用它。拖入文件一如既往可用,终端本来就是把拖入的文件以路径形式交出来。输入区在图片所在位置显示 `[图片 #N PNG]` chip,`/image` 不带参数会列出已附加的图片及其位置。
- **图片在回合开始或被 `read_file` 读取时固定为观察快照。** 会话保存按内容寻址的资产引用,源文件后续修改或删除不会改变已经观察到的图片。文本与图片保持顺序,工具结果保留原来的调用 ID。压缩会机械保留图片来源元数据,不自动重发归档图片的像素。
- **新消息选中的图片由 DeepSeek 校验。** 发送失败后，用 `/retry` 将原稿和已保存的附件取回输入框。会话最多保留 32 条近期草稿，原文、报错和附件引用合计使用 4 MiB 的保留空间。图片文件单独保存。回放历史图片时可能会省略部分图片，并记录原因。`[vision] detail` 传给提供方处理（`low`、`original`、`auto`），上传图片保留原始分辨率。`<workspace>/.deep-code/images/` 中的资产不会自动清理。
**工具工作流**

- **工具长输出可以继续读取。** `read_file` 用 `next_start_byte` 读取有界文本页,支持大文件和 UTF-8 超长行,图片文件则返回视觉观察。通用工具的超长文本保存到 `.deep-code/spill/tool-results/`;执行结果分别报告 stdout/stderr 窗口、落盘位置与完整性。落盘失败时,可用 `job action=tail stream=stdout|stderr start_byte=…` 按游标分页读取仍保留在内存中的输出。
- **命令支持有界标准输入。** `shell` 的可选 `stdin` 写入后发送 EOF。`job` 以 `interactive: true` 启动时保留输入管道,`input` 发送原始字节,`close_stdin` 发送 EOF。单次最多 64 KiB,并经过执行权限门。这是管道输入,需要终端语义的程序仍需后续的 PTY 后端。

## 安装

npm 安装器和启动器支持 Node.js 18 及以上版本。请使用与 Node.js 版本兼容的 npm。新环境推荐使用仍受维护的 LTS 版本，例如 Node.js 22 或 24。

npm 12 起，默认需要显式授权 DeepCode 的安装脚本。npm 11.16.0 及更新版本开启 `strict-allow-scripts=true` 时，也使用此命令。

```sh
npm install -g --allow-scripts=@liwenkai/deepcode @liwenkai/deepcode@latest
```

npm 11 及更早版本使用默认配置时，可直接全局安装。

```sh
npm install -g @liwenkai/deepcode@latest
```

更新时使用同一条命令。安装后运行 `deepcode`。安装脚本会从 GitHub Releases 下载对应平台的二进制并校验 SHA-256。

预编译二进制可以直接运行，无需 Node.js。 [GitHub Releases](https://github.com/liwenka1/deep-code/releases)

## 快速开始

```sh
deepcode            # 启动(新会话)
```

启动后设置 DeepSeek API Key(也可用环境变量 `DEEPSEEK_API_KEY`):

```
/apikey sk-...
```

## 用法

```
deepcode                 # 新会话
deepcode -c              # 续最近会话
deepcode -r              # 选择历史会话
deepcode --new           # 显式新会话
deepcode --add-dir DIR   # 额外授权一个可写目录(可重复;-p/serve 同样可用)
deepcode -p "..."        # 无头单发:整轮跑完,答案打到 stdout(见下)
deepcode --help          # 命令一览(--version 查版本)
deepcode doctor [--json] # 环境自检
deepcode serve    # 作为 HTTP 服务运行
deepcode eval            # SWE-bench 评测 rollout(见下文)
deepcode session list|resume|delete|export
```

常用 slash 命令:`/help` `/model` `/apikey` `/lang` `/resume` `/clear` `/sessions` `/checkpoints` `/restore` `/agents` `/copy` `/add-dir` `/image` `/init`（`/model` 打开模型/思考强度选择器,`/model <名称>` 直接切换；`/help` 查看全部与快捷键）。

在全局配置的 `[checkpoints]` 下设置 `enabled = false` 可以关闭自动快照。纯聊天模式（`DEEP_CODE_DISABLE_TOOLS=1`）会自动跳过快照，已有恢复点仍可从 `/restore` 打开。

默认保留已完成轮次的工作区快照，方便恢复到较早的轮次。需要限制磁盘用量时，可在全局配置里将 `[checkpoints]` 下的 `max_snapshots` 设为正数。超出上限后会清理最早的工作区快照。

新快照跳过各级目录中的 `.turbo/cache`。`/checkpoints` 显示快照中普通文件的逻辑大小，写时复制的快照可以共享磁盘块。选中未记录大小的旧快照，按 `s` 可单独统计，Esc 可取消。旧快照继续支持恢复。

在 macOS 和 Linux 上使用默认保留策略时，Deep Code 核对文件一致后，相邻轮次可以共用一份工作区快照。每轮都能单独恢复到当时的对话。设置正数 `max_snapshots` 后，按轮次保留最近的快照。

在 `/restore` 轮次列表按 `V`，或直接输入 `/restore view 10`，可查看已保存的消息和工具记录。用左右方向键逐条查看。恢复出的副本也支持读取归档轮次。

在 Unix 上，`/restore` 创建的副本根目录仅对当前用户开放，子目录采用新建目录的默认权限。如果项目依赖自定义目录权限，例如用 `0555` 设置只读目录，请在副本中为相应子目录重新设置。

### 跨仓库联调(`--add-dir`)

SDK 仓库 + 宿主应用这类"一个项目拆多个仓库"的场景,在启动时把兄弟仓库授权进来:

```sh
cd ~/code/my-sdk
deepcode --add-dir ../host-app
```

- **两层同时放行**:文件工具接受落在授权目录内的**绝对路径**(相对路径永远相对主工作区;`..` 与符号链接逃逸照旧拒绝),OS 沙箱同步把该目录加入可写根——对 shell 命令,凭据目录的写保护(`~/.ssh` 等)仍然压在所有授权之上。内建文件工具的边界就是授权根本身,所以只授权你真愿意交出去的目录树。
- **授权随会话保存**:记录在会话里,`deepcode -c` 恢复原有边界;续会话时再加 `--add-dir` 会并入并保存。该记录就在工作区内,是模型写得到的文件——所以里面的授权带一个以 `~/.deep-code/session-key` 为密钥的 HMAC,验不过的授权在恢复时会被丢弃并告警,而不是照单恢复——签给**别的** workspace 的授权同样丢弃,所以把记录整份拷进另一个 checkout 也带不过去;记录里的根如果现在解析到了别处(比如在已获批的目录上盖了一个符号链接),也是丢弃而不是悄悄改向。(该密钥在会话实际拿到的那些根之外,macOS 上沙箱化 shell 也读不到。它有三条可达路径,每条都是本页别处已写明的选择的后果:**你自己**授的、包含它的根——在 `$HOME` 里起的会话,或 `--add-dir ~`——因为这道地板刻意不管你亲手敲的命令行;**Linux** 上的沙箱化 shell,那里 Landlock 表达不了读拒绝,与上面那条 Linux 凭据可读是同一个缺口;以及 **Windows** 上的任何 shell,那里根本没有文件系统约束。这个签名在三种情况下换来的都一样:伪造授权得先拿到密钥,而不是只要写那个模型本来就写得到的 session 文件。)中途想加目录,在 TUI 里执行 `/add-dir DIR`——校验一致、当场生效并落盘;或 `deepcode -c --add-dir DIR` 重启;模型自己撞到边界时也会用 `request_write_root` 申请,批准那次提示就是同一种授权,同样即时生效、同样落盘。
- **授权跟随本次运行**:同一次 `deepcode` 运行内授权跟人走——`/clear` 开启的新对话继承当前授权(启动横幅与转录始终列出生效集合)。
- **决定权只在人**:配置文件不提供此项——授权要么是启动参数,要么是键盘敲出的 `/add-dir`,要么是你对模型 `request_write_root` 申请的当场批准。恶意仓库无法借项目配置自授权,申请通道也没有任何自动放行的口子:任何权限档位都不放行(含 `yolo`),配置 auto-allow 与会话记忆对它一律无效,其审批面板也刻意不提供"本会话允许"。
- 检查点覆盖主工作区的项目文件。Git 元数据、`target` 和 `node_modules` 等生成目录及附加可写目录在快照范围之外。旧检查点会标明“该轮开始前”。附件文件缺失，或更早的压缩只保存了摘要时，恢复会显示原因。
- **同一轮内因越过写入边界被拒三次会中止本轮。** 第一次拒绝时会提示模型通过 `request_write_root` 申请扩大写入权限。中止时会向你显示相同的指引。

### 无头单发(`-p`)

```sh
deepcode -p "总结这个仓库的结构"                 # 答案 → stdout,诊断一律 → stderr
git diff | deepcode -p "写一条 commit message"   # stdin 作为数据,拼在指令下方
deepcode -c -p "继续:把测试补上"                 # 续最近会话,再单发一轮
deepcode -p "修掉这个 lint" --permission-mode accept_edits
deepcode -p "..." --output-format json           # 单个 {"result","reasoning","cost",...} 对象
deepcode -p "..." --output-format stream-json    # NDJSON 逐事件,与 serve 的 SSE 同一套 envelope
```

- **审批规则与 CI bot 相同。** 无头运行会拒绝需要弹窗确认的调用，并在 stderr 记录每次拒绝。通过 `--permission-mode default|accept_edits|yolo` 选档，也可以通过 `approval.auto_allow` 或 `DEEP_CODE_APPROVAL_AUTO_ALLOW` 配置预授权。硬拒绝优先。
- **一个工具都不挂**:`DEEP_CODE_DISABLE_TOOLS=1`(除 `0`/`false`/`off`/`no` 之外的任意非空值)卸载全部工具——workspace、shell、联网、skills、`todo_write` 都不挂,这一轮就是纯聊天:请求里连工具 schema 都没有,模型没有可调的东西,`deepcode doctor` 显示 `tools: enabled=false`。桌宠就是靠它问问题、而不把文件系统交给模型。
- **退出码**:`0` 完成 / `1` 出错 / `2` 用法错误 / `124` 超时(`--timeout SECS`)/ `130` Ctrl-C。
- 只有命令行提问时，传入关闭的标准输入（例如 `Stdio::null()` 或 `stdin=subprocess.DEVNULL`）。管道数据读至 EOF，附在指令后的 `--- stdin ---` 标记下。一直敞开的管道受本次运行的超时限制。
- `--timeout` 从读取 stdin 前开始计时。配置、会话加载、模型和工具执行、结果与诊断输出共用这段时间，默认 900 秒。启动失败会返回一份 JSON 报告或一条 `print.result` 事件。输出管道阻塞至超时时退出码为 `124`。若最后一帧只写出了一部分，输出到此结束。
- 单发同样落会话:stderr 会给出 id,随时 `deepcode -c` 进 TUI 接着这条线聊。启动时若无法保存会话，命令会在发送模型请求前以 `1` 退出。历史记录会在接近存储上限时压缩;若最终保存仍失败,报告返回 `status: "error"`、退出码为 `1`,并保留上一次有效快照。

### 从别的程序里驱动它

`-p` 就是个普通命令:spawn 它、读 stdout、按 `status` 分支。加 `--output-format json` 时 stdout 恰好是一个对象,包装器可以依赖的是下面这张表,而不是它周围的文字。

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `status` | string | `finished` / `incomplete` / `cancelled` / `timeout` / `error`。用它判断轮次怎样结束 |
| `task` | object | 会话用户要求、编辑和实际命令记录。命令范围、状态、退出码、后续编辑和原记录位置独立于轮次状态。 |
| `result` | string | 答案;`status` 不是 `finished` 时为空 |
| `reasoning` | string | 本轮的思考文本,模型没输出时为空 |
| `error` | string (optional) | 恰好当 `status` 不是 `finished` 时出现 |
| `session_id` | string (optional) | 存下来,用于接着这条线继续 |
| `denied_approvals` | number | 因为没人在场批准而被自动拒绝的工具调用数 |
| `duration_ms` | number | 本轮墙钟耗时 |
| `cost` | object (optional) | `{ usd, cny }` |
| `usage` | object (optional) | token 计数 |

- **按 `status` 判定,不要看退出码**:被取消的一轮退出码是 `1` 而不是 `124`——退出码说的是进程怎么结束,`status` 说的才是这一轮发生了什么。退出码见上面的无头小节。
- **包装器里绝不要用 `-c`**:它的含义是"*本工作区*最新的会话",两个调用并发抢它会互相认领对方的线程。用默认的 `--new` 起步,存下 `session_id`,再用 `--resume <id>` 续。
- **`denied_approvals > 0` 不是"答案不好"**:有工具因为没人在场批准而被拒绝,重试会以同样方式失败——要么放宽 `--permission-mode` / `approval.auto_allow`,要么把这个拒绝报出去。
- `telemetry` 也会跟着输出,但那是诊断用的 blob,不属于这份契约。

#### 跨日交接与验证

在 TUI 输入 `/handoff`，或在同一工作区运行 `deepcode session handoff <session_id>` 读取 JSON。这两个入口都能读取压缩归档。无头输出的 `task` 和服务事件 `task.evidence` 使用相同结构。历史会话按原记录读取，缺失的起点和版本以未知表示。

- `requests` 保留原始目标和近期补充。`baseline.dirty_paths` 记录会话建立时已经存在的改动。`edits` 记录文件工具观察到的实际写入，附带原工具调用 ID。终端中的 `/diff` 仍展示工作区相对 HEAD 的总差异。外部编辑和 shell 写入可能也在其中。
- `commands` 记录命令、目录、最后观察到的进程状态和退出码。`diagnostic` 包含失败摘录，`logs` 给出已落盘的输出路径。`source.call_id` 可在 `session export` 定位原始回执。工具能用 `verification: true` 标记自定义独立检查，带管道的命令只记录其实际退出状态。
- `pending_checks` 通过 `command_index` 指向待核实的检查。完整测试失败后，即使另一个较小范围的命令通过，完整测试仍在这里。同一目录和命令的复验会更新该范围。组合命令开头有可识别的检查时，`suggested_check` 给出可单独补跑的命令。无独立检查时 `commands` 中没有 `check: true`。检查通过仅能证明所列命令当时成功。
- 普通 Git 主根内的独立检查会在启动前采样工作树 `tree_before`，交接时可与 `current_tree` 比较。采样最多覆盖 2048 个路径和 16 MiB 的文件内容，排除 Git 忽略的未跟踪文件和 `.deep-code`。其他写根和缺少版本记录的命令保留实际执行结果。摘要列出最近 32 次命令和写入，`limited` 表示可见证据受限。
- 对 `unknown_calls`，先核实所列目标、当前差异或命令产物，再决定是否补做。更新已有文件可以使用精确补丁，或将 `read_file` 返回的 `sha256` 作为 `write_file.expected_sha256`。较大的文件可在读取时指定 `include_sha256: true`。

本地有一个可以亲手操作的跨文件任务。见 [测试指南](./TESTING.md#跨文件任务复演)。

想让你写集成的那个 agent 也知道这些,把下面这段粘进它读的指令文件(`AGENTS.md`、`.cursor/rules` 等):

```text
Calling deep-code headless: spawn `deepcode -p "<instruction>" --timeout 300 --output-format json`
and branch on `.status`. `.result` is the answer; `.error` says why when it is not "finished".
`.denied_approvals > 0` means a tool was refused for want of a human — do not retry, fix the
permission posture. Start with `--new` and keep `.session_id`; never `-c` (workspace-wide latest,
races). With a positional prompt alone, pass a closed stdin. For a pipe, send EOF when all
data has been written. The timeout includes this wait. `deepcode --help` lists the current flags.
```

## 在 CI 里用(GitHub Actions)

给任意仓库装一个 `/deepcode` 机器人:评论 → 改代码 → 开草稿 PR → 回帖。一条命令:

```sh
cd your-repo
deepcode github install          # 写 workflow + 用你的 gh 凭据设好 secret
deepcode github status           # 查看接入状态
```

`--print` 先预览不落盘,`--with-app` 额外引导配一个 GitHub App(下面说)。装完提交那个文件、推上去就能用了。不需要托管服务,也没有任何东西要你长期运维。

手写也行,内容就是这些:

```yaml
on:
  issue_comment: { types: [created] }
jobs:
  deepcode:
    permissions: { contents: write, pull-requests: write, issues: write }
    uses: liwenka1/deep-code/.github/workflows/deepcode-bot.yml@main
    secrets:
      deepseek-api-key: ${{ secrets.DEEPSEEK_API_KEY }}
```

**可选的 bot 身份**:不配就以 `github-actions[bot]` 干活,一切正常。配一个自己的 GitHub App(`--with-app` 会一步步带你走)能多拿两样——提交计入贡献者、评论带 `[bot]` 徽章;以及 bot 推的分支**会正常触发你其他 workflow**,而 `GITHUB_TOKEN` 的推送永远不触发(GitHub 防环规则),也就是说不配 App 时 bot 开的 PR 上没有 CI 检查。

触发前缀、允许触发的人、语言、模型和权限档都可配置，见 [`deepcode-bot.yml`](./.github/workflows/deepcode-bot.yml) 顶部。工作流会记录实际安装的 CLI 版本，调用方和项目均未指定模型时采用该版本的默认模型。自己编写流程时，可沿用上面的安装命令，再运行 `deepcode -p --output-format json`。

> **放宽触发权限前请想清楚**:默认只有仓库 Owner 能触发(`allowed-associations`)。放开它等于把"在你的 CI 里、挨着你的 secrets 跑 shell"交给能评论的人。安全靠三条腿——可信触发者、CLI 的 deny 底板、PR 从不自动合并——拆一条另外两条撑不住。

## 配置

配置文件:`~/.deep-code/config.toml`(可参考仓库根目录的 `config.example.toml`)。
加载顺序:内置默认 → 全局 → 项目 `.deep-code/config.toml` → 环境变量 → CLI 参数。

常用配置包括 `provider.model`（`pro`、`flash` 或 `deepcode doctor` 列出的模型 ID）、`provider.reasoning_effort`（`none`、`low`、`high` 或 `max`）、`cost.currency`、`approval.auto_allow`（预放行的工具全名）和 `ui.notifications`。通知默认开启，在长回合或 `/compact` 结束（含报错）或等待审批时发出 BEL 响铃，并在支持的终端发送 OSC 9 桌面通知。`none` 关闭思考。

> API Key 建议放在环境变量或全局配置;项目级配置中的 `api_key` 会被忽略,以防随仓库泄露。

**语言服务器。**`[lsp] enabled` 控制编辑后诊断,Rust 诊断默认启用。TS/JS 还需要在启动前设置 `DEEP_CODE_TRUST_TYPESCRIPT_LSP=1`(`true`/`on` 也可):语言服务器可能在 shell 沙箱外执行仓库 TypeScript/插件代码,仅在同时信任仓库和 PATH 中的服务器、Node 时开启。项目配置和包括 yolo 在内的权限档位都不能授予这项信任;未授权时编辑照常完成,并提示跳过 TS/JS 诊断的原因。执行边界见 [SECURITY.md](./SECURITY.md),独立的真实服务 canary 见 [TESTING.md](./TESTING.md)。

**联网工具。**当 `provider.base_url` 指向 `api.deepseek.com`(默认值)且配置了 key 时,`web_search` 与 `fetch_url` 由 DeepSeek 的 Search & Fetch API 提供:搜索词和抓取的 URL 会发送给 DeepSeek——也就是本来就收到你全部提示词的那一方——`fetch_url` 返回的是页面的 Markdown,长页面分块返回(`offset` 续读)。抓取本身(包括它跟随的重定向)发生在 DeepSeek 的网络上,域名由那边解析;字面量内网地址、带内嵌凭据的 URL、以及**本机**能解析到内网地址的域名,在发出之前就会被拒绝(你防火墙之内的名字不会交给第三方);本机解析不到的域名则交给服务端判断——在走代理、没有直连 DNS 的环境里,这是唯一还能用的选择。换成其他端点时 `web_search` 不可用(工具描述和返回结果都会如实说明),`fetch_url` 退回由本机直接抓取:解析域名、拒绝任何非公网地址、逐跳钉住重定向、HTML 压成纯文本。两者和其他联网调用一样都要过审批。环境变量 `DEEP_CODE_DISABLE_WEB`:设为 `1`/`true`/`on` 即可卸载这两个工具,用于断网或审计场景。`/status` 显示 `web=on (<后端>)|off`,`deepcode doctor` 报告同样的信息。

**工具。**上面那个开关和 `DEEP_CODE_DISABLE_WEB` 一样只走环境变量:"没有工具"取决于这个进程是怎么起的,不是它指向哪个工作区。`agent` 也一并卸载,提示词跟着 registry 走——没有工具可调时,纪律段落、skills 索引与工作区摘要都不再写入,而不是描述这个会话并不具备的能力。关闭时 `deepcode doctor` 的 skills 与 web 两行也会注明它们未被挂载。

在 macOS / Linux 上,shell/job 命令在 OS 沙箱内运行且**默认不带网络**(详见[亮点](#亮点))。`[sandbox] network = prompt|always|never` 可调,项目层只许收紧。**Windows 上没有沙箱约束**,因此本段的断网与写入限制均不生效(`network` 设置是空操作),声明联网仍会转审批、deny 底板仍然生效;跑 `deepcode doctor` 看本机实况。

## 项目指令(AGENTS.md)

把模型应当了解的仓库事实——构建/测试命令、约定、目录布局、容易踩的坑——写进工作区根目录的 `AGENTS.md`。它会紧跟助手身份那一句注入 system prompt,主会话和它派出的每个子代理都能看到。个人的 `~/.deep-code/AGENTS.md` 先于它读取,放那些跟着你跨仓库走的习惯。

- **每个对话只读一次**:启动、`/clear`、resume 时各读一次。改了文件,下一个对话生效,不会在对话中途变——prompt 是会话记录里持久化的第一条,也是服务端缓存前缀的开头。
- **两份合计上限 24,000 字符**,超出部分丢弃,prompt 里留一句说明、启动时给一条警告。建议 200 行以内——文件越长,遵循度越低。
- `/init` 让模型先调查仓库再起草一份(已有则在其基础上改进),写文件照常过审批门。欢迎卡片会显示加载了哪些文件、各多少行;`/context` 能看到 prompt 本身。
- 写一节 `## Compact Instructions`(`## 压缩说明` 也认,标题级别不限),每次压缩(`/compact` 或自动压缩,子代理里也一样)时会单独附给写摘要的模型:这个项目折叠历史时绝不能丢的东西——没推送的 commit 列表、失败的测试名、用户否决过的方案。它是一次性 `/compact <关注点>` 的长期版。
- **指令是上下文,不是权限。**`AGENTS.md` 里的内容碰不到执行策略、审批门和沙箱——仓库可以告诉模型在这里怎么干活,但扩不大它能干什么。工作区的 `AGENTS.md` 若是符号链接会被拒绝(一个 checkout 可以把它指向私钥,内容会随第一个请求发往服务端)。只读主工作区,`--add-dir` 的附加根不读。

## 扩展能力(skills + shell)

deep-code **不内置 MCP**。它本来就有 shell,所以扩展能力的方式是**写个脚本/命令 + 一份 `SKILL.md`**:一行摘要注入系统提示、模型按需读取 SKILL.md 正文,再通过 `shell` 工具调用你的脚本。

- **发现**:把带 `name`/`description` frontmatter 的 `SKILL.md` 放进 skills 目录——随仓库分发的放 `<workspace>/skills/<name>/`,自己的放 `~/.deep-code/skills/<name>/`(`<workspace>/.deep-code/skills/` 也会读,但 deep-code 自己写在那里的 `.gitignore` 会把它挡在 git 之外)。启动、`/clear`、resume 时发现;一行摘要常驻提示,正文只在被要求时才进入上下文。
- **读取**:模型用 `skill` 工具按名字取一个 skill 的完整指令——包括 `~/.deep-code` 下的,那里任何文件工具和沙箱内 shell 都够不着。每次调用都重读文件,但若它已不再解析到发现时的位置(启动后被换成符号链接的清单不是指令)则拒绝。
- **自己运行**:`/skill <名称> [参数]` 把该 skill 的指令作为你的提示发出;正文里的 `$ARGUMENTS` 替换成名称后面打的内容(没有占位符就追加在末尾)。只打 `/skill` 列出已发现的,`/skill ` 之后补全菜单会给出名称。
- **执行**:能力就是普通命令(`psql`、`curl`、你自己的脚本……),经 `shell` 工具运行,同样受审批门与执行策略约束。本仓库自己在 [`skills/`](./skills) 下带了三个:`preflight`、`release`、`review`。
- **为什么不做 MCP**:对有 shell 的 agent,shell 就是通用工具协议。一份几十 token 的 SKILL.md 摘要按需加载,比把整套工具 schema 常驻每一轮请求更省上下文。用管道(`| head` 等)裁剪结果、只把关键片段带回上下文。确需现成的 MCP 生态 server 时,用支持 MCP 的宿主即可——deep-code 保持精简。

## 评测(SWE-bench)

内置 SWE-bench rollout 驱动:拉官方数据集,驱动 agent 逐题产出 patch,写出官方格式的 `predictions.json`。**本地不打分**——patch 产出 ≠ 解决,真实 resolved 率由官方评测(sb-cli 云端,免本地 Docker)得出。

```sh
# 需已配置 DeepSeek API key(未配置会直接报错,不会空跑)
deepcode eval --sample 2 --out eval-smoke  # 联调:dev split 先跑 2 题
deepcode eval --out eval-dev              # dev 全量(23 题,约几分钱)
deepcode eval --split test --parallel 4 --timeout 900 --out eval-test  # test 全量(300 题)
deepcode eval --sample 2 --out eval-smoke --resume    # 中断后恢复同一批 2 题
```

每题结束后，评测会把 `checkpoint.json`、`predictions.json`（官方格式）和 `report.json` 写入 `eval-out/` 或 `--out` 指定的目录。报告包含每题的耗时、成本、实际模型和思考强度。中断后保留原参数和 `--out`，加 `--resume` 可跳过所有已保存结果，包括空 patch、超时和错误。恢复时会核对题集和有效配置。API key 不写入 checkpoint，可与并发数、报告格式一样调整。新一轮不会覆盖已有 checkpoint 或报告。恢复细节见 [评测指南](./crates/deep-code-eval/README.md)。

官方评分:

```sh
pip install sb-cli
sb-cli gen-api-key you@example.com   # 一次性,邮件验证后 export SWEBENCH_API_KEY=...
sb-cli submit swe-bench_lite dev --predictions_path eval-out/predictions.json --run_id my-run
```

网络提示:数据集来自 HuggingFace datasets-server,部分网络需 `HTTPS_PROXY=http://127.0.0.1:<port>` 或用 `DEEP_CODE_HF_BASE` 指向镜像。参数细节见 `crates/deep-code-eval/README.md`。

## 从源码构建

```sh
git clone https://github.com/liwenka1/deep-code
cd deep-code
cargo build --release -p deep-code-tui
# 产物:target/release/deep-code
```

## 许可证

MIT
