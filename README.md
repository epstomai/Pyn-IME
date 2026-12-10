# Pyn

一个以「少猜错」为目标的中文拼音输入法：Windows 平台、Rust 自研引擎、
n-gram 实时解码加小型神经网络重排。

当前处于第 5 期增强状态：在自研核心解码器（`2.21 亿`汉字 KN 三元模型 + 混合精度 `W8A8 AVX-VNNI + F32 w_down` 神经重排器 + 受护增量自学习 `IMEUSR01`）之上，已完成 **词库净化与重排对比微调、可选 CS/AI 术语开关、英文频次分层补全及 Windows TSF 双架构输入法外壳与配置界面（`ime-v5`）**：
- 双进程与双架构分离：**`ime_tsf_gNNNN.dll`**（`789.5 KiB`, x64）与 **`ime_tsf_x86_gNNNN.dll`**（`666.5 KiB`, x86 WOW64，兼容 32 位 QQ 与旧 Win32/CUAS 应用）作为轻量 COM 进程内文本服务，提供 **Vercel / Geist 极简黑白风格** DPI 自适应深浅色圆角悬浮候选框（支持**横排 / 竖排**布局、SDF 抗锯齿胶囊、Windows 11 原生 `DWMWA_BORDER_COLOR` 细边、现代中文字体自动优选 `MiSans` / `OPPO Sans 4.0` / `HarmonyOS Sans SC` / `Noto Sans SC` / `思源黑体` 等，以及默认 `Regular 400` 字重 + `Subtle` 极简微抬升边框高亮）、**代际版本化零重启热切换**（`install_tsf.py deploy` 自动递增代际并派生独立 CLSID/Profile/窗口类，通过 `InstallLayoutOrTip` 切换激活并卸载清理旧代际，已打开应用无需重启即可加载新版 DLL）、**首字母大写 `Shift+A–Z` 直接入窗组合**、**打字中途按 `Shift` 立即上屏当前英文并切英文（按使用频次分层排序的英文词表前缀补全，覆盖常用日常与开发/AI 术语）、空闲单击 `Shift` 切换中/英**（通过 TSF `PreserveKey(VK_SHIFT, TF_MOD_ON_KEYUP)` + `OnPreservedKey`/`OnTestKeyUp`/`OnKeyUp` 兼容 Windows 11 / Chromium / Electron）、**`Ctrl + .` 切换中/英文标点**（`中.` 状态直出半角英文符号且无需切出中文输入法）、**`Ctrl + Shift + .` 强制开启全角中文标点锁定**（`中。` 状态绕过智能英文符号与 `_` 半角回退，一律输出全角中文符号含 `【】`）、以及跨应用 32 字上下文读取；通过 `Low-IL + AppContainer` 兼容 Named Pipe `\\.\pipe\PynTSF_v1` 连接共享守护进程 **`ime-server.exe`**（`1022.0 KiB`），全系统仅加载一份约 180 MB 模型并统一安全自学习；
- 可选领域开关与配置界面 **`ime-settings.exe`**（`666.5 KiB`）：同样采用原生 Vercel / Geist 界面风格，提供实时预览舞台、主题/布局/高亮样式/字体/字号/首选字重/候选数量，以及输入行为与 **「CS / AI 术语优先」** 可选开关（默认关闭以保持日常词先验如 `xiecheng → 携程`，开启后即对 `协程`/`泛型`/`栈帧`/`算子`/`词元`/`显存`/`梯度`/`蒸馏` 等纯 CS/AI 术语精准置顶，命令行亦可用 `--cs-ai` 切换）；修改自动原子持久化至 `%LOCALAPPDATA%\Pyn\config.json` 并经 Named Pipe（`GetConfig` / `SetConfig` + `config_revision`）实时热同步到所有运行中的 `ime_tsf*.dll` 实例，部署时自动创建开始菜单快捷方式 `Pyn 设置`；
- Pure-CPU 极致延迟：`run_eval.py` 全量评测单次 `convert` 延迟 **`p50 1.15 ms`、`p95 2.70 ms`、`max 6.51 ms`**；实测 Named Pipe 40 次实时往返采样 **`p50 1.111 ms`、`p95 2.257 ms`、`max 2.885 ms`**；
- 在开启受护自学习下保持全部 `13` 个污染场景 **`0` 回归**、门禁干净通过 **`830 / 830`**（虚词 `0/355`、分段上屏 `0/423`、简拼尾字 `0/52`、优先级 `0/456`）、`general` `heldout` **`76.89%` / `CER 4.53%`**、`de_grammar` `heldout` **`92.86%`**、现代用字与正字法集 `modern_orthography` `heldout` **`97.30%`**（较 `ime-v4` `81.08%` 提升 `16.22` 个百分点）。

## 安装与卸载（Windows）

支持 Windows 10 / 11 64 位。从 [Releases](https://github.com/epstomai/Pyn-IME/releases/latest) 下载 `Pyn-<版本>-windows.zip`：

1. 把 zip **完整解压**到一个文件夹（不要在压缩包里直接双击）；
2. 双击 `install.cmd`，在弹出的提示里允许管理员权限（注册输入法要写系统注册表）；
3. 装好后按 `Win + 空格` 切换到 Pyn；已经打开的程序如果没出现 Pyn，重新打开即可。

- **默认输入法**：全新安装会把 Pyn 设为默认中文输入法，安装结束时会明确提示；可以在「设置 > 时间和语言 > 语言和区域」里修改，卸载时会恢复原来的默认输入法。升级不改动默认输入法。
- **安装出错**：全程写日志（`%TEMP%\pyn-install-<时间>.log`）；中途失败会自动撤销已做的改动（放回旧文件、恢复旧的注册状态），窗口停下来显示原因和日志位置，不会一闪而过。
- **只看不装**：`install.cmd -DryRun` 列出将要执行的每一步，不改动系统；`-Dir <目录>` 指定安装位置（默认 `C:\Program Files\Pyn`），`-Quiet` 无人值守安装（看退出码和日志）。
- **后台服务**：`ime-server.exe` 只以普通用户权限运行。安装程序不会用管理员身份启动它：第一次打字时由输入法自动拉起，之后每次登录自动启动。
- **ARM64 电脑**：Pyn 只有 x64 / x86 版本，在 x64 / x86 程序里能正常使用，在原生 ARM64 程序里用不了；Windows 10 ARM 版不能运行 x64 程序，无法安装。

### 升级

后台服务会定期检查 GitHub 上的正式版本，有新版时弹出更新提示（「Pyn 设置」的「关于」页可以手动检查更新，也可以关掉「自动检查更新」）；也可以手动下载新版安装包，再运行一次 `install.cmd`。升级保留学到的词和设置；正被程序占用的旧文件改名后在下次重启时自动删除，自动更新下载的安装包用完即删。

### 卸载

在「设置 > 应用 > 已安装的应用」里找到「Pyn 输入法」卸载，或者用开始菜单里的「卸载 Pyn」。卸载会结束后台服务、注销输入法、删除程序文件和快捷方式，并询问是否删除个人数据（`%LOCALAPPDATA%\Pyn`：学到的词、配置、日志），默认保留；静默卸载（`uninstall.cmd -Quiet`）也保留，要一并删除加 `-RemoveUserData`。卸载日志在 `%TEMP%\pyn-uninstall-<时间>.log`。

### 数据和日志

个人数据都在 `%LOCALAPPDATA%\Pyn`：`config.json`（设置）、`user_dict.tsv`（学到的词）、`custom_phrases.txt`（自定义短语）和 `server.log`（后台服务日志，超过 1 MB 滚动到 `server.log.1`，不记录输入的内容）。在「Pyn 设置」里清空词库前会先备份成 `user_dict.tsv.bak-<unix 秒>`；「关于」页可以直接打开日志和数据文件夹。安装 / 卸载日志在 `%TEMP%\pyn-install-<时间>.log` / `%TEMP%\pyn-uninstall-<时间>.log`。

### SmartScreen 和杀毒软件提示

Pyn 目前没有代码签名证书，新版本刚发布时 Windows 和杀毒软件可能把它当成“未知程序”：

- 解压前在 zip 上点右键 →「属性」→ 勾选「解除锁定」→「确定」，可以避开大部分拦截提示（安装程序也会对装好的文件去掉“来自网络”标记）；
- 出现「Windows 已保护你的电脑」时，点「更多信息」→「仍要运行」；
- 杀毒软件删除或隔离了文件（比如安装时报“无法加载组件”或提示缺文件）时，把解压目录和 `C:\Program Files\Pyn` 加入白名单（信任区 / 排除项），再运行一次 `install.cmd`；
- Windows 11 打开了「智能应用控制」时会直接阻止未签名的程序，Pyn 无法运行；
- 可以用 Release 里的 `SHA256SUMS.txt` 核对下载的文件：`Get-FileHash Pyn-<版本>-windows.zip`。

程序文件带版本信息（文件属性 →「详细信息」里能看到「Pyn 输入法」和版本号），在安全软件和任务管理器里更容易认出来。

## 输入功能

除了整句拼音输入，还有这些可选功能，都在「Pyn 设置」的「输入」页里开关：

- **模糊音**：按需开启 z/zh、c/ch、s/sh、n/l、f/h、r/l、an/ang、en/eng、in/ing、ian/iang、uan/uang；
- **拼音纠错**：按错相邻键或把字母顺序打反时也能出正确的字，默认关闭；
- **快捷输入**：`rq` / `sj` / `xq` 输入日期、时间、星期，`v` 加数字转成中文数字或金额大写，详见 [docs/quick-input.md](docs/quick-input.md)；
- **自定义短语**：用自己设的编码打出常用的话。点「编辑短语」会用记事本打开 `%LOCALAPPDATA%\Pyn\custom_phrases.txt`，每行写「文本、Tab、编码」（Rime `custom_phrase.txt` 格式，可以用 `$date` 等占位符），保存后就能用，写法见 [docs/quick-input.md](docs/quick-input.md)；
- **按键习惯**：单击 Shift 切换中英文，可以只用左 Shift 或只用右 Shift；可以用 `;` `'` 选第 2、3 个候选（打开后 `'` 不再用来分隔拼音），用 `,` `.` 翻页。

### 「Pyn 设置」

在开始菜单里打开「Pyn 设置」，改动自动保存、马上生效。一共四页：

- **外观**：候选窗主题（自动 / 深色 / 浅色）、横排或竖排、首选高亮样式、字体、字号、字重、每页候选数和主题色，效果在实时预览里直接看到；
- **输入**：标点、中英文切换、选词与翻页、计算机和 AI 术语优先，以及上面的模糊音、拼音纠错、快捷输入和自定义短语；
- **词库**：「使用已学词」「暂停记录新词」两个开关；学到的词可以按词或拼音搜索、删除，可以导入 / 导出，也可以清空（清空前自动备份）；
- **关于**：后台服务状态（没在运行时可以点「启动服务」）、打开服务日志、打开数据文件夹，检查更新。

## 目录

| 路径 | 内容 |
|---|---|
| `crates/ime-core` | 零依赖纯 Rust 引擎核心（无分支查表、DAG + arena Beam Search、混合精度 `IMERER01` AVX2/AVX-VNNI + Prefix KV 缓存重排、`IMEUSR01` 受护用户自学习） |
| `crates/ime-ipc` | 长度前缀 JSON IPC 协议（含 `GetConfig`/`SetConfig` 热同步）、配置模型 `config.rs`、Win32 Named Pipe 传输层、频次分层英文前缀补全与状态机 `SessionController` |
| `crates/ime-server` | Windows 单实例本地推理、共享自学习与配置同步守护进程（`ime-server.exe`，原子持久化 `%LOCALAPPDATA%\Pyn\user_dict.tsv` 与 `config.json`） |
| `crates/ime-tsf` | Windows TSF x64/x86 双架构 COM 进程内 DLL（`ITfTextInputProcessorEx`、`ITfCompartmentEventSink` 双向同步与 DPI 自适应横排/竖排 GDI 悬浮候选窗） |
| `crates/ime-settings` | 原生 Win32 DPI 自适应 Vercel/Geist 风格 GUI 设置程序（`ime-settings.exe`，外观 / 输入 / 词库 / 关于四页：1:1 候选窗实时预览、现代字体选择、输入选项与热生效配置下发、已学词管理、服务状态与更新） |
| `crates/ime-train` | 离线训练工具：导入万象词库、错词过滤表（`--ban-words`）与补充词典（`--extra-dict`）及清洗语料，训练并导出 `models/ime_model.bin` |
| `crates/ime-cli` | 命令行前端：`--jsonl` / `--interactive` 交互试打，支持 `--reranker`、`--cs-ai`、`--user-dict`、`--no-learn` 与 `:learn` / `:commit` |
| `data/curated` | 人工审核的错词屏蔽表（`typo_banlist.txt`）、现代高频/CS 补词表（`modern_extra.tsv`）、可选 CS/AI 提权表（`cs_ai_boost.tsv`）与错字最小对（`confusable_pairs.tsv`） |
| `tools/windows` | Windows TSF x64/x86 双架构部署、代际版本化零重启热切换、ACL 授权与 `System32`/`SysWOW64` `regsvr32` 注册/卸载脚本（`install_tsf.py`，开发用）；`release/` 是发布包里的安装 / 卸载脚本（`install.ps1` / `uninstall.ps1` 及同名 `.cmd`） |
| `crates/ime-android` | Android JNI 引擎封装（`libpyn_ime.so`，arm64 NEON / `sdot` 重排内核，连续按键延迟解码） |
| `android` | Android 26 键输入法 App（`com.pyn.ime`，后台引擎线程、候选栏 / 全屏候选、上滑数字符号） |
| `tools/android` | 精简模型生成、`cargo ndk` 构建与 APK 安装脚本（`build_install.py`） |
| `tools/release` | GitHub 发布包打包脚本（`package_release.py`：Windows zip + Android APK）、模型拉取（`fetch_models.py`）与发版 tag 校验（`next_version.py`） |
| `tools/train` | 开放语料清洗脚本、`curate_lexicon.py` 词表净化及神经重排两阶段 GPU 训练脚本（`prepare_corpus.py` / `train_reranker.py` / `finetune_reranker_s2.py`） |
| `tools/evalkit` | 评测集构建脚本、评测器、Rime 基线适配与 `check_cs_domain.py` 领域 A/B 检查 |
| `eval/src` | 手写的评测源文件 |
| `eval/sets` | 生成的评测集 |
| `docs/eval-protocol.md` | 评测协议、用例格式与指标 |
| `docs/data-sources.md` | 词库与训练语料来源、许可证及零泄漏清洗说明 |
| `docs/baseline.md` | Rime 基线与自研引擎实测对比（含 CPU 混合精度优化与双架构进展） |
| `docs/windows-tsf.md` | Windows TSF 外壳架构、快捷键、AppContainer/WOW64 兼容与安装排障指南 |
| `.external/` | 下载的第三方引擎、模型与语料，不入库 |
| `models/` | 本地训练生成的二进制语言模型与重排权重，不入库 |

## 环境与使用

```
python -m venv .venv
.venv/Scripts/python -m pip install pypinyin opencc-python-reimplemented jieba pyarrow numpy torch
.venv/Scripts/python tools/train/prepare_corpus.py
.venv/Scripts/python tools/train/curate_lexicon.py
cargo build --release
target/release/ime-train.exe --dicts .external/wanxiang/dicts --allowed-chars .external/corpora/allowed_chars.txt --ban-words data/curated/typo_banlist.txt --extra-dict data/curated/modern_extra.tsv --lexicon .external/corpora/lexicon_words_v2.txt --corpus .external/corpora/clean_lccc.txt --corpus .external/corpora/clean_fineweb.txt --corpus .external/corpora/clean_fineweb_train.txt --out models/ime_model.bin --max-bigrams 7000000 --max-trigrams 7000000 --shards 8
.venv/Scripts/python tools/train/train_reranker.py --steps 23356 --out models/reranker_s1.bin
.venv/Scripts/python tools/train/finetune_reranker_s2.py --stage1 models/reranker_s1.bin --out models/reranker.bin --steps 2000
```

试打、评测与 Windows TSF x64/x86 双架构系统安装（管理员终端）：

```
target/release/ime-cli.exe --interactive --model models/ime_model.bin --reranker models/reranker.bin --user-dict models/user_dict.tsv
.venv/Scripts/python tools/evalkit/run_eval.py --engine cmd --cmd "target/release/ime-cli.exe --jsonl --model models/ime_model.bin --reranker models/reranker.bin" --name ime-v5
.venv/Scripts/python tools/evalkit/run_eval.py --engine cmd --cmd "target/release/ime-cli.exe --jsonl --model models/ime_model.bin --reranker models/reranker.bin" --suites modern_orthography --name ime-v5-mod
.venv/Scripts/python tools/evalkit/check_cs_domain.py

# 构建 32 位 WOW64 + 64 位 TSF 产物（首次需安装 i686 目标）
rustup target add i686-pc-windows-msvc
cargo build --release
cargo build -p ime-tsf --release --target i686-pc-windows-msvc

# 部署并双架构注册 Windows TSF 输入法（详见 docs/windows-tsf.md）
.venv/Scripts/python tools/windows/install_tsf.py deploy
.venv/Scripts/python tools/windows/install_tsf.py register
.venv/Scripts/python tools/windows/install_tsf.py status
.venv/Scripts/python tools/windows/install_tsf.py settings
# 卸载：.venv/Scripts/python tools/windows/install_tsf.py unregister
# 后台服务只以普通权限运行：在管理员终端里部署后，激活时拉起的服务会被结束，下次打字时由输入法重新拉起；
# install_tsf.py start 只能在普通（非管理员）终端里用
```

## 移动端精简模型

Android 版不打包 173 MB 的全量模型，而是由 `ime-slim` 从全量模型离线生成 `models/ime_model_mobile.bin`（`IMEMOD02`，约 48 MB），APK 内仍以 `ime_model.bin` 名义分发：

- **相对熵（Stolcke）剪枝**：二元 / 三元各保留 250 万（全量各 700 万），按删除代价最小的顺序裁剪，回退权重随剪枝同步重算；
- **虚词 / 句尾保护**：预测 `</s>` 或受保护虚词（`的/地/得/了/着/过/吗/呢/吧/啊/呀/啦/嘛/哦/么`）的 n-gram 删除代价 ×5，守住语气词与结构助词门禁；
- **8 位码本量化**：二元 / 三元概率与回退权重以 256 级 Lloyd-Max 码本存盘（精确 0 值单独编码），加载时还原为 `f32`，解码热路径与桌面端不变。

与全量模型对比（同一 `reranker.bin`）：`general` heldout `76.89%`（持平）、`function_words` all `93.87%`（全量 `93.31%`）、`incremental` all `91.99%`（全量 `91.88%`），全部门禁 `0` 失败、污染基线 `830 / 830`、`13` 个场景 `0` 回归。真机（arm64）冷加载约 `0.17 s`，Native Heap 约 `104 MB`（全量 `208 MB`），APK `57.6 MB`（原 `182 MB`）。

```
cargo build --release -p ime-train --bin ime-slim
target/release/ime-slim.exe --in models/ime_model.bin --out models/ime_model_mobile.bin --max-bigrams 2.5M --max-trigrams 2.5M --protect-weight 5
# 或直接：.venv/Scripts/python tools/android/build_install.py --install（全量模型更新后自动重新生成）
```

## 发布包

```bash
# 生成 dist/Pyn-<版本>-windows.zip、dist/Pyn-<版本>-android-arm64.apk 与 SHA256SUMS.txt
.venv/Scripts/python tools/release/package_release.py
```

- **Windows**：TSF（x64 + x86）、`ime-server`、`ime-settings` 以静态 CRT 链接（无需 VC++ 运行库），构建于独立的 `target/dist`，并带版本信息资源（产品名「Pyn 输入法」，版本号取自 `--version`，即 `PYN_RELEASE_VERSION`）；压缩包附带 `install.cmd` / `uninstall.cmd`（`tools/windows/release/`），无需 Python，安装流程见上文「安装与卸载」：自动请求管理员权限，注册输入法、AppContainer 授权、登录自启、开始菜单「Pyn 设置」「卸载 Pyn」和「应用和功能」卸载项，失败自动回滚；
- **Android**：非 debuggable 的 release APK（arm64-v8a，内置精简模型），签名密钥取自 `PYN_KEYSTORE` / `PYN_KEYSTORE_PASS` / `PYN_KEY_ALIAS` / `PYN_KEY_PASS`，未设置时使用本机 Android debug 密钥（可直接覆盖 `build_install.py` 安装的开发版）；
- **GitHub Actions**（[.github/workflows/release.yml](.github/workflows/release.yml)），**只在推送 tag 时发布正式版**：
  - 推送 `main`（或在 Actions 里手动运行）：只构建、跑 `cargo test`，并把 Windows zip 和 Android APK 上传为 workflow artifacts（保留 14 天），**不创建 Release、不改版本号**。这些构建的版本号是 `Cargo.toml` 版本加 `+dev.<运行序号>`（如 `0.3.0+dev.57`），自动更新把它当作同一版本看待；
  - 推送 `vX.Y.Z` tag：用 tag 里的版本号构建（写进程序的版本信息和自动更新比较用的版本），tag 必须是 `vX.Y.Z` 格式并且比已有的 Release / tag 都新；测试和构建都通过后创建 latest Release，上传 Windows zip、Android APK 和 `SHA256SUMS.txt`。已安装的 Pyn 只会收到这些正式版的更新提示；
  - 发版：先把 `Cargo.toml` 的 `[workspace.package] version` 改成要发的版本（和 tag 不一致时 workflow 会给出警告），提交后 `git tag v0.3.0 && git push origin v0.3.0`。`python tools/release/next_version.py --repo epstomai/Pyn-IME` 会给出建议的下一个版本号；
  - 模型文件由 [tools/release/fetch_models.py](tools/release/fetch_models.py) 自动拉取（优先使用 `models-latest` Release、仓库变量 `PYN_MODELS_TAG` 或最新正式 Release 中的模型；若重新训练模型，只需将 `ime_model.bin` 与 `reranker.bin` 上传到 `models-latest` Release 即可）；
  - 如需长期一致的 Android APK 覆盖安装签名，可在仓库 Settings → Secrets and variables → Actions 中配置 `PYN_KEYSTORE_BASE64`、`PYN_KEYSTORE_PASS`、`PYN_KEY_ALIAS` 与 `PYN_KEY_PASS`。

## 数据来源与许可

- 词库、训练语料与评测集隔离规则详见 [docs/data-sources.md](docs/data-sources.md)。
- `eval/sets/general.jsonl` 的句子取自 [Tatoeba](https://tatoeba.org)（CC BY 2.0 FR），仅用于评测，严禁进入训练语料。
- librime（BSD-3-Clause）与万象拼音配置（CC BY 4.0）只作为对比基线运行，不随本项目分发。
