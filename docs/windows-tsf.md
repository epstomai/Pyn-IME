# Windows TSF 输入法外壳架构与安装指南（`ime-v5`）

本文档说明 Pyn 第 5 期 Windows Text Services Framework（TSF）输入法集成的架构设计、安全边界、按键交互及部署排障方法。

## 1. 双进程分离架构

为保证全系统（含多进程桌面应用与 UWP/AppContainer 应用）共享一份 ~188 MB 模型、统一安全自学习状态，并使核心 crate [ime-core](../crates/ime-core/Cargo.toml) 保持零依赖，TSF 外壳采用瘦客户端 + 本地守护服务架构：

```text
[目标应用 (记事本 / VS Code / Terminal / Edge / QQ)]       [配置界面 ime-settings.exe (452.0 KiB)]
        │  COM In-Process (ITfTextInputProcessorEx)                 │
        ▼                                                           │ GetConfig / SetConfig
[ime_tsf.dll / ime_tsf_x86.dll]                                      │ (实时推送 + 修订号同步)
        │  轻量 TSF 外壳 + Vercel/Geist 横排/竖排悬浮候选窗           │
        └──────────────────────┬────────────────────────────────────┘
                               │ Win32 Named Pipe (\\.\pipe\PynTSF_v2_s<会话ID>_<用户SID哈希>)
                               │ 长度前缀 JSON 帧 (u32 LE + UTF-8)
                               ▼
                      [ime-server.exe (878.0 KiB)]
                               │ 每用户每会话单实例 (Local\PynServerMutex_<管道名末段>)
                               │ 共享 Arc<Model> + Option<Arc<Reranker>> + UserMemory + ImeConfig
                               ▼
    [%LOCALAPPDATA%\Pyn\user_dict.tsv  &  config.json]  <-- MoveFileExW 原子落盘
```

- **实测 Named Pipe 端到端延迟**（`ime-server.exe` 挂载 `181.1 MB` KN 三元模型 + 混合精度 `AVX-VNNI + F32 w_down` 神经重排器，40 轮冷启动与连续击键实时查询）：**p50 `1.111 ms`、p95 `2.257 ms`、max `2.885 ms`**（较初期 Phase 5 基准 `p50 2.74 ms / p95 4.21 ms / max 4.90 ms` 延迟减半以上）。
- **管道按用户和会话区分**：管道名 `\\.\pipe\PynTSF_v2_s<会话ID>_<用户SID 的 FNV-1a 哈希，16 位十六进制>`（`ime_ipc::pipe::user_pipe_name()`），同一台电脑上不同用户、不同远程桌面会话各用各的服务；服务仍同时监听旧名 `\\.\pipe\PynTSF_v1`，供同一会话里还加载着旧版 DLL、尚未重启的程序使用。互斥体 `Local\PynServerMutex_<管道名末段>`。服务日志 `%LOCALAPPDATA%\Pyn\server.log`（不记录打字内容）；清空学习词库前自动备份为 `user_dict.tsv.bak-<unix 秒>`。
- **连接不卡打字**（[server_link.rs](../crates/ime-tsf/src/server_link.rs)）：
  - 每个请求都有超时：打字路径（`Convert` / `SuggestEnglish` / `Commit` / `Undo` / `ResetSession` / `Ping`）400 ms，设置、词库和服务控制 1.5 s。超时或出错就丢掉这条连接（出过错的管道连接不能再用），下次请求重新连接；一次超时不改变状态，连续两次超时才算服务无响应（转为「未连接」）。
  - 连不上时不等：没有服务就在后台启动 `ime-server.exe`，不等它起来，这期间按键按离线处理（候选只有原始拼音）；之后按键时按 0.5 s → 1 s → 2 s → 4 s → 5 s（封顶）退避重连，所有管道实例都忙时最多等 30 ms。启动服务也有退避（3 s 起，翻倍到 30 s），避免反复拉起一个一启动就退出的服务。
  - 管理员（UAC 提升）程序、AppContainer（商店 / UWP）和低完整性沙箱里不启动服务（服务会拒绝，DLL 也不再重试），候选窗标「服务未运行」，托盘提示「服务未运行，在普通程序里打字即可启动」。
  - 三种状态：已连接；正在加载（服务在，但模型没加载完：`Pong.model_loaded = false` 或收到 `ERR_MODEL_LOADING`，也包括 `Undo` 和词库操作）；未连接。不是「已连接」时候选窗右侧显示「正在加载…」或「服务未连接」小标记，托盘提示同步；候选窗显示期间每秒检查一次，恢复后自动重新转换当前拼音，标记消失。
  - 宿主界面线程上的非打字请求也有上限：焦点切换和托盘菜单同步配置只在「已连接」时进行，超时 400 ms；托盘菜单弹出前的状态刷新、「暂停学习」各自共用约 0.9 s 的时间预算（连接、探测都算在内）。「重启服务」整个放在后台线程里做，界面线程不等待。
  - 启动服务（以及从托盘打开设置程序）直接用 `CreateProcessW`：不继承宿主的任何句柄（终端 / IDE 不会因为管道没关而一直等待），当前目录设为程序所在文件夹（不占用宿主的当前目录，U 盘可以正常弹出）；进程和线程句柄随即关闭。服务仍先带 `CREATE_BREAKAWAY_FROM_JOB` 启动，被拒绝时去掉它再试。

## 2. COM 身份、双架构注册、AppContainer/CUAS 兼容与 Loader Lock 安全

| 项目 | 标识 / 策略 |
|---|---|
| `CLSID_PYN_TIP` | 固定稳定 CLSID `{A94E2C1B-7D3F-4E8A-9B12-6C5F8A3D0101}`（对应 `ime_tsf.dll` / `ime_tsf_x86.dll`）；仅显式传入 `--hotswap-clsid` 时派生临时代际 `{A94E2C1B-7D3F-4E8A-9B20-6C5F8A3DNNNN}` |
| `GUID_PYN_PROFILE` | 固定稳定 `{A94E2C1B-7D3F-4E8A-9B12-6C5F8A3D0102}`；显式 `--hotswap-clsid` 时派生 `{A94E2C1B-7D3F-4E8A-9B21-6C5F8A3DNNNN}` |
| `GUID_DISPLAY_ATTR_INPUT` | 固定稳定 `{A94E2C1B-7D3F-4E8A-9B12-6C5F8A3D0103}`；显式 `--hotswap-clsid` 时派生 `{A94E2C1B-7D3F-4E8A-9B22-6C5F8A3DNNNN}`（热键与窗口类同理） |
| 稳定 CLSID 原地安全更新 | 默认 `install_tsf.py deploy` 保持固定稳定 CLSID（不换代、不删旧 CLSID），通过 SHA-256 比对跳过未变更的 TSF/COM 操作；若 TSF DLL 有更新则通过“旧文件改名 `.old.*` + `MOVEFILE_DELAY_UNTIL_REBOOT`”原地替换，确保长期驻留的 Chrome/Electron 进程不再因旧 CLSID 被卸载而掉进“已禁用 IME（×）”（开发调试需强制递增 CLSID 时可显式传 `--hotswap-clsid`） |
| 语言标识 / 名称 | `0x0804` (`zh-CN`) / `Pyn 拼音` |
| 注册类别（7 项） | `GUID_TFCAT_TIP_KEYBOARD`、`IMMERSIVESUPPORT`、`SYSTRAYSUPPORT`、`SECUREMODE`、`COMLESS`、`INPUTMODECOMPARTMENT`、`DISPLAYATTRIBUTEPROVIDER`。不再注册 `UIELEMENTENABLED`：它声明支持 `ITfUIElement`（由应用自己画候选），Pyn 并没有实现，全屏游戏等应用因此看不到候选。重新注册（`DllRegisterServer`）和反注册时都会删掉旧版本留下的这一项 |
| 默认中文输入法交接 | `regsvr32 /n /i:activate ime_tsf.dll` 把 Pyn 设为 zh-CN 默认输入法之前，把原来的默认（`ITfInputProcessorProfiles::GetDefaultLanguageProfile`，以及 `HKCU\Software\Microsoft\CTF\Assemblies\0x00000804\{34745C63-B2F0-4784-8B67-5E12C8701A31}` 的 `Default` / `Profile` / `KeyboardLayout`）记到 `HKCU\Software\Pyn\Setup` 的 `PrevDefaultClsid`、`PrevDefaultProfile`（`REG_SZ`，带花括号的 GUID）和 `PrevDefaultHkl`（`REG_DWORD`）；当前默认已经是 Pyn（任一代际）时不覆盖已有记录。`regsvr32 /u /n /i:restore-default ime_tsf.dll`（即 `DllInstall(FALSE, L"restore-default")`，卸载和安装回滚时调用）：默认仍是 Pyn、且原来的输入法或键盘布局仍已安装并启用时才恢复（输入法用 `SetDefaultLanguageProfile`，键盘布局写回上面的 CTF 默认值），然后删除记录；用户期间自己改过默认则不动默认、只删记录；任何情况都返回 `S_OK`，不阻断卸载。直接 `regsvr32 /u` 时 `DllUnregisterServer` 也会兜底恢复（仅当默认是这个 DLL 的 CLSID）。以管理员身份卸载时操作的是当前账户的 HKCU，换另一个管理员账户卸载恢复不到原用户（已知限制） |
| 候选窗 DPI | 按宿主线程的 DPI 感知方式绘制：每显示器感知（Per-Monitor）的程序按候选窗所在显示器的有效 DPI（`GetDpiForMonitor`）缩放，跨显示器移动时处理 `WM_DPICHANGED`；系统感知的程序用系统 DPI；不感知 DPI 的程序按 96 DPI 绘制、由系统拉伸 |
| 双架构 COM / WOW64 | 先以 `SysWOW64\regsvr32.exe` 注册 `ime_tsf_x86.dll` 写入 `WOW6432Node\...\CLSID`，再以 `System32\regsvr32.exe` 注册 `ime_tsf.dll`；兼容 32 位 QQ 与旧 Win32/CUAS 应用 |
| Named Pipe SDDL | 新管道：`D:(A;;GA;;;<当前用户 SID>)(A;;GA;;;SY)(A;;0x120083;;;AC)S:(ML;;NW;;;LW)`（只有本用户、SYSTEM、AppContainer 与低完整性客户端能连）；旧名 `PynTSF_v1` 沿用原来的 `D:(A;;GA;;;BA)(A;;GA;;;SY)(A;;GA;;;AU)(A;;GRGW;;;AC)S:(ML;;NW;;;LW)`。细节见 [pipe.rs](../crates/ime-ipc/src/pipe.rs) |
| 安装目录 ACL | `icacls <dir> /grant "*S-1-15-2-1:(OI)(CI)(RX)" /T /Q`（授予 `ALL APPLICATION PACKAGES` 读取与加载 `ime_tsf*.dll` 权限） |
| 导出符号封装 | 通过 `ime_tsf.def` 将 `DllCanUnloadNow` / `DllGetClassObject` / `DllInstall` / `DllRegisterServer` / `DllUnregisterServer` 标记为 `PRIVATE`（x86 stdcall 亦保持无修饰精确导出） |
| panic 隔离 | 按键回调（`OnTestKeyDown` / `OnKeyDown` / `OnTestKeyUp` / `OnKeyUp` / `OnPreservedKey`）、两个 `OnSetFocus`、compartment 的 `OnChange`、候选窗窗口过程和托盘图标点击（含右键菜单命令）都包在 `catch_unwind` 里：Rust panic 不会穿过 `extern "system"` 让宿主进程直接终止。出错时按键放行给应用、窗口消息交给 `DefWindowProcW`，调试日志只记出错位置（不记 panic 内容，以免带出用户输入） |
| `DllMain` 约束 | `DLL_PROCESS_ATTACH` 仅保存 `HINSTANCE`，严禁初始化 COM、创建窗口、启动子进程或连接 Named Pipe |
| EditSession 与光标兼容 | 读上文使用 `TF_ES_READ`；同步锁失败时自动回退 `TF_ES_ASYNCDONTCARE`；无现有组合时以瞬时组合包裹提交以兼容 CUAS/QQ/Electron；TSF `GetTextExt` 缺失时回退 `GetGUIThreadInfo` + `ClientToScreen` |

## 3. 按键与交互映射（`SessionController` 与 `Shift` 上屏切英文）

状态机实现在无 Win32 依赖的 [session.rs](../crates/ime-ipc/src/session.rs) 与英文前缀补全模块 [english.rs](../crates/ime-ipc/src/english.rs)：

| 场景 | 按键 | 行为说明 |
|---|---|---|
| 空闲（中文模式） | `a–z` | 启动拼音组合并读取光标前最多 `32` 字上文发起转换；输入框通过 `GUID_PROP_INPUTSCOPE` 声明密码 / PIN / 隐私（`IS_PASSWORD`、`IS_NUMERIC_PASSWORD`、`IS_NUMERIC_PIN`、`IS_ALPHANUMERIC_PIN`、`IS_PRIVATE`，如浏览器隐私窗口）时不读取上文、不记录学习、不触发退格 `Undo` |
| 空闲（中文模式） | `Shift+A–Z`（`CapsLock` 关闭时） | 从首个大写字母直接进入输入法英文组合（如 `NiloToon` 完整保留在候选栏内，`Space`/`Enter` 上屏后仍保持中文模式，`Backspace` 删空自动退出，不误切中英；按 `Shift` 可立即将已输入英文上屏并切为英文模式） |
| 空闲（中文模式） | `, . ? ! ; : ( ) [ ] < > \ " ' ^ _` | 当处于中文标点模式（默认，`，。`）时自动根据上下文切换中英文符号：开启**「`_` 直接输出英文下划线」**（默认）时 `Shift + -` 直出半角 `_`；开启**「智能英文符号」**（默认）时，数字/英文字母/路径符/空格或行首后按 `.` 自动出英文 `.`，数字或英文标识后按 `:`、`^`、`<`、`>`、`[`、`]`、`'` 自动出半角（如 `3.14`、`12:30`、`Vec<T>`、`arr[0]`、`don't`），紧跟汉字、中文右括号或行首/中文后按 `[`/`]`/`。`/`：` 等正常输出中文全角标点 `【】`、`。`、`：`、`《》`、`‘’`；按 **`Ctrl + .`** 切为英文标点（`,.`）后全部直出半角英文符号（无需切换英文键盘）；按 **`Ctrl + Shift + .`** 开启**强制中文标点锁定**（徽章 `中。`）后绕过所有智能英文/下划线半角回退，一律输出全角中文符号 |
| 任意时刻（空闲 / 组合中） | **`Ctrl + .`**（`PreserveKey(VK_OEM_PERIOD, TF_MOD_CONTROL)` + 键sink回退去重） | 切换「中文标点（`，。` / 徽章 `中`） ↔ 英文标点（`,.` / 徽章 `中.`）」并同步 `TF_CONVERSIONMODE_SYMBOL`；保持中文打字模式不变，组合中途输入标点时自动提交「候选词 + 对应标点」 |
| 任意时刻（空闲 / 组合中） | **`Ctrl + Shift + .`**（`PreserveKey(VK_OEM_PERIOD, TF_MOD_CONTROL | TF_MOD_SHIFT)` + 键sink回退去重） | 切换**「强制中文标点锁定」**（开启时浮标 `全，。` / 徽章 `中。`，同时确保处于中文标点模式；关闭时恢复常规中文标点 `，。` / 徽章 `中`）：开启后绕过「智能英文符号」与「`_` 半角」，无论前后文或英文连打均强制输出全角中文标点（包含 `【】`、`——`、`。`、`：`、`《》`、`‘’` 等）；已做组合键保护，松开 `Shift` 不会误切中英文 |
| 空闲 | 单击 `Shift`（`PreserveKey(VK_SHIFT, TF_MOD_ON_KEYUP)` -> `OnPreservedKey` + `OnTestKeyUp`/`OnKeyUp` + 丢 `KeyUp` 恢复）或点击任务栏托盘 `中`/`英` 图标 | 在 Windows 11 / Chromium / Electron / QQ 中可靠切换「中 ↔ 英」模式，通过 `ITfCompartmentEventSink` 与任务栏 **`GUID_LBI_INPUTMODE`** 托盘模式图标（DPI 自适应深浅色 `中` / `英` 图标，中文+英文标点时右下角带细点提示）双向实时同步，光标处弹出 850 ms `中` / `英` 状态浮标；带组合键（如 `Shift+N`/`Shift+(`/`Ctrl+Shift`）与长按 repeat 保护；按住 `Shift` 超过约 500 ms、或按住期间按过鼠标（如 Shift+单击选文字），松开时不切换；设置项 `shift_toggle_key` 可改为只认左 `Shift` 或只认右 `Shift`（按扫描码区分） |
| 空闲（刚上屏中文候选后） | `Backspace` | 键事件放行让宿主应用删除误选文字；只有上屏后 5 秒内、其间没按别的键、没点鼠标、没切换焦点，并且光标前仍紧挨着刚上屏的文字（没有选中内容）时，才向 `ime-server` 发送 `Undo` 撤销这次学习并触发惩罚门槛 |
| 组合态（中文模式下中途切英文） | 单击 `Shift`（`OnPreservedKey` + `OnTestKeyUp`/`OnKeyUp` + 丢 `KeyUp` 恢复） | **立即把当前输入的原始英文编码上屏到输入框，并切换为英文模式**（不写入中文自学习，隐藏候选窗并弹出 `英` 浮标），后续按键直出英文；带组合键与长按 repeat 保护 |
| 组合态（大写驼峰 / 符号 / 小键盘 / CapsLock） | `Shift+A–Z` / `CapsLock A–Z` / `0` / `/` / `RawChar` 符号与小键盘键 | `UpperChar`（如 `NiloToon` 途中按 `Shift+T`）追加进当前编码并临时展示英文候选，退格删回纯小写立即恢复中文（不再放行造成前插错位）；`CapsLock` 字母与 `0`、`/`、`RawChar` 同步提交「已输入编码+符号」结束组合且不锁定英文模式；例外：中文组合有覆盖全部拼音的中文候选时，`~` / `#` 提交「候选 + 符号」（如 `haode~` → `好的~`、`#huati#` → `#话题#`），`@`、`` ` ``、`{}`、`$` 等仍原样提交已输入字母（邮箱名、Markdown 与代码） |
| 组合态 | `a–z` / `'` / `Backspace` | 追加拼音（或英文字符）/ 音节分隔符 `'` / 回退编码；退格总是撤销最近一步：锁定词段之后又输入了字母时先逐个删这些字母，删回锁定时的状态后再按退格才撤销该词段并恢复对应拼音；没有锁定时退删字母直至取消组合 |
| 组合态 | `Space` / `1–9` | 提交高亮候选或本页第 1–9 项：若选中的是**前缀词或首音节单字**，则原地**分段锁定**已选汉字并将剩余拼音交给后续解码，直到全部拼音消费完一次性合并上屏并记入完整整词自学习；英文组合态直接提交且不写入中文学习。英文 / 纯 ASCII 组合中数字**不作选词键**，而是提交「已输入编码 + 数字」（`Win32`、`Win10`、`Sha256` 原样输入，后续数字直通），英文补全用方向键 / `Tab` 移动高亮后按 `Space` 选取 |
| 组合态（多字拆选提效） | `[` / `]` | **以词定字**：中文组合态下按 `[` 取当前高亮词的首字并锁定首音节，按 `]` 取当前高亮词的尾字并锁定该词跨度（剩余拼音继续选词；英文组合态直出 `[` / `]`；空闲中文模式下映射为 `【` / `】`） |
| 组合态（多字拆选提效） | `Tab` | 在「完整级联视图（精简整句 + 前缀词 + 首音节单字）」与「首音节单字快选视图（页码标记 `字 1/N`）」之间一键切换；选中锁定或继续打字自动复位 |
| 组合态 | `Enter` / `Escape` | `Enter` 提交「已锁定汉字 + 剩余原始编码」（不记录中文学习；无锁定段时，可学习的 ≥5 字母原码如 `kubernetes`、`xianlong` 会按英文词学习，连续两次后出现在候选第一页但不抢首选）；`Escape` 清空全部锁定段与组合并关闭候选窗 |
| 组合态（横排候选窗） | `Left` / `Right` / `Up` / `Down` / `-` / `=` / `PageUp` / `PageDown` | 高亮光标移动或按页翻页（每页 `3–9` 项，默认 `5` 项）。横排时每页还按候选窗所在显示器工作区的宽度排版（不再有 960 px 上限）：放不下的候选移到下一页，页数随之变化；数字键、`Space` 和鼠标只能选当前页显示出来的候选 |
| 组合态 | 中文可映射标点（如 `, . ? !`）与连字符 `_` / `.` / `:` | 在首字母大写英文组合内按 `_` / `.` / `:` / `/` / `-`、在中文小写编码中按 `_`、或在无全长中文候选的非拼音编码（如 `config`、`git`）后按 `.` / `:` 时，均**无缝转入英文组合继续连打**（如一口气输入 `Input_Engine`、`README.md`、`user_dict`、`config.json`，退格删回纯小写立即恢复中文）；其余中文组合按标点自动上屏「当前高亮候选 + 标点」并仅学习纯汉字 |
| 组合 / 空闲 | `Ctrl+*` / `Alt+*` / `Win+*` / 空闲 `CapsLock A–Z` | 除本表列出的 `Ctrl + .`、`Ctrl + Shift + .` 和组合态 `Ctrl + Del` 外不拦截，直通宿主应用（`CapsLock` 空闲直接直出英文，组合态安全顺序提交） |
| 组合态 | **`Ctrl + Del`** | 删除高亮候选的学习记录（`ForgetUserWord`）：是学来的词就删除、立即重新转换并提示「已删除学习记录」；不是学来的提示「这个词不是学来的」；服务正在加载或未连接时提示相应原因。提示短暂盖住候选列表，随后列表恢复 |
| 组合态 → 空闲 | 长按 `Backspace` | 退格删空拼音后，同一次长按的自动重复全部吞掉，直到松开 `Backspace`，不会接着删掉输入框里原有的文字；松开后再按照常删除 |
| 组合态（候选窗） | 鼠标 | 单击候选等同按对应数字键（包括分段锁定的部分上屏），按下和松开须在同一个候选上；滚轮翻页（向下 = 下一页）；悬停高亮；候选窗不抢焦点（`WM_MOUSEACTIVATE` → `MA_NOACTIVATE`） |
| 组合态（可选） | `;` / `'` | 设置项 `semicolon_quote_select` 开启时，中文组合中 `;` 选本页第 2 个、`'`（不带 `Shift`）选第 3 个候选；英文组合不受影响 |
| 组合态（可选） | `,` / `.` | 设置项 `comma_period_paging` 开启时，中文组合中 `,` 上一页、`.` 下一页；英文组合或候选全是英文时仍按原规则处理（如 `config.json` 连打） |
| 空闲 → 组合态 | `v` + 数字 | **v 模式**：`v` 后面的数字（可带一个 `.`，小键盘数字也算）是输入而不是选词，如 `v3.14`、`v2024`，由服务给出数字读法、大写金额等快捷候选；`Space` 上屏高亮候选（这类候选不写入学习），`Enter` 上屏原文 `v3.14`；`very`、`video`、`vip1`、`v.s.` 等英文输入不受影响 |
| 空闲（中文标点） | `"` / `'` | 中文引号按光标前一个字符决定开合：行首、空白、左括号或左引号、`：`、`:`、`、` 之后是左引号 `“` / `‘`；紧跟同一种左引号时是右引号（`""` 得到 `“”`）；其余位置是右引号 |
| 空闲（中文标点） | 数字后的 `,` / `.` | 开启「智能英文符号」时，数字后按 `,` 输出半角 `,`（千分位 `1,000`），按 `.` 输出半角 `.`（`3.14`）；强制中文标点锁定时仍为全角 |
| 输入法被关闭（`GUID_COMPARTMENT_KEYBOARD_OPENCLOSE` = 0） | 任意键 | 应用主动关闭输入法、或系统的输入法开关热键把 Pyn 关掉时：组合中已锁定的汉字上屏保留，其余拼音丢弃，之后按键（包括标点热键）直通应用；但单击 `Shift`（同样要求按住不超过约 500 ms、期间没按鼠标、符合左右 `Shift` 设置）会重新打开 Pyn 并切到中文，托盘提示为「已关闭（直通英文）· 单击 Shift 或点这里打开」（关掉了 Shift 切换时为「点这里打开」）。也可以用同一开关，或单击托盘图标（以中文模式打开）。组合中途被关闭、或进入被禁用的输入框时，同样是已锁定的汉字上屏保留、拼音丢弃。Pyn 只在被切换为当前输入法（激活）时把开关置为打开，此后不再强制打开 |
| 任意时刻 | 托盘图标右键 | 菜单：打开设置、中文标点 / 英文标点、暂停学习（勾选状态取自服务配置 `learning_paused`，切换时用 `GetConfig` / `SetConfig` 保存；只在服务已连接时可用，界面最多等约 0.9 s）、重启服务（在后台线程里进行，宿主界面不等待：先发 `Shutdown`，等旧服务退出——单实例互斥体释放、管道消失——再启动新服务；旧服务不应答（卡死）、拒绝或迟迟不退出时不启动第二个服务，只写调试日志，状态标记会显示未连接；管理员或沙箱程序里变灰，并提示到设置程序里操作）。托盘提示显示中 / 英模式、服务状态（已连接 / 正在加载 / 未连接）和「学习已暂停」 |

## 4. 图形化配置 GUI 与热重载 (`ime-settings.exe`)

- **原生配置界面**：新增 [crates/ime-settings](../crates/ime-settings/Cargo.toml)（编译产物 `ime-settings.exe`, `452.0 KiB`），采用相同 Vercel / Geist 黑白极简设计，内置 **1:1 实时预览舞台**，可配置：
  - **界面主题**：自动跟随系统（`AppsUseLightTheme`）/ 深色 / 浅色；
  - **候选布局与高亮**：横排 / 竖排、极简微抬升边框高亮（`Subtle`，默认）/ 黑白反色高亮（`Inverted`）；
  - **字体与排版**：启动时通过 `EnumFontFamiliesExW` 自动优选已安装的现代中文字体（`MiSans` → `OPPO Sans 4.0` → `HarmonyOS Sans SC` → `Noto Sans SC` → `Source Han Sans` → `思源黑体` → `Microsoft YaHei` → `Microsoft YaHei UI`），支持从本机全部字体列表中手动指定、调整字号（`12–22 px`，默认 `15 px`）、首选词字重（默认 `常规 400`，消除 GDI `700` 粗体发糊）以及每页候选数（`3–9` 项，默认 `5` 项）；
  - **输入与行为开关**：默认中文标点、智能英文符号（数字/英文/空格后半角）、`_` 直接输出英文下划线、单击 `Shift` 切换中英文、首字母大写进入英文组合、拼音光标、模式切换浮标与本地词频自学习开关。
- **配置持久化与跨进程热同步**：配置由 [config.rs](../crates/ime-ipc/src/config.rs) 通过 `MoveFileExW` 原子落盘至 `%LOCALAPPDATA%\Pyn\config.json`；修改时立即通过 Named Pipe 发送 `SetConfig`，守护进程递增 `config_revision` 并在每次 `Convert` 响应及焦点切换时将新配置热同步给所有运行中的 `ime_tsf*.dll` 实例，无需重启已打开应用。
- **打开设置方式**：开始菜单搜索 **`Pyn 设置`**（由 `install_tsf.py deploy` 创建快捷方式），运行 `C:\Program Files\Pyn\ime-settings.exe`，或执行 `.\.venv\Scripts\python tools\windows\install_tsf.py settings`，也可以在任务栏输入法图标上右键选「打开设置」（商店 / UWP 等沙箱程序里不可用）。

## 5. 部署、注册与卸载命令（管理员权限）

```powershell
# 0. 安装 32 位目标（仅首次）
rustup target add i686-pc-windows-msvc

# 1. 编译 x64 release 产物（ime_tsf.dll + ime-server.exe + ime-settings.exe）与 x86 32 位 ime_tsf.dll
cargo build --release
cargo build -p ime-tsf --release --target i686-pc-windows-msvc

# 2. 部署 x64 + x86 产物到 C:\Program Files\Pyn（默认固定稳定 CLSID 原地安全更新；DLL 未变化时跳过 COM/TSF 操作）、创建设置快捷方式并赋予 AppContainer ACL
.\.venv\Scripts\python tools\windows\install_tsf.py deploy

# 3. 双架构注册 COM（WOW64 + x64）与 TSF 中文输入法配置
.\.venv\Scripts\python tools\windows\install_tsf.py register

# 4. 打开设置界面、启停/查看状态与 TSF 诊断排障
.\.venv\Scripts\python tools\windows\install_tsf.py settings
.\.venv\Scripts\python tools\windows\install_tsf.py start
.\.venv\Scripts\python tools\windows\install_tsf.py status
.\.venv\Scripts\python tools\windows\install_tsf.py stop
.\.venv\Scripts\python tools\windows\install_tsf.py diag
.\.venv\Scripts\python tools\windows\install_tsf.py debug --on --tail 40

# 5. 彻底卸载（关闭服务 + 双架构 regsvr32 /u 反注册，注意如浏览器/QQ已加载 DLL 需重启对应应用释放文件锁）
.\.venv\Scripts\python tools\windows\install_tsf.py unregister
```

- 发布版安装器（`tools/windows/release/install.ps1` / `uninstall.ps1`）：首次安装用 `regsvr32 /n /i:activate` 设为默认并记住原来的默认输入法（见第 2 节「默认中文输入法交接」）；卸载依次执行 `regsvr32 /u /n /i:restore-default`（恢复原默认）→ `InstallLayoutOrTip(..., ILOT_UNINSTALL)` → 反注册 x86 → 反注册 x64。
- 排障：服务日志 `%LOCALAPPDATA%\Pyn\server.log`；TSF 调试日志（`install_tsf.py debug --on`）的 `ipc` 分类记录连接状态变化（如 `link Offline -> Connected`）、请求超时和启动服务，`register` / `activate` 分类记录默认输入法的保存与恢复。
