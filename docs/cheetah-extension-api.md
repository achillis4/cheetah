# Writing an extension with Cheetah's API

A Cheetah extension is a Zed extension (Rust, compiled to WebAssembly) that can also add
commands, web view panels, custom editors, walkthroughs, status bar items and pickers. It runs
only in Cheetah.

## Start

You need a Cheetah checkout and Rust from rustup with the `wasm32-wasip2` target
(`rustup target add wasm32-wasip2`).

```sh
script/cheetah-extension new ../my-extension      # a working extension with a command and a panel
script/cheetah-extension package ../my-extension  # writes dist/my-extension-0.1.0.tar.gz
```

To try it, run "extensions: install dev extension" in Cheetah and choose the folder. To publish
it, see [extension-registry.md](extension-registry.md).

`README.md`, `CHANGELOG.md` and `icon.png` in the folder, if there are any, are packaged and
shown on the extension's details page (click its name on the Extensions page).

## The manifest

`extension.toml` has Zed's entries (`id`, `name`, `version`, `description`, `schema_version`,
`authors`, `repository`; the description must be longer than the name) and these:

```toml
[commands.greet]                 # run from the command palette, which shows "<name>: Greet"
title = "Greet"
description = "Shows a message."

[webview_panels.notes]           # a panel showing webview/notes.html
title = "Notes"
dock = "right"                   # "left", "right" (default) or "bottom"
icon = "file_text"               # one of Cheetah's icons
entry = "notes.html"             # default "index.html"

[custom_editors.table]           # a page that opens files in place of the text editor
title = "Table"
file_patterns = ["*.csv"]        # with a "/", matched against the path in the project
priority = "default"             # or "option": only through "Reopen With"
binary = false                   # true: the page reads bytes and can't change them
entry = "table.html"

[walkthroughs.start]
title = "Getting Started"
steps = [{ title = "Say hello", done_when = { command = "greet" } }]
```

`done_when` is `{ command = "id" }` or `{ setting = "path.to.setting" }`; without it the user
ticks the step.

## Rust

Depend on the API with its `cheetah` feature, implement `zed::Extension` and
`cheetah::CheetahExtension`, and register the type with `register_cheetah_extension!`.

```toml
[dependencies]
zed_extension_api = { git = "https://github.com/achillis4/cheetah", features = ["cheetah"] }
```

`CheetahExtension` receives `run_command`, `webview_message`, `webview_closed`,
`custom_editor_opened` and `document_changed`. Extensions call:

| Module | What it does | Capability |
|---|---|---|
| `cheetah::Webview` | Open a page, post it messages, retitle or close it; read and edit a custom editor's document | none |
| `cheetah::window` | Status bar items, quick picks, input boxes, messages | none |
| `cheetah::output` | Named channels of text, such as a log, each read in a tab | none |
| `cheetah::secrets` | Tokens and passwords, kept in the system's keychain for this extension only | none |
| `cheetah::editor` | The focused editor's path, text and selections; insert; open a file | `editor:access` |
| `cheetah::workspace` | The project's folders; read a file | `project:read` |

## Pages

Files in the extension's `webview` folder. Load them by relative address.

- Inline `<script>` and `onclick=` handlers are refused, with or without a nonce: put scripts
  in files.
- WebAssembly runs, and `blob:` addresses work for images, audio, video and workers. `eval`
  and `new Function` are refused.
- `acquireCheetahApi()` (also named `acquireVsCodeApi`) gives `postMessage`, `getState`,
  `setState` and `asWebviewUri(path)` for a file of the project. The extension's messages
  arrive as `message` events on `window`.
- The theme's colors are CSS variables on the root element, and `body` has the class
  `vscode-light` or `vscode-dark`.
- Loading from the network needs the `webview:network` capability for the host; loading the
  project's files needs `webview:project-files`.

## Capabilities

Declare them in the manifest:

```toml
[[capabilities]]
kind = "editor:access"

[[capabilities]]
kind = "webview:network"
host = "cdn.example.com"
```

Users grant them with the `granted_extension_capabilities` setting. `webview:network` is
granted by default; `editor:access`, `project:read` and `webview:project-files` are not.

## Not there yet

Compared with VS Code's API: tree views and view containers, language providers written with
this API (use language servers), source control and testing providers, file
watching, settings contributed by extensions and authentication.
