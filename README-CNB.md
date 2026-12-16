# rustyfiles-cnb：FPGA 组 Git 操作面板扩展

本仓库是 [gelenmedya/rustyfiles](https://github.com/gelenmedya/rustyfiles) 的 fork，在上游文件管理器之上加了一个独立的 **Git 操作面板** 和一个 **仓库体积窗口**，面向 CNB / FPGA 工程仓库的日常提交、备份与历史清理。

工作分支：`feat/cnb-git-panel`。

---

## 一、相比上游新增的功能

### 1. 新的 `rf-gitops` crate（与界面无关的 Git 逻辑）

`crates/rf-gitops` 不依赖 GPUI，可在测试里直接跑真实 Git 仓库：

- `status`：`git status --porcelain` 解析，区分已暂存/已修改/已删除/重命名/冲突/未跟踪/已忽略。
- `rules`：`.gitignore`、`pre-commit`、`~/.gitconfig` 三处类型集的解析、审计与写回（写回只改类型行，其余内容不动）。
- `size`：快照体积（`ls-tree -r -l`）、历史占用（`rev-list --objects --all` + `cat-file`，未压缩与压缩后两列）、目录体积缓存、现有文件/历史残留文件清单。
- `ops`：所有写操作都先生成 `Plan`（完整命令 + 影响范围 + 危险级别），确认后才执行；失败停步并给出人话建议。覆盖 add/commit/stash/tag/merge/冲突取边/重置提交/备份预检与执行/历史重写。

### 2. Git 操作面板（入口：状态栏 `↓ / ↑` 同步菜单 →「Git 操作面板…」）

| 页签 | 新增能力 |
| --- | --- |
| 状态 | 目录聚合列表、筛选、勾选、全选/清空；加入/移出暂存、白名单批量 add、放弃、提交（当前文件夹及子目录 / 勾选文件 / addv / 平台类型集，支持 `--no-verify`）；储藏、标签、合并对话框；冲突逐块选 ours / theirs / both，或整份取一侧，保存后自动 `git add` |
| 历史残留 | 两个按文件大小排序的列表：**现有文件**（HEAD 里被跟踪）与 **已删除文件**（历史有、HEAD 已没有，显示最大版本、版本数、压缩后磁盘占用）；勾选后从全部历史删除 |
| 体积 | 独立窗口：快照 / 历史未压缩 / 压缩后三列，带进度、取消、缓存，可与 `git count-objects -v` 对账 |
| 规则 | 三份类型集直接增删，改完立即写回并留 `.rf-bak`；`.gitignore` 块可增删「递归忽略的文件夹」（`**/*.<名称>*/`）；别名类型集按 `~/.gitconfig` 实际存在的别名逐个显示，可增删类型并「+ 新建类型集…」；审计不一致提示；一键生成 5 套平台别名（addxilinx / addgaoyun / addjingwei / addother / adddoc）；用记事本打开规则文件 |
| 备份上传 | 选源目录或压缩包 → 7 项预检卡片 → 执行：**只把可上传文件复制到可选的仓库内目标目录**（单源直接落 `<目标>/`，压缩包自动去掉套娃顶层目录），再 `add → commit → tag -a → push 分支 → push tag`；失败停步；超阈值要求手输 `UPLOAD`；阈值可改；备份页可临时改白名单过滤规则（允许类型 + 递归忽略文件夹名，不写 `.gitignore`）；JSONL 备份日志、导出、仅看失败；「撤销上一次本地提交（保留暂存）」 |
| 历史清理 | 按路径模拟可回收量，再执行 bundle 备份 → filter-repo / filter-branch → reflog expire → gc（强推只给命令，不代执行） |

原「历史与差异」页由「历史残留」取代；单个文件的差异仍在「状态」页右侧查看。

### 3. 界面文案 i18n

面板与体积窗口的文案全部走 `t!()` / `tf!()`，不再直接写死中文：

- `tf!()`：翻译后的模板在运行时按顺序填充 `{}`（`format!` 只接受字面量模板）。
- 英文键约 240 条：英文在 `i18n_en.rs`，中文在 `locales/zh-Hans.json`。
- 英文键 38 条（带换行/引号的模板）：中文同样在 `zh-Hans.json`。

### 4. 本次修复（2026-12）

- **提交说明输入框**：提交对话框以前只提示“提交说明不能为空”，却没有输入框；现在补上文本框（`prompt::show_input_with_checks`）。
- **一键全选**：状态页工具栏加「全选 / 清空」；提交对话框的勾选列表超过 1 项时，列表顶部也有「全选 / 清空」。
- **白名单批量 add 不再整体失败**：以前执行 `git add -- "*.v" "*.sv" …`，只要有一个扩展名没有文件就 `fatal: pathspec ... did not match any files`。现在面板按状态清单挑出真正有改动的文件，提交时也是一条精确的 `git add -- <文件…>`。
- **提交范围默认是当前文件夹**：面板/提交默认只作用于打开时所在的文件夹及其子目录（标题栏显示「范围：…/」），不会再顺手把仓库里别的工程一起提交。`AddSpec::Folder` 负责这一点；旧同步菜单里的提交对话框同样按当前文件夹。
- **长对话框不再挤掉按钮**：窗口内弹出的确认框/提交框的高度不超过窗口；消息区按标题、输入框、选项行、勾选列表和按钮实际占位计算剩余高度并单独滚动，极端情况下标题与按钮之间的正文整体滚动，标题与底部按钮始终可见。提交对话框去掉了一段重复的勾选说明。
- **规则页：忽略文件夹与别名类型集都可编辑**：`.gitignore` 块新增「递归忽略的文件夹」列表（chip 显示 `**/*.<名称>*/`，可增删并立即写回，空列表时自动删除对应行）；`~/.gitconfig` 的别名类型集按实际存在的别名逐个列出，可增删类型、点「+ 新建类型集…」输入一行（如 `addmyplat v,sv,xdc`）生成新别名，所有写回都保留 `.rf-bak` 备份。
- **提交对话框的平台类型集来自真实 `.gitconfig`**：只列出电脑上实际定义的类型集别名，直接显示 `addxilinx` / `addgaoyun` / `addjingwei` 等命令名，不再显示 Xilinx / 高云 / 京微 / 其它 / 文档等中文短名；`.gitconfig` 里没有的别名不显示，`addv` 不存在时也不出现该选项；没有其它类型集时隐藏平台行并提示去规则页新建。
- **备份上传四项改进**：① 新增「更改备份目录…」，可把目标目录改为仓库内任意相对路径（校验盘符、绝对路径、`..`、`.git`；tag 中的非法字符自动换成 `-`）；② 压缩包解压后若只含与压缩包同名的单一顶层目录会自动下钻到真正的工程根（只剥同名外壳，不误删工程原有结构），单源直接落在 `<目标>/` 下，不再出现 `K7A35T_012A_10bit\K7A35T_012A_10bit\K7A35T_012A_10bit` 这种 3 层嵌套；③ 复制阶段只复制预检判定为「可上传」的文件（忽略文件不会进入仓库工作区）；④ 备份页新增「白名单过滤规则（仅本次备份）」，可临时增删允许的文件类型与递归忽略的文件夹名（不修改 `.gitignore`，可一键恢复为仓库规则），卡片会标注「临时规则」；临时规则只影响预检统计与复制范围，实际提交仍受仓库 `.gitignore` / `pre-commit` 约束。

### 5. 磁盘使用情况：工具栏入口与「硬链接」子页（2026-12）

- **入口调整**：右键菜单里的「显示磁盘使用情况」移到主工具栏，放在属性（扳手）图标右边（饼图图标，悬停提示「Disk kullanımını göster」）。点击后对**当前文件夹**打开「磁盘使用情况」页签（在新标签页里）。驱动器右键菜单里的磁盘使用情况保留。
- **「硬链接」子页**：位于「磁盘使用情况」的「占用情况 / 重复项」右边，用于把内容完全相同的重复文件合并为硬链接以节省空间：
  - **最小文件大小**：页内按钮「最小文件大小…」或 设置 → 文件 → 「硬链接的最小文件大小」（默认 1 MB，0 表示所有非空文件），保存在 `Settings.hardlinks_min_mb`。
  - **扫描与选择主文件**：复用重复项扫描（大小 → 前 64 KB → 全文 BLAKE3）；每组默认保留最新的普通副本为主文件，点击任意文件行可改选；顶部实时显示可释放空间。
  - **合并**：确认后逐个副本重新校验（同卷、同大小、同 BLAKE3），用“先在临时名创建硬链接、再原子改名覆盖副本”的方式替换，不存在“先删后链”的空窗；只读文件、扫描后已变化的文件会跳过并列出原因。
  - **记录硬链接组**：创建成功的组写入本地数据目录的 `hardlinks.json`（`RUSTYFILES_CONFIG_DIR` 或 `%LOCALAPPDATA%\rustyfiles`），记录主文件、全部路径、大小、修改时间与内容哈希；页签底部「已记录的硬链接组」列出组数、路径数、已节省空间，并可一键「拆分为独立副本」。
  - **独立可编辑（写时拆分守护）**：RustyFiles 运行期间后台守护线程监视已记录的组。若某个位置被**原地改写**（如脚本或直接覆盖写），目录监视事件会给出被写的位置名，守护线程从内存快照（每组 ≤ 32 MB、总共 ≤ 128 MB）把同组**其它位置**恢复为原内容并拆成独立副本，被修改的位置保留新内容——一个位置修改不会影响其它位置；通过“临时文件 + 改名”保存的编辑器会自动断开链接，同样互不影响。超过快照上限、程序未运行期间被改或无法确定修改位置时，会把其余位置全部拆成独立副本并给出提示；手动拆分随时可用（拆分前会确认将占用的空间）。
### 6. 测试

- `crates/rf-gitops`：29 个单元测试 + 18 个集成测试，覆盖合并冲突、stash 往返、tag、体积缓存、白名单否定规则、按类型挑改动文件、备份预检、临时过滤规则、只复制可上传文件、多行别名整段替换、**备份全链路（复制 → 提交 → tag → 推送）**、**非快进推送失败停步与撤销提交**、历史残留分类、多路径清理计划。
- `crates/rf-win`：`hardlinks` 模块 3 个单元测试（同文件识别与链接替换/拆分、内容不同拒绝替换、从快照恢复其它位置）。
- `crates/rf-app`：i18n 取词与哈希断言；`disk_hardlinks` 3 个测试（默认主文件与节省量计算、守护线程合并 + 原地修改写时拆分、手动拆分）；全量 1744 个测试通过。

---

## 二、在新环境搭建开发环境

### 1. 系统依赖（Windows 10/11 x64）

- **Git 2.x**：在 `PATH` 里，`git --version` 可用。
- **Rust stable**（rustup，MSVC toolchain）：
  ```powershell
  rustup default stable-x86_64-pc-windows-msvc
  ```
- **Visual Studio Build Tools**：勾选「使用 C++ 的桌面开发」（MSVC 链接器 + Windows SDK）。
- 无需 Node / Python；C 运行库已通过 `.cargo/config.toml` 的 `+crt-static` 静态链接，目标机器不需要装 VC++ Redistributable。

### 2. 获取代码

```powershell
git clone <你的 fork 地址> rustyfiles-cnb
cd rustyfiles-cnb
git switch feat/cnb-git-panel
```

### 3. 构建

```powershell
# 调试版（开发用）
cargo build -p rf-app --bin rustyfiles

# 发布版（给同事试用）
cargo build --release -p rf-app --bin rustyfiles
# 产物：target\release\rustyfiles.exe（单文件即可运行）
```

仓库的 `.cargo/config.toml` 已设置 `git-fetch-with-cli = true`（私有依赖走 git 凭据）。如果拉 crates 很慢，给 cargo 配国内镜像后再构建。

### 4. 运行（不要污染自己的设置）

```powershell
$env:RUSTYFILES_CONFIG_DIR = "$env:TEMP\rf-dev"
$env:RUSTYFILES_MULTI_INSTANCE = "1"
cargo run -p rf-app --bin rustyfiles -- C:\path\to\your\repo
```

- `RUSTYFILES_CONFIG_DIR`：把设置写到独立目录，避免改到日常使用的配置。
- `RUSTYFILES_MULTI_INSTANCE=1`：允许同时开多个实例，方便对照测试。
- 面板入口：主窗口底部 `↓ / ↑` 按钮 →「Git 操作面板…」。

### 5. 测试

```powershell
cargo test -p rf-gitops          # Git 逻辑：29 单元 + 18 集成
cargo test -p rf-app i18n        # 文案取词/哈希
cargo test -p rf-app             # 全量（约 30 秒）
```

集成测试会在 `%TEMP%` 下自建真实 Git 仓库和裸远端，跑完自动删除。

### 6. 代码地图（新增部分）

```
crates/rf-gitops/                与界面无关的 Git 逻辑（可单测）
  src/run.rs                     git 子进程（超时、取消、流式输出）
  src/status.rs                  状态解析
  src/rules.rs                   三处类型集解析/审计/写回
  src/size.rs                    体积扫描、缓存、历史残留清单
  src/ops.rs                     所有写操作的计划/执行/错误翻译
  tests/integration.rs           真实仓库端到端测试

crates/rf-app/src/git_panel_view.rs     Git 操作面板（六个页签）
crates/rf-app/src/git_size_view.rs      仓库体积窗口
crates/rf-app/src/git_ui.rs             同步菜单里的入口
crates/rf-app/src/i18n.rs               t!() / tf!() 与语言表
crates/rf-app/src/i18n_en.rs            英文表
crates/rf-app/locales/zh-Hans.json      中文表（FNV-1a 32 哈希为键）
```

### 7. 改功能时的约定

- **所有写操作必须先出 `Plan`**（完整命令 + 影响范围），由 UI 确认后再执行；不要在按钮回调里直接调 git。
- **新增界面文案必须走 `t!()` / `tf!()`**；新增条目要同时补英文/中文表，否则英文界面会显示原文。
  - 中文表键是文本的 FNV-1a 32（8 位十六进制），可在 `scripts/i18n_check.py` 的算法下复算。
- **不跑 `cargo fmt`**：上游代码不是 rustfmt 格式，格式化会让 diff 无法审阅。
- 新增 Git 行为时，优先在 `rf-gitops` 里加函数与集成测试，UI 只做展示与参数收集。

---

## 三、已知限制

- `rf-gitops` 生成的命令说明与错误建议仍是中文（与 git 自身 stderr 同级，属诊断信息）。
- 历史重写（历史残留 / 历史清理）会改变所有提交哈希，强推只给命令、不代执行。
- 原「历史与差异」的提交级差异视图已移除，文件差异仍在「状态」页。
