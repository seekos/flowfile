# FlowFile

![FlowFile 界面截图](test.png)
![FlowFile 界面截图](test2.png)
FlowFile 是一款使用 Rust 和 [GPUI](https://crates.io/crates/gpui) 构建的 macOS 多面板文件管理器。它以类似 Q-Dir 的 1、2 或 4 面板工作区为核心，同时提供真实文件系统访问、异步文件操作、缩略图、Quick Look、Spotlight 搜索和会话恢复。

最低支持 macOS 11。

## 主要功能

### 多面板工作区

- 支持单面板、左右双面板、上下双面板和四面板布局。
- 每个面板独立维护当前路径、前进/后退历史、排序、隐藏文件开关和视图模式。
- 鼠标点击或 `Tab` / `Shift + Tab` 切换活动面板，活动面板使用强调色边框标识。
- “复制到另一面板”和“移动到另一面板”优先使用最近一次活动的非当前面板作为目标。
- 首次启动默认为单面板大图标网格；后续启动恢复上次会话。

### 文件浏览与导航

- 使用 `tokio::fs` 异步读取真实目录和文件元数据。
- 支持后退、前进、上级目录、刷新、面包屑跳转和可编辑路径栏。
- 在地址栏输入 `smb://nas` 会直接在当前文件列表中显示服务器上的所有可访问共享文件夹，不弹出共享选择器；需要认证时使用应用内登录模态框，认证成功后继续显示共享列表。输入 `smb://nas/共享目录`、`//nas/共享目录` 或 `\\nas\共享目录` 则挂载并浏览指定共享。
- SMB 地址不接受内嵌密码；验证成功的用户名和密码仅在本次运行内复用，重启后首次连接会再次显示应用内登录模态框。密码不会写入磁盘、进程命令行、地址历史或会话文件。
- SMB 共享按访达式网络卷处理：共享根目录的“上一级”返回 NAS 共享列表；同一 NAS 的多个共享在侧边栏合并为一个服务器入口，弹出服务器会一次断开其全部共享。
- 路径输入与搜索输入支持 macOS 中文输入法组合文本。
- 文件列表默认先按类型分组，同一类型内按名称排列；详细列表支持按名称、类型、大小和修改时间排序。
- 默认隐藏名称以 `.` 开头的项目，可通过工具栏或设置切换。
- 侧边栏提供中文“个人文件夹、下载、桌面、文稿”等快速访问入口。
- 动态读取 `/Volumes`，挂载或弹出卷后通过 `notify` 监听自动更新侧边栏。
- 识别 NTFS 卷并显示当前读写状态；应用内的 NTFS 可写重新挂载功能暂时关闭，相关能力将在后续版本继续开发。
- 当前目录内的文件变化使用 150ms 防抖自动刷新。

### 列表与大图标网格

- 详细列表包含名称、类型、大小和修改日期，所有列左对齐。
- 列标题可点击排序，列宽可拖动调整并具有最小宽度保护。
- 大图标网格根据面板宽度自动计算列数，不固定为四列；`.app` 应用使用应用图标，脚本文件使用终端图标，其他 Unix 可执行文件使用普通二进制文件图标。
- 网格未选中时文件名使用省略号；选中后显示完整文件名。
- 网格选择仅强调图标和标题区域，不绘制大块卡片背景或标题边框。
- 列表和网格都支持在空白处拖动框选；按住 `Cmd` 可叠加选择。
- 使用虚拟列表仅渲染可见行，并只为当前视口中的项目请求缩略图。
- VoiceOver 可读取面板、文件名、类型和选择状态，并可聚焦或激活文件；每个面板最多向辅助功能树暴露前 1000 项，超出时提示使用搜索缩小范围。

### 文件操作

- 与 macOS 访达共用原生文件剪贴板：双方复制的多文件/文件夹都可直接粘贴；`Option + Cmd + V` 按访达习惯移动到当前目录。FlowFile 内剪切项目以半透明状态显示。
- 新建文件夹、新建空白文本文件、复制副本和原地重命名。
- 移至 macOS 废纸篓，以及通过确认模态框执行永久删除。
- 图片双击直接进入 FlowFile 内置图片浏览器，不再调用系统图片应用；其他文件仍使用系统默认应用打开，`.app` 应用包会直接启动，带 Unix 执行位的普通文件会直接运行；文本文件使用“默认程序”中设置的文本应用打开，未设置时使用系统 TextEdit；普通目录双击进入目录。
- 单个文件或文件夹的右键“打开方式”会列出 macOS 可用应用，并保留可自行选择 `.app` 的“自定义打开方式”；文件额外提供显式的“以文本方式打开”，使用“默认程序”中设置的文本应用；文件夹可交给 Visual Studio Code 等支持目录的应用打开；PLY 等模型文件普通打开时优先使用系统 Preview，再提供 CloudCompare 等专业工具。
- 支持跨面板复制/移动，以及拖到其他面板或侧边栏目录。
- 拖放默认移动，按住 `Option` 时复制。
- 后台文件传输采用异步缓冲读写；长时间复制不会阻塞文件面板，同名项目默认生成 `name (1).ext` 一类可用名称。复制或移动开始时会弹出独立的 Windows 风格传输窗口，可查看来源、目标、当前文件、进度、已完成大小和速度，并可真实暂停、继续或停止任务；关闭传输窗口等同于停止。
- 复制和跨卷移动先写入目标目录中的隐藏临时项目，校验源项目后再提交。跨卷移动会保留完整的源项目直到目标提交成功，锁定标记在目标名称确定后恢复。发生冲突时，只有用户确认且仍与确认时一致的目标才会进入覆盖流程。文件修改只锁定当前操作涉及的源和目标路径，复制期间仍可重命名、新建或删除其他文件；如果操作同一文件或其子目录，则提示等待当前任务完成。重命名提交后编辑框立即退出，NAS 往返和文件系统确认留在后台执行，成功后只更新对应项目而不重新扫描整个目录。
- 独立传输窗口的进度采用最新字节快照，并将界面更新合并到每秒最多 20 次，既不会因事件积压而滞后，也不会在高速复制时挤占选择和重命名输入。停止会保留已完整完成的项目并清理当前隐藏临时项目；文件内容写完后仍需复制权限、扩展属性等元数据，因此运行中最高显示 99%，整个任务真正完成后才显示 100%。
- 底部操作提示会区分成功与失败：复制、移动、创建、删除、收藏等成功提示显示 4 秒后自动消失，错误提示保留以便查看。

### macOS 风格右键菜单

- 文件菜单：打开、打开方式、Quick Look、剪切、复制、跨面板传输、重命名、废纸篓和显示简介。
- 空白区域菜单：新建文件夹、新建文本文件、粘贴、移动到此处和在系统终端中打开。
- 右键未选中的项目会切换选择；右键已有多选成员会保留多选。
- 菜单通过顶层浮层渲染，不受列表滚动或裁剪区域影响。
- 点击外部、按 `Esc` 或执行菜单命令后自动关闭。

### 缩略图、Quick Look 与文件信息

- 100 MB 内存 LRU 缓存保存已解码图像。
- 缩略图磁盘缓存位于 `~/Library/Caches/FlowFile/thumbnails/`；HEIC、相机 RAW 等原生图片预览缓存位于 `~/Library/Caches/FlowFile/image-previews/`。两者启动时都按修改时间清理到 512 MB，缓存键包含文件路径、修改时间和文件大小。
- 仅为图片、音频、视频和三维模型生成缩略图；常见图片最多使用 4 个 `rayon` 工作线程，并在受限解码内存中生成 256×256 PNG，其他可预览格式使用 macOS `qlmanage`。
- 按 `Space` 打开或关闭预览，`Esc` 关闭预览。
- 图片使用可独立最小化、最大化和调整尺寸的浏览窗口；支持滚轮连续缩放（1%–10000 倍）、按住左键拖动、方向键或鼠标移至图片左右中部时显示的半透明按钮连续切图，以及可显隐的元信息面板；100% 对应图片原始像素尺寸，拖动只改变查看位置、不改变缩放比例；切图时同步当前文件选择，并显示格式、大小、分辨率、修改时间、权限和常见 EXIF。
- 内置解码 PNG/APNG、JPEG、GIF（保留多帧动画）、WebP、BMP、TIFF、AVIF、ICO、PNM、QOI、TGA、HDR、DDS、OpenEXR 和 Farbfeld；SVG 使用 Safari 打开，以完整保留 CSS、SMIL 和脚本动画；HEIC/HEIF、JPEG 2000、JPEG XL、PSD/PSB、ICNS、DNG 及常见相机 RAW 尝试通过 macOS 原生图像框架转换预览。
- 文本/代码预览最多读取前 100 KB；PLY、STL、OBJ 等三维文件按模型处理，不会误用文本加载器。
- PDF、视频、Office 文档等复杂格式交给 macOS 原生 Quick Look。
- 状态栏文件检查器可显示图片分辨率、文本行数/字数、POSIX 权限和常见 EXIF 信息。

### 搜索、终端与设置

- `Cmd + F` 激活当前面板搜索，输入后经过 150ms 防抖更新结果。
- 支持当前目录和“整台 Mac”两种搜索范围，优先调用 Spotlight `mdfind`。
- Spotlight 不可用时使用 `walkdir` 降级扫描；整机搜索降级时从用户主目录开始。
- 搜索使用文件名模糊匹配并限制为最多 500 个结果；新查询或 `Esc` 会立即取消旧的 Spotlight/目录扫描，候选集合在读取文件元数据前即限制为 500 项。
- `Cmd + Backtick` 或 `Cmd + Shift + T` 在 macOS 系统 Terminal 中打开活动面板目录；FlowFile 不内嵌终端。
- 点击顶部工具栏右侧的设置按钮或按 `Cmd + ,` 打开设置模态框，可查看当前应用版本和项目介绍、访问 GitHub 项目页面，并配置自动/浅色/深色主题、默认布局、隐藏文件以及搜索、终端、Quick Look 快捷键。
- 启动后异步检查 GitHub Releases；发现新版本时显示可关闭的应用内横幅，可直接打开发布页面，关闭后不再重复提示同一版本。
- 所有主要按钮均提供延时悬浮提示。

### 会话与窗口生命周期

- 自动保存布局、活动面板、最近活动面板、侧边栏状态，以及每个面板的路径历史、排序和视图模式。
- 偏好设置、收藏夹、安全范围书签和会话均使用临时文件原子替换；损坏的设置文件会保留为带 `corrupt` 标记的备份后再使用默认值。
- 不存在或已弹出的历史目录会在恢复时自动清理，并回退到有效目录。
- 点击最后一个窗口的红色关闭按钮会完整退出进程。
- `Cmd + Q` 全局退出；两种退出方式都会触发会话保存。

## 快捷键

| 快捷键 | 功能 |
| --- | --- |
| `Cmd + C` / `Cmd + X` / `Cmd + V` | 复制 / 剪切 / 粘贴 |
| `Option + Cmd + V` | 将系统剪贴板中的访达/FlowFile 文件移动到当前目录 |
| `Cmd + Delete` | 移至废纸篓 |
| `Option + Cmd + Delete` | 永久删除（需要确认） |
| `Cmd + N` | 新建文件夹 |
| `Cmd + Shift + N` | 新建空白文本文件 |
| `Cmd + D` | 复制副本 |
| `Enter` / `F2` | 原地重命名；编辑时提交 |
| `Cmd + R` / `F5` | 刷新当前面板 |
| `Cmd + 1` / `2` / `3` / `4` | 单面板 / 左右双面板 / 上下双面板 / 四面板 |
| `Cmd + Option + 1` / `2` | 详细列表 / 大图标网格 |
| `Tab` / `Shift + Tab` | 下一个 / 上一个面板 |
| `Space` | Quick Look |
| `←` / `→` | 图片预览中切换上一张 / 下一张 |
| `I` | 图片预览中显示 / 隐藏元信息 |
| `F` / `0` | 图片预览中恢复适合窗口 |
| `Cmd + F` | 搜索 |
| `Cmd + I` | 显示简介 |
| `Cmd + Backtick` / `Cmd + Shift + T` | 在系统 Terminal 中打开当前目录 |
| `Cmd + ,` | 设置 |
| `Cmd + Q` | 退出 FlowFile |
| `Esc` | 关闭搜索、预览、右键菜单或模态框 |

搜索、系统终端和 Quick Look 的快捷键可以在设置中重新绑定。

## 运行与开发

### 环境要求

- macOS 11 或更高版本
- 最新稳定版 Rust
- Xcode Command Line Tools 或完整 Xcode

开发运行：

```bash
./scripts/run.sh
```

脚本会根据当前 Mac 架构配置 GPUI 所需的 macOS SDK 参数，构建 Debug 二进制，将其装入固定路径 `target/debug/bundle/osx/FlowFile.app`，签名后启动。GPUI 启用了 `runtime_shaders`，只安装 Command Line Tools 时不需要构建期 `metal` 命令。

如果 `xcode-select` 当前指向尚未接受许可的完整 Xcode，构建和运行脚本会自动回退到已安装的 `/Library/Developer/CommandLineTools`。需要指定其他工具链时可设置 `FLOWFILE_DEVELOPER_DIR`；使用公证功能仍需可用的完整 Xcode。

检查代码：

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
cargo check --release
cargo check --release --features app-store
```

如果 GPUI 的 bindgen 在本机找不到 SDK，可以使用与脚本相同的配置：

```bash
sdk_path=$(xcrun --sdk macosx --show-sdk-path)
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_apple_darwin="--target=arm64-apple-macos11 -isysroot ${sdk_path}"
cargo test
```

Intel Mac 请将变量名和 target 分别改为 `BINDGEN_EXTRA_CLANG_ARGS_x86_64_apple_darwin` 与 `x86_64-apple-macos11`。

## 配置与缓存位置

| 内容 | 路径 |
| --- | --- |
| 偏好设置 | `~/Library/Application Support/FlowFile/preferences.json` |
| 会话状态 | `~/Library/Application Support/FlowFile/session.json` |
| 缩略图缓存 | `~/Library/Caches/FlowFile/thumbnails/` |
| 原生图片预览缓存 | `~/Library/Caches/FlowFile/image-previews/` |

## macOS 文件夹权限与签名

默认使用无需证书的 ad-hoc 开发签名。macOS 会根据应用的签名身份记住“桌面、文稿、下载”等受保护目录的授权，因此重新编译后可能再次请求权限。

如需正式分发，可选用 Apple Development 或 Developer ID Application 证书，并显式指定签名身份：

```bash
FLOWFILE_CODESIGN_IDENTITY="Apple Development: Your Name (TEAMID)" \
    ./scripts/build.sh
```

不允许退回 ad-hoc 签名时启用严格模式：

```bash
FLOWFILE_REQUIRE_STABLE_SIGNING=1 ./scripts/build.sh
```

开发时请使用 `scripts/run.sh` 生成的固定 Debug 应用路径，避免 Launch Services 中出现多个相同 Bundle ID 的副本，造成权限对象混淆。

## 构建与发布

直接运行即可完成编译、Developer ID 签名、DMG 打包、Apple 公证与票据装订：

```bash
./scripts/build.sh
```

首次运行若钥匙串中尚未保存 `flowfile-notary` 公证凭据，脚本会在终端引导一次录入（也可通过 `FLOWFILE_NOTARY_PROFILE` 或 `scripts/notarize.toml` 指定其他 profile 名称）。

仅本机快速打包、不提交 Apple 公证时，可传入 `--skip-notarize`：

```bash
./scripts/build.sh --skip-notarize
```

可以通过 `-v`（或 `--version`）为本次构建指定版本号；开头的 `v` 可省略：

```bash
./scripts/build.sh -v v0.1.2
```

指定的版本会写入应用的 `CFBundleShortVersionString`，并用于 DMG 文件名，但不会修改 `Cargo.toml`。
构建成功后，脚本会把该版本保存在本地；下次不传 `-v` 时默认继续使用。首次构建仍使用 `Cargo.toml` 中的版本。

输出：

- `dist/FlowFile.app`
- `dist/FlowFile-<version>.dmg`

`cargo-bundle` 可选；缺失时构建脚本会使用离线方式组装 `.app`。应用 Bundle ID 为 `cc.bso.flowfile`。

推送 `v*` 标签时，GitHub Actions 会先执行格式、Clippy、测试和两种 Release 配置检查，然后构建 Universal 应用、Developer ID 签名、公证、装订并为真实 DMG 生成构建来源证明。仓库需要配置以下 Actions Secrets；缺少任一项时发布任务会停止，不会退回 ad-hoc 签名：

- `BUILD_CERTIFICATE_BASE64`：包含 Developer ID Application 私钥的 `.p12` 文件的 Base64 内容。
- `P12_PASSWORD`：上述 `.p12` 密码。
- `KEYCHAIN_PASSWORD`：CI 临时钥匙串密码。
- `APPLE_ID`、`APPLE_APP_SPECIFIC_PASSWORD`、`APPLE_TEAM_ID`：`notarytool` 公证凭据。

### Mac App Store 构建

Mac App Store 版本启用 App Sandbox，最低支持 macOS 12，并只访问应用容器和用户通过系统文件夹选择器明确授权的位置。为符合商店审核要求，该版本不提供系统终端启动、脚本或二进制文件直接执行、脚本化网络卷挂载、NTFS 重新挂载和独立更新检查；网络卷可先在访达中连接，再通过“＋ 授权文件夹”选择。

生成用于本机功能验证的沙盒应用：

```bash
./scripts/build_app_store.sh --prepare-only -v 1.0.0 -b 1
```

安装带私钥的 Apple Distribution 和 Mac Installer Distribution 证书后，可生成正式上传包：

```bash
FLOWFILE_PROVISIONING_PROFILE="$HOME/Downloads/FlowFile.provisionprofile" \
./scripts/build_app_store.sh -v 1.0.0 -b 1
```

构建脚本会使用独立的 App Store 目标目录，生成匹配二进制 UUID 的 dSYM，并把 `PrivacyInfo.xcprivacy`、App Sandbox 权限、macOS 12 最低版本和版本信息写入应用包。上架文案、审核备注和提交检查表位于 `app-store/`。

## 工程结构

```text
src/
├── main.rs                    # 应用入口、窗口与退出生命周期
├── actions.rs                 # GPUI Action 与快捷键
├── theme.rs                   # 主题色和尺寸
├── models/
│   ├── file_item.rs           # 文件元数据、格式化与排序
│   ├── multi_pane.rs          # 多面板布局和焦点
│   ├── operations.rs          # 剪贴板、传输状态和文件命令
│   ├── pane.rs                # 面板、历史、选择、搜索与目录监听
│   ├── persistence.rs         # JSON 原子写入与损坏文件隔离
│   ├── preferences.rs         # 持久化偏好设置
│   └── session.rs             # 会话保存与恢复
├── services/
│   ├── file_engine.rs         # 异步目录读取、卷和 macOS 打开能力
│   ├── file_operations.rs     # 创建、复制、移动、删除与进度
│   ├── file_clipboard.rs      # 与访达互通的 macOS 原生文件剪贴板
│   ├── file_watcher.rs        # notify 目录监听
│   ├── thumbnail_engine.rs    # 二级缩略图缓存和后台 Worker
│   ├── quick_look.rs          # 内置及 macOS Quick Look 预览
│   ├── search_engine.rs       # Spotlight 与 walkdir 搜索
│   ├── file_inspector.rs      # 分辨率、文本、权限和 EXIF
│   └── terminal_session.rs    # 打开系统 Terminal
└── views/
    ├── workspace.rs           # 主窗口、工具栏和模态框
    ├── multi_pane_container.rs
    ├── pane.rs
    ├── address_bar.rs
    ├── search_bar.rs
    ├── main_list.rs
    ├── sidebar.rs
    ├── context_menu.rs
    ├── preferences.rs
    ├── status_bar.rs
    └── tooltip.rs
```

## 当前范围

- 仅支持 macOS。
- 布局为 1、2 或 4 面板，不包含三面板布局。
- 终端功能调用系统 Terminal，不提供内嵌 PTY 终端。
- 非图片媒体格式依赖 macOS Quick Look 提供缩略图；复杂格式预览仍交给 Quick Look。

## 开源许可

FlowFile 使用[木兰宽松许可证，第 2 版（MulanPSL-2.0）](LICENSE)发布。
