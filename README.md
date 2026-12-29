<p align="center">English | <a href="README.zh-CN.md">中文</a></p>

<div align="center">
  <img src="crates/wu/resources/app-icon.png" alt="Cheetah" width="128">
  <h1>Cheetah</h1>
  <p>The fast, native code editor and agent workspace.</p>
  <p>Written in Rust. Batteries included.</p>
  <p><a href="#download"><strong>Download</strong></a></p>
</div>

---

Cheetah is a fast, native code editor written in Rust, with coding agents built in. It is a modified version of [Wu](https://github.com/dstrml/wu), which is a fork of [Zed](https://github.com/zed-industries/zed). The main change so far is a Git panel that works like VS Code's. Cheetah is not affiliated with either project.

## Features

- ⚡ **Native and fast.** No Electron or webviews. Renders on the GPU.
- 🍃 **Lightweight.** Lower memory footprint than VS Code and Zed. See [Wu's benchmarks](docs/memory-benchmark.md).
- 👾 **Coding agents included.** Built-in support for Claude Code, Codex, OpenCode, and Antigravity.
- ✨ **Beautiful by default.** Clean, modern look with a delightful UX.
- 🤫 **Completely private.** No account or telemetry. Cheetah never sends your usage data anywhere.

## Download

There are no releases yet, so build it from source. See [INSTALL.md](docs/INSTALL.md) for how installing will work once there are.

## Docs

Most of [Wu's docs](https://wu.dstrml.org) apply to Cheetah too.

## Building

Cheetah builds the same way Zed does. See the [Zed development docs](https://zed.dev/docs/development).

## Licensing

Cheetah is licensed under GPL-3.0-or-later with Apache-2.0 components where marked. See [LICENSE-GPL](./LICENSE-GPL) and [LICENSE-APACHE](./LICENSE-APACHE).

## Acknowledgements

Thanks to the Wu and Zed teams for building excellent editors and releasing them as open source. Cheetah would not exist without their work.
