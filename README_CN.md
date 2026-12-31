# PDF Editor Rust

[English](README.md)

使用 Rust 编写的离线优先桌面 PDF 编辑器。

支持原生 PDF 文字就地编辑与自动换行重排、扫描件离线 OCR 识别、框选区域智能擦除与背景修复，以及基于同页真字像素复用的字体还原。

默认完全离线运行，无需 Python 环境或 API Key；AI 字体复现为可选扩展能力，默认关闭。

## 核心功能

- **原生 PDF 文字编辑**：就地修改段落文字，支持自动换行重排、中文避头尾规则、字体子集嵌入，以及共享 Form XObject / 内容流的写时复制隔离。
- **添加与调整文本框**：支持插入新文本框、拖拽调整尺寸，以及修改字体、字号、粗斜体、颜色和对齐方式。
- **扫描件离线 OCR**：内置纯 Rust ONNX 推理（`tract-onnx` + PP-OCRv4 模型），无需 Python 或云端接口。
- **框选擦除与底纹修复**：在扫描页上框选任意区域，可选择识别修改文字，或使用带表格线保护的 Telea 算法修复背景。
- **视觉字体逆向匹配与同页真字拼贴**：自动将 OCR 区域匹配至本机相近字体，拟合笔画粗细、字宽比例与扫描光学虚化；修改日期、数字或编号时可勾选「优先复用同页真字像素」，直接复用当前扫描页的原始笔画。
- **对比原稿、撤销/重做与安全保存**：支持完整修订历史、一键对比原稿、带外部修改检测的原子保存、加密 PDF 解锁提示以及导出高清 PNG。

## 平台支持

| 平台 | 当前状态 |
|---|---|
| Windows (x64) | 已构建、打包（Inno Setup）并完成本地测试 |
| macOS | 已完成跨平台架构适配，尚未完成发布验证 |

## 构建与测试

```bash
# 运行全仓 Release 测试
cargo test --release --workspace

# 构建桌面客户端
cargo build --release -p pdf-desktop --bin pdf-editor
```

> Windows `windows-gnu` 工具链下，请确保 Cargo 与 MinGW-w64 的 `bin` 目录已加入 `PATH`。

## 可选 AI 字体复现

遇到罕见花体、老铅字或手写体扫描件时，可在右上角 **「⋯」→「AI 字体复现接口设置…」** 中按需配置：

- **未启用（默认）**：零网络请求，无需 API Key。
- **本地 HTTP 模型服务**：默认连接 `127.0.0.1`，可选放行私有内网节点（仅限 RFC 1918 / `.local` / `.lan`）。
- **OpenAI 兼容接口**：自定义 `Base URL` 与 `API Key`，使用 `/v1/images/edits` 双参考图协议（默认模型：`gpt-image-2.5-sunburst`）。
- **Google Gemini 接口**：调用 `v1beta/interactions` 接口（默认模型：`gemini-nano-banana-2.1`）。

仅在您显式点击 **「AI 复现字体」** 时，程序才会向已配置地址发送参考截图、擦除底纹图与替换文本；外部接口强制 HTTPS、禁用自动重定向并限制响应体积与画布比例。

> **密钥存储说明**：勾选「在本机配置文件中记住 API Key」时，密钥当前以明文保存在当前用户目录下的 `preferences.json` 中（Unix/macOS 上限制为 `0600` 权限）。取消勾选则仅在本次运行期间保留于内存。

## 使用限制与安全提示

扫描件修复和 AI 字体复现采用**视觉覆盖图层**方式写入页面，原始内容可能仍存在于 PDF 底层数据中并可被恢复。**请勿将此功能用于敏感信息的永久涂黑或安全删除。**

## 工程结构

- [`crates/pdf-core`](crates/pdf-core)：PDF 解析（`lopdf` + `hayro-syntax`）、写时复制内容流重写、修订历史、`cosmic-text` 排版与 `subsetter` 字体子集嵌入、Telea 修复、视觉字体拟合、同页真字图集、渲染校验与原子保存。
- [`crates/pdf-desktop`](crates/pdf-desktop)：`eframe` / `egui` 桌面界面、优先级后台调度器、纯 Rust PP-OCRv4 集成、浮动工具栏、中文输入法组合隔离与可插拔 AI 字体复现接口。
- [`assets/models`](assets/models)：内置 PP-OCRv4 检测、识别模型及字典文件。
- [`installer`](installer)：Windows Inno Setup 安装包脚本。

## 开源许可

基于 [MIT License](LICENSE) 开源。
