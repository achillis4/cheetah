<p align="center"><a href="README.md">English</a> | 中文</p>

<div align="center">
  <img src="crates/wu/resources/app-icon.png" alt="Cheetah" width="128">
  <h1>Cheetah</h1>
  <p>快速的原生代码编辑器和智能体工作区。</p>
  <p>用 Rust 编写，开箱即用。</p>
  <p><a href="#下载"><strong>下载</strong></a></p>
</div>

---

Cheetah 是一款用 Rust 编写的快速原生代码编辑器，并内置了编程智能体。它是 [Wu](https://github.com/dstrml/wu) 的修改版，而 Wu 是 [Zed](https://github.com/zed-industries/zed) 的分支。目前最主要的改动是 Git 面板，它的用法和 VS Code 一样。Cheetah 与这两个项目均无关联。

## 功能

- ⚡ **原生、快速。** 不用 Electron，也没有网页视图。使用 GPU 渲染。
- 🍃 **轻量。** 占用的内存比 VS Code 和 Zed 都少。查看 [Wu 的测试结果](docs/memory-benchmark.md)。
- 👾 **内置编程智能体。** 直接支持 Claude Code、Codex、OpenCode 和 Antigravity。
- ✨ **默认就好看。** 外观简洁现代，用起来也顺手。
- 🤫 **完全私密。** 无需账号，没有遥测。Cheetah 从不把你的使用数据发送到任何地方。

## 下载

目前还没有发布版本，请从源代码构建。

## 文档

[Wu 的文档](https://wu.dstrml.org/zh/)大多也适用于 Cheetah。

## 构建

Cheetah 的构建方式和 Zed 一样。请看 [Zed 开发文档](https://zed.dev/docs/development)。

## 许可证

Cheetah 采用 GPL-3.0-or-later 许可证，标注的部分采用 Apache-2.0。请看 [LICENSE-GPL](./LICENSE-GPL) 和 [LICENSE-APACHE](./LICENSE-APACHE)。

## 致谢

感谢 Wu 和 Zed 团队打造了这样出色的编辑器，并把它们开源。没有他们的工作，就不会有 Cheetah。
