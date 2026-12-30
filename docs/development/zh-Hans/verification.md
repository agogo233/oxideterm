# 验证矩阵

[English](../verification.md)

在负责相关行为的目标上验证改动。crate 检查通过能说明代码可以编译；回归测试能验证实际执行的断言；原生运行可以看到窗口、渲染器或外部服务的真实行为。按改动选择所需证据，不必默认运行三类检查。

## 选择最小验证范围

1. 实现、调用方和相关测试都改完后，再开始验证。检查差异范围和空白问题。Rust 改动用 `cargo fmt -p <crate> --check` 检查相关包的格式。
2. 如果只改样式、间距、颜色或文案，且没有改逻辑，检查受影响的界面即可；确需校验类型时，对负责该功能的 crate 最多运行一次 `cargo check`。纯样式改动不加测试、不链接应用。
3. 行为、协议或持久化改动，在负责的 crate 中使用精确的测试筛选。底层检查无需构建桌面应用。应用自身的行为确需桌面测试时，完成改动后先运行 `cargo check -p oxideterm-gpui-app`，再针对 `--bin oxideterm-native` 运行一次精确筛选的测试。目标参数写法见[测试与夹具](testing-and-fixtures.md#运行对应的测试)。
4. 源码、依赖、配置和环境未变时，复用仍有效的检查结果。每条本地 Rust 验证命令只检查一个 crate；工作区、全目标或全特性的检查，以及完整的 Clippy 检查，留给 CI 或明确要求广泛验证的任务。

| 改动范围 | 重点验证内容 |
| --- | --- |
| 文档 | 检查相对路径和章节锚点，再对改过的文档运行 `git diff --check`。不编译 Rust。 |
| 翻译键或新增翻译调用 | 更新[全部 16 个语言包](../../../crates/foundation/oxideterm-i18n/locales/)，再运行一次 [`python3 scripts/quality/audit_i18n.py`](../../../scripts/quality/audit_i18n.py)。文案、占位符或排版发生变化时，检查实际渲染的字符串。只校验语言包不需要构建 crate。 |
| 新增或修改 Rust 测试 | 运行一次 [`python3 scripts/quality/audit_tests.py`](../../../scripts/quality/audit_tests.py)，再运行相应测试或测试组，确认实际匹配到用例。 |
| 功能界面、设置、IDE 或主机工具 | 从负责该功能的 `oxideterm-gpui-*` crate 入手，检查实际操作、选中项和结果。IDE 改动要操作受影响的本地、SFTP 或 Agent 文件后端。主机工具要确认操作绑定到选定的主机和运行时。只有桌面外壳的集成发生变化时才测试外壳。 |
| 终端行为或图形 | 视图布局、选区或绘制用 `oxideterm-gpui-terminal-view`；会话和传输集成用 `oxideterm-gpui-terminal`；字节语义用负责解析或模型的 crate。操作受影响的 Shell、TUI 或图形夹具。 |
| SSH、转发与重连 | 测试改动的注册表、路由或协议 crate。验证共享节点时，只关闭一个消费者，确认另一个依然可用。显式断开和重新连接要分别测试。 |
| 远程桌面与音频 | 协议和帧队列用 `oxideterm-remote-desktop`；会话、查看器或输入用 `oxideterm-gpui-remote-desktop`；PCM 路由用 `oxideterm-pcm-audio`。功能需要协商时，用原生查看器测试受影响的辅助插件和服务端。 |
| Public MCP 或插件 | 验证实际派发边界：Public MCP 要检查获准的请求和预期目标；插件要检查兼容包的发现或真实宿主能力。使用负责该行为的运行时或适配器测试，不要只重复测试辅助函数。 |
| 浏览器 / Wasm | `cargo check -p oxideterm-gpui-web --target wasm32-unknown-unknown`；按[本地浏览器环境配置](local-development.md#浏览器wasm)验证受影响的浏览器路径。原生构建不检查此目标。 |
| 框架或原生集成 | 在目标宿主上检查受影响的后端，见 [GPUI 维护](gpui.md)。实际操作发生变化的原生窗口、输入、合成器或渲染器路径。 |
| 仓库脚本和打包 | 在 [`scripts/tests/`](../../../scripts/tests/) 或 [`scripts/quality/tests/`](../../../scripts/quality/tests/) 中运行对应测试；Git 依赖改动构建受影响 crate 并复核锁文件变化。本 fork 不支持 Nix 打包（见 [`nix/README.md`](../../../nix/README.md)），无需 Nix 验证。 |

运行时性能改动要在同一机器、环境和负载下对比改动前后的结果。参见[性能与基准测试](performance-and-benchmarking.md)。

## 需要手动验证的场景

- **焦点与弹窗：**按需测试键入、粘贴、选择、Escape、Enter、Tab、Shift+Tab 和点击外部关闭。确认焦点回到原先的控件，弹窗后方的终端没有收到弹窗内的按键。对于输入法，测试组合输入、提交、取消和焦点变化。
- **标签页、搜索与动效：**在隐藏的工作仍在继续时，验证仅在可见项间导航、关闭与重排、混合窗格的归属、空范围及跨窗口移动。对于改动的文本操作，按需测试多行粘贴、显式换行、替换中的捕获组或独立撤销。验证动效的中断、反向以及关闭或减少动效时，将可控时钟测试与一次实际渲染结合。
- **终端：**按改动范围测试 UTF-8、长回滚历史、选区、备用屏幕和尺寸调整。使用受影响的 Shell 或 TUI 实际发出的字节，以区分解析、布局和绘制错误。
- **远程桌面：**区分本地拉伸、远端单显示器分辨率调整和远端多显示器拓扑。远端系统调整尺寸时，检查新的基准帧和按新几何尺寸映射的输入；检查按 Escape、失去焦点和本地接管时的指针捕获行为。显示配置变化时，记录外接显示器、缩放和合盖状态，对比本地与远端截图。音频或剪贴板等需要协商的通道，只在声明支持该功能的协议和服务端上验证。
- **窗口：**按住指针按键移出窗口，切换焦点，再返回并检查光标、捕获和拖动状态是否符合预期。Linux 上记录运行于 Wayland 还是 X11；其他宿主记录实际平台和后端。

## CI 对应关系

| 工作流 | 验证内容 |
| --- | --- |
| [Checks](../../../.github/workflows/checks.yml) | Rust 格式检查；工作区范围的 `cargo check --workspace --all-targets` 与 `cargo test --workspace`（由 [`scripts/ci/rust-scope.cjs`](../../../scripts/ci/rust-scope.cjs) 按范围跳过纯文档改动的 Rust 任务）；在 `windows-2022` 上编译 `gpui_platform_windows`、`oxideterm-portable-runtime`、`oxideterm-gpui-app` 并运行便携运行时测试；语言包与 crate 版本审计；仓库脚本测试。 |
| [Windows x64 Portable](../../../.github/workflows/windows-x64-portable.yml) | 在推送到 `main` 和手动触发时构建 Windows 便携包并校验包内容。 |

[`rust-scope.cjs`](../../../scripts/ci/rust-scope.cjs) 将检出的 PR 合并提交与其第一父提交比较，纳入已删除的路径和重命名前后的路径。它识别 `docs/`、根目录 Markdown、GitHub Markdown，以及常规的 README/CHANGELOG/CONTRIBUTING/AGENTS Markdown。其他子目录的夹具仍保留 Rust 检查，避免漏测。推送按路径筛选（Rust 源码、脚本、清单、工作流本身以及 `.github/actions/**`、`.github/scripts/**`），纯文档推送不启动门禁；范围判断以推送事件之前的提交为基准，必要时获取该提交，新分支和手动请求启用完整的 Rust 检查范围。

草稿 PR 通过 `pull_request` 活动类型跳过门禁；`ready_for_review` 启动任务，同一引用上的新推送通过并发组取代正在运行的旧工作流。Nix 构建不自动化（本 fork 不支持 Nix 打包）；`agent/` 是独立 Cargo 工作区，不在 `checks.yml` 内，发布前手动运行 `cargo check --manifest-path agent/Cargo.toml` 与 `cargo test --manifest-path agent/Cargo.toml` 验证，并明确说明实际执行了哪些检查。
