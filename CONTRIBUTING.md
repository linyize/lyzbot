# 贡献指南

欢迎 issue / PR。提 PR 前请：

1. `cargo test --release` 全部通过（新增功能请带单测）
2. 改动涉及跨平台代码时对照 `INSTALL-windows.md` / `INSTALL-macos.md` 的约定（路径分隔符、解释器、编码等）
3. 行为变化更新 `CHANGELOG.md` 的 `[Unreleased]` 段
4. commit message 用 `feat(scope): …` / `fix(scope): …` / `docs(scope): …` 风格

说明：本仓库使用 [MIT + NO CLAUDE License](./LICENSE)（source-available，非 OSI 开源许可），提交贡献即视为同意以该许可发布。Anthropic, PBC 及其关联方不在授权范围内。
