# Changelog

All notable user-facing changes to Cheetah are listed here, newest first. Versions up to 1.8.1 were released as Wu.

## Unreleased

**Changed defaults**

- The built-in browser is on. Links still open in your system browser unless `browser.open_links` says otherwise.
- As in VS Code: saving no longer trims trailing whitespace or adds a final newline, inline Git blame is off, inlay hints and signature help are on, and tabs show Git status colors.
- `Cmd+=` and `Cmd+-` (`Ctrl` on Linux and Windows) now zoom the window you are in, not only the code font.
- Opening a folder replaces the project in the window in front. Use "Open Folder in New Window" or the `default_open_behavior` setting for the old behavior.
- Screen readers can read the app without setting anything.

**New and fixed**

- Open Jupyter notebooks as notebooks: run cells, see text, tables and pictures, and save. The project's Python needs `ipykernel`.
- Run and debug Rust and Python tests from a Tests panel, and see coverage from an `lcov` report.
- Get grey suggestions at the cursor from GitHub Copilot, once you turn on `inline_completion.enabled` and sign in.
- Edit binary files in a hex editor.
- Color the columns of CSV and TSV files, see the column at the cursor, find rows with a wrong number of fields, align columns, and copy as a Markdown table.
- Bring back Vim and Helix modes, off by default.
- Run `tasks.json` and `launch.json` setups with `dependsOn`, background tasks, `preLaunchTask`, `postDebugTask`, compounds and `serverReadyAction`.
- Debug web pages in a tab of Cheetah's browser, on Windows and Linux.
- Create, edit and merge GitHub pull requests, and review them in remote projects. Needs the GitHub CLI.
- Screen readers read the editor and terminal, with the text, caret and selection. Open a terminal's output as a document, and turn on `accessibility_sounds` to hear lines with errors, warnings, breakpoints or folds.
- Extensions made for Cheetah can add commands, panels, custom editors, walkthroughs, status bar items, pickers, output channels and keychain secrets, and are listed from Cheetah's registry. `script/cheetah-extension` creates, packages and publishes one.
- Click an extension's name to read its README and changelog.
- Use the built-in browser on Windows, with pop-ups, dialogs, downloads, sign-ins and developer tools.
- Open WebKit's Web Inspector for a page on macOS.
- Duplicate, list and close browser tabs, open them in a side pane, comment on a page's elements for the agent chat, and add a screenshot of an area.
- Open `localhost` pages of projects in containers.
- Open a folder in a new window from the File menu.
- Reopen the last closed window after quitting on macOS.
- Fix the x64 Windows build crashing at start on Windows on ARM.
- Fix a crash when attaching to a running container, and dev builds not opening containers.
- Fix pages in the browser staying blank on Windows after the graphics driver restarts.
- Let pages in the browser on Linux use your camera, microphone and clipboard once you allow it.
- Add the page in the browser to the favorites with `Ctrl+D` (`Cmd+D` on macOS).
- Clear cookies, caches and site data with "Clear Browsing Data" in the browser on Linux too. Open pages are loaded again.
- Show WebGL pages on Linux computers without a graphics card, with the new `browser.software_webgl` setting. It is off by default, as Chromium advises against it for pages you don't trust.
- Open PDF files in a tab. They load again when they change, at the page you were on, and work in remote projects too. It needs the browser to be on (`browser.enabled`).
- Move or copy a tab into a window of its own, from its menu or with Ctrl+K O. Edits, language servers and Git are shared with the main window
- Drag a tab out of its window to open it in a new one, or into another window of the project. The windows open again with the project
- Drag files from the Explorer to other programs on X11, which only worked on Wayland and macOS
- Click the square in front of a color to change it with a color picker, as rgb, hex or hsl
- Press `Ctrl+Enter` (`Cmd+Enter` on macOS) in the rename box to see every change first and leave some of them out
- Errors and warnings that a task prints now show in the editor and in the Problems list. Add `"problem_matcher": "$gcc"` (or `$rustc`, `$tsc`, `$eslint-stylish`, `$go`, or your own pattern) to the task. Tasks from `.vscode/tasks.json` keep the matcher they have.
- The terminal marks commands that succeeded in green and those that failed in red, next to the prompt. `Ctrl+Up` and `Ctrl+Down` (`Cmd` on macOS) scroll from command to command. It works in local terminals with bash, zsh and fish; `terminal.shell_integration` turns it off.
- In projects opened over SSH or in a container, `projects: show forwarded ports` lists the ports that are open on this computer and the ones that programs listen on over there. Ports can be forwarded and stopped from the list, and a `localhost` link in the terminal forwards its port by itself.
- Play audio and video files in a tab. The arrow keys skip 5 seconds and Space plays or pauses, full screen included. On macOS, large Matroska and WebM files stream instead of loading into memory, and with FFmpeg installed OGV, AVI, WMV, FLV, MPEG and 3GP files play too.
- Fetch from the remote every few minutes with `git.auto_fetch`, which is off by default.
- Show the supertypes and subtypes of a class or interface with `call hierarchy: show supertypes` and `call hierarchy: show subtypes`, when the language server supports it.
- Finish a rebase that stops on conflicts in the Git panel, which shows "Rebasing 2 of 5" with buttons to continue, skip the commit or abort. It works for a rebase started in a terminal too.

## 1.9.2 - 2026-12-31

- Draw every type of Mermaid diagram correctly, including symbols and labels that were missing.
- Show lists, tables and headings in the Markdown preview with the spacing and lines that VS Code uses.
- Collapse and expand `<details>` sections, and draw keys, raised and lowered text and line breaks from HTML, in the Markdown preview.
- Draw TeX formulas between dollar signs in the Markdown preview.
- Add a preview for HTML files that opens beside the file and reloads when the page or a file it uses is saved. In builds without a browser it opens in your own.
- Keep local file history: the Timeline lists earlier versions of a file each time it is saved, even without Git, to compare or restore, and `git: restore deleted file` brings back a deleted file.
- Add a merge editor: the incoming and current versions of a file with conflicts are shown side by side above the result. Open it from the conflict in the file or from the Git panel.
- Review GitHub pull requests: "Review Pull Request…" in the Git panel shows the changes with their comments, where you can comment on lines, reply, resolve, and approve or request changes. It uses the account of the GitHub command line tool (`gh`).
- Check out, revert or rebase onto a commit, or create a branch at it, from its menu in the Graph. A rebase with conflicts is undone.
- Compare two branches with "Compare Branches…" in the Git panel, or any commit with a branch or another commit from its menu in the Graph.
- Show the check results of a pull request, check it out, and comment on several lines at once, in a pull request review.
- Show changed images before and after the change, from the Git panel and in commits, comparisons and pull requests.
- Browse the web in a tab: turn on `browser.enabled`, then use `browser: open`. On macOS pages are shown by the system's WebKit (macOS 14 or later). On Linux they are shown by Chromium, which comes with Cheetah and adds about 330 MB. Sign-ins are kept until you delete the `browser` folder in `~/.local/share/cheetah`.
- Use more of the web in the browser on Linux: pages can ask questions, take uploads and download files to your Downloads folder, and you can find text, zoom, open a menu with the right mouse button, and type with an input method. Links that ask for a new window open in a new tab.
- Inspect web pages in the browser on Linux: `browser: toggle dev tools` (F12) or "Inspect" in the page's menu opens Chromium's developer tools beside the page.
- Open links from files, terminals and previews in Cheetah's own browser: set `browser.open_links` to `"local"` for pages on this computer, or to `"always"`.
- Keep browser tabs when a workspace reopens, with history (`browser: show history`), favorites (the star in the address bar, `browser: show favorites`) and address bar suggestions from both.
- Reload pages opened from files when a file in their folder changes (`browser.auto_reload`), hard reload, zoom, and find text in pages, on macOS.
- Show pages as a phone or tablet would with "Emulate Device…" in the page's menu, on macOS.
- Keep each site's answers to permission requests and certificate exceptions, manage them with `browser: manage site permissions`, keep each workspace's cookies apart with `browser.data_storage`, and clear them with "Clear Browsing Data".
- Open `localhost` pages of a project on an SSH server in the browser: the port is forwarded over the connection and the address stays the server's.
- Let agents use the browser: Claude Code, Codex, OpenCode and Antigravity can open, read, click, type in and take screenshots of pages in their own tabs (`agent_chat.browser_tools`), and pages, elements and console logs can be added to a chat from the page's menu.
- Preview Markdown as a web page beside the file with `markdown: open web preview`, scrolling with the editor.
- Switch from the Markdown preview back to the file with the pencil button in its toolbar, and open Markdown files in the editor from the project panel's "Open in Editor" while they open in the preview.
- Let extensions add commands to the palette, web page tabs and panels, and editors for their own file types.

## 1.9.1 - 2026-12-30

- Fix the file tree being covered when the Outline and Timeline sections are both open.
- Fix unreadable branch labels on yellow and other bright colors in the Graph.
- Fix `cheetah` refusing several `ssh://` paths on the same host in one command.
- Use less memory and CPU for open files in a git repository: the committed version is parsed only when its deleted lines are shown.
- Open a diff of many files with half the memory and a third less CPU: each file and its committed version are parsed only once the file is on screen.
- Use about half the memory with many tabs open: a file is parsed once its tab is shown, not when it opens in the background.

## 1.9.0 - 2026-12-29

- Rename the app to Cheetah, with its own icon, settings folder and `cheetah` command.
- Fix reversed Arabic text on Windows.
- Show the picker for Codex's async questions.
- Add a setting to disable extension auto-updates.
- Fix input method resetting on window switch on X11.
- Open another folder in the connected container or server.
- Make the Git panel work like VS Code's, with Staged Changes and Changes sections, and stage, unstage and discard buttons instead of checkboxes.
- Show the commit graph below the changes in the Git panel, in a section you can resize or collapse, instead of in a History tab.
- Add buttons to the Graph section to go to the current commit, fetch, pull, push and refresh.
- Turn on sticky scroll, bracket colors and the VS Code keymap by default.
- Show commits that are not pulled yet in the Graph section, in their own color.
- Add a button and the `diff_ignore_whitespace` setting to leave whitespace changes out of diffs.
- Peek at the definition or references of a symbol inside the current file.
- Show how many unchanged lines a file diff leaves out, with buttons to reveal them a few at a time.
- Show the current branch and the commits to pull and push in the status bar.
- List the commits that changed the open file in a Timeline section below the file tree.
- Step through the earlier versions of a file with buttons in its diff.
- Show the commits that changed the selected lines, from the right-click menu of the editor.
- Load large diffs faster on Linux computers without a graphics card.
- Load a long commit history in the Graph section in pages, as you scroll.
- Free memory after closing a Git diff on Linux.
- Keep commit messages next to the graph in the Graph section, as in VS Code, instead of leaving room for every lane in the history.
- Show the outline as a section of the file explorer, above the Timeline, instead of as a panel of its own.
- Use VS Code's font sizes by default: 13px in the sidebar and 12px in the editor.

## 1.8.1 - 2026-12-22

- Fix editor gutter diffs for git-crypt files in trusted worktrees.
- Show only unstaged changes in the file diff.
- Fix Attach to Running Container using the Windows Docker in a WSL window.
- Fix a new default Claude model showing as "Default (recommended)" in the model picker.

## 1.8.0 - 2026-12-11

- Fix Cmd+Delete not discarding a file diff in the git panel.
- Reduce redraws in the agent chat.
- Fix SSH connections failing when GitHub rate-limits.
- Fix extensions not finding programs on Windows when `PATH` is lowercase.
- Handle apostrophes in Windows install path.
- Fix saving files on sshfs-win drives.
- Add a command to copy selected text with its file path.
- Fix toasts covering the bottom panel.

## 1.7.0 - 2026-12-06

- Notify users on Wu <1.1.17 installed outside the default folder to manually update once.
- Fix files dragged in from another app being ignored.
- Fix Claude chat turns looking finished after a steer while the agent is still working.
- Send Ctrl+S and Ctrl+T to the terminal on Windows and Linux.
- Add attaching to a running container, from the remote projects window or the `projects: attach to running container` command.
- Port changes from Zed 1.23.0, 1.24.4, 1.25.3, and 1.26.2.
- Display agent chat errors in a single compact line.

## 1.6.0 - 2026-12-03

- Add support for opening projects in Dev Containers.
- Replace aws-lc with ring for https.
- Fix Chinese and other input methods stopping on Linux X11.
- Fix Node.js language servers failing in projects with old node versions pinned.
- Fix config files opening as JSON instead of JSONC.
- List Wu under Windows Settings > Apps > Default apps.
- Fix agent chats jumping when scrolling through a chat.

## 1.5.0 - 2026-11-22

- Add support for Antigravity.
- Thinner, rounded scrollbar in the editor.
- Much lower CPU use while agents are working, and smoother long chats.
- Agents left idle for 15 minutes are terminated till the next message is sent.
- Faster Git refresh and commit history in large repositories.
- Faster search panel on files with very long lines.
- Fix Mermaid rendering issues.

## 1.4.0 - 2026-11-21

- Support git ops like cherry-pick, merge, and squash.
- Add tree graph to Git panel's History.
- Support Mermaid diagrams in markdown preview.
- Faster startup when reopening long agent chats.
- Fix long file names stretching PDF and image tabs.
- Fix terminal not picking up new env vars without Wu restart on Windows.
- Show "Open with Wu" in context menu on Windows 11 when the classic Windows 10 menu is enabled.
- Respect the system's dark or light mode in the Windows installer.

## 1.3.0 - 2026-11-14

- Fix the Git panel's History tab opening at the oldest commit.
- Add touchscreen support on Linux and Windows.
- Fix the search panel's action buttons doing nothing when out of focus.
- Show a Repositories list in the Git panel when a project has more than one repository.
- Reorder project tabs in the title bar by dragging them.
- Give files associated with Wu on Windows distinct icons.

## 1.2.2 - 2026-11-11

- Fix the Git panel going stale after running git commands outside Wu.
- Fix new files ignoring the `line_ending` setting.
- Fix a console window opening on Windows when an agent starts.
- Fix OpenCode questions not showing a picker.
- Fix Wu crashing on startup on ARM Linux.
- List models in the model picker in the same order as the underlying agent.

## 1.2.1 - 2026-11-09

- Fix links and text selection in tables rendered in agent chat.
- Allow multiple tabs inside the agent chat side panel.
- Reduce quoted text bar's width.
- Close images in agent chat on background click.
- Make agent thinking indicator animation look more like Wu.

## 1.2.0 - 2026-11-08

- Add a side panel for agent chats.
- Fix voice dictation UI in agent chat.
- Fix window resize not persisting on Windows.
- Inter at 350 weight is now the new interface font.
- Bring in improvements and bug fixes from Zed v1.22.
- Fix background command indicator wrapping onto the next line.
- Fix thought process getting nested under two headers when there's nothing else in the group.

## 1.1.19 - 2026-11-07

- Fix jank in git panel's history.
- Improve agent chat input UI.
- Improve agent questions UX.
- Smaller download and install size on macOS.

| Binary | 1.1.18 (MB) | 1.1.19 (MB) | Change |
|---|---|---|---|
| Wu-aarch64.dmg | 86.8 | 72.2 | −17% |
| Wu-x86_64.dmg | 95.4 | 75.8 | −21% |

## 1.1.18 - 2026-11-06

- Smaller download and install size on Linux and Windows.

| Binary | 1.1.17 (MB) | 1.1.18 (MB) | Change |
|---|---|---|---|
| wu-linux-aarch64.tar.gz | 86.3 | 54.7 | −37% |
| wu-linux-x86_64.tar.gz | 89.4 | 57.8 | −35% |
| Wu-x86_64.exe | 53.6 | 39.6 | −26% |

## 1.1.17 - 2026-11-06

- Clearer message in Agent Chat when an agent isn't installed.
- Fixed the Windows installer putting Wu into Zed's folder, and Zed into Wu's, when both are installed.
- Fixed the Explorer "Open with Wu" menu showing Zed's title when Zed is installed.
- New `project_panel.open_mode` setting to open files in the Project panel with a double click. Possible values: `single_click` (default) and `double_click`.
- Write commit messages with agents from the Git panel.
- Commits in the Git panel's History now expand to list their changed files. Clicking a file follows `git_panel.entry_primary_click_action`.
- New `git.graph_date_format` setting to show Git Graph dates as `2026-11-04 16:14:00`. Possible values: `default` and `iso`.

## 1.1.16 - 2026-11-02

- Fix debug session picker overlapping the panel's tabs.
- Switching projects from the top-left menu keeps the previous projects open in the background.
- Easy switching between multiple open projects in a window.
- Open projects in the project menu show a dot while an agent is working or needs you.
- Clicking an agent notification switches to that chat's project.

## 1.1.15 - 2026-10-31

- Fixed Wu started from Raycast still getting Raycast's env in its shell.

## 1.1.14 - 2026-10-31

- Fixed the agent chat box jumping between one and two lines.
- Lines starting with `>` in agent chat messages now render as quotes on send.
- Forked chats are now numbered for distinction.
- Fixed projects opened from Raycast inheriting the launcher's env in their terminals.
- Fixed GPT-6.1-Sol missing from the Codex model list.

## 1.1.13 - 2026-10-28

- Subagents running in the background can now be expanded and observed via the background task indicator.
- On WSL2, Wu can now use the GPU when started with `WGPU_ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER=1`.
- In agent chat, SVG, BMP and TIFF files are now added as file references instead of being turned into PNG attachments.
- Added syntax highlighting for XML and SVG files.

## 1.1.12 - 2026-10-26

- Add support for Simplified Chinese (Preview).
- Cancelled messages in older Codex chats no longer offer Edit.
- Fixed agent chats with generated images jumping while you scroll.

## 1.1.11 - 2026-10-26

- You can now save important messages in agent chats for later.
- Wu Dark has a new solid look with softer colors. Previous Wu Dark is now `Wu Dark Translucent`.
- Typing `@` in an agent chat now shows more relevant file suggestions.
- Images in agent chats can now be downloaded.
- Fixed Perso-Arabic script and other text with raised or lowered letters looking scrambled on macOS.
- Cancelled messages can be edited and sent again, as long as the agent didn't make any changes.
- Line breaks in agent replies now show as written instead of running lines together.

## 1.1.10 - 2026-10-24

- Agent CLIs are now kept up to date by Wu.
- Agent chats are now restored on restart.
- Typing `@` in an agent chat now lists project's files right away.
- Typing `$` in a Claude Code chat now lists skills instead of only listing them on `/`.
- Files, commands and skills picked from the chat box menus show up as badges instead of plain text.
- Removed running shell commands by starting an agent chat message with `!`.
- Removed the checkout and branch picker from under the agent chat input.

## 1.1.9 - 2026-10-24

- Start a message with `!` in an agent chat to run it as a shell command.
- Images can now be dragged onto Wu's dock icon and dropped into one of its windows on macOS.
- Changing the permission mode now applies to the turn immediately instead of on the next message.
- Fixed long permission prompts pushing the Allow and Deny buttons off screen.
- Subagents and files referred in agent chats now open in a side pane instead of a new tab.
- The cursor in the agent chat box is thinner.

## 1.1.8 - 2026-10-20

- Fixed "Dock Right" not moving the agent panel.

## 1.1.7 - 2026-10-15

- Fixed Codex bundled with the ChatGPT desktop app not found.
- Chats can now be renamed from their tabs.
- Tables in agent replies can be copied as markdown.
- Fixed Claude Code chats that seemed stuck.
- OpenCode chats now pick up the name OpenCode gives them.

## 1.1.6 - 2026-10-11

- Added "Pull From" to the Git sync menu, so you can pull any branch from any remote.
- Fixed the Git sync button spinning forever after closing the remote picker.
- Update the source address for auto-updates.

## 1.1.5 - 2026-10-09

- Fixed Codex computer use being blocked.
- Claude Code chats can now use your Chrome browser through the Claude in Chrome extension.
- Opening an empty folder in the file tree now shows an "Empty" line under it.
- Claude Code skills in the chat's / menu now have their own icon, so they're easy to tell apart from commands.
- Added an Enable Agent Chat setting. Turn it off to hide the agent panel and everything agent-releated.
- Added more configuration options for agent chats to Settings.
- Wu now asks before quitting or restarting while an agent is working.
- Added "Continue Saved Chat" to the new chat menu, which picks up a chat you started in a CLI.
- Added settings to hide Claude Code, Codex or OpenCode from the new chat menu.
- Desktop notifications for agent chats are now off by default. On macOS, turning them on opens system preferences to allow Wu's notifications.
- Removed Claude Code's settings and info commands like /model, /usage and /context from the chat's / menu.


## 1.1.4 - 2026-10-08

- Made the time on agent chats in the sidebar easier to read.
- Fixed error and warning popups in the editor being see-through and hard to read in Wu Dark.
- Cleaned up the context menu options in the agent chat sidebar.
- Forked chats now continue from a real copy of the agent's own session.
- User messages in agent chats can now be selected and copied in part.
- Fixed open files sometimes not coming back when reopening a project.

## 1.1.3 - 2026-10-06

- Support for Intel Macs.
- Fixed subagent tabs not showing the working indicator while a background subagent was still running.
- Hovering the running command or agent indicator under the chat box now shows what's running in a tooltip.
- The title bar and status bar in Wu Dark now have the same tint as the panels.
- Fixed the working indicator in agent chats not coming back when the agent picks up again after a background process finishes.
- Agent Chat now supports OpenCode.
- The line number gutter is more compact.
- The activity bar can sit on the right side of the window. Set it with `activity_bar.position` or in Settings.
- A little more space between the activity bar icons.
- Activity bar icons now follow the UI font size by default.
- Fixed the side panel jumping wider when you start resizing it.
- Users can now choose permission modes from the model picker.
- Improve Wu Light's interface colors.

## 1.1.2 - 2026-10-05

- Fixed images dropped onto an agent chat opening in a preview instead of being attached.
- When an agent is waiting on a background command or subagent, the bar under the chat box shows what's running and for how long.
- Search inside an open agent chat with the Find bar (Cmd-F, or Ctrl-F on Windows and Linux).
- Fixed macOS asking Wu for access to Desktop, Documents and Photos when agent chat looked up the available models.
- Fixed the tab and the split and zoom buttons flickering after clicking into a chat message and scrolling away from it.
- Fixed empty thought blocks in agent chats.
- Thoughts in agent chats stay collapsed until you open them.
- Claude models now use their largest context window by default, and Wu picks up the available sizes from Claude Code.
- Agent notifications now use the system's native notifications.
- In the model picker, effort is set with a slider and context window show every choice as a button.
- Fixed the dark bar that showed at the top of the file tree when scrolling in Wu themes.
- The sidebar, activity bar and tab bar in Wu Light now have solid colors.
- Fixed the context window and plan usage popups in agent chats staying open when clicking elsewhere.
- Removed the options menu from the top of the agent chat sidebar.
- Agent chats in the sidebar no longer repeat the project name on every row, so the list is shorter and easier to scan.
- The agent chat sidebar now uses the same background as the other panels in every theme.

## 1.1.1 - 2026-10-05

- `/compact` and other slash commands now work mid-conversation in Claude chats.
- The chat shows "Compacting conversation…" while the agent compacts and the context ring updates right after.
- Long agent chats scroll smoothly and typing in the chat box feels instant, since only the messages on screen are drawn.
- Fixed a black bar at the top of the file tree when scrolling with the Wu themes.
- Fixed text in the chat box being hard to read after switching between Wu Dark and Wu Light.

## 1.1.0 - 2026-10-04

- The activity bar's icon size is now configurable in settings and via the `activity_bar.icon_size` property.
- New Wu Light and Wu Dark themes.
- Symbols is the new default icon theme.
- Geist is the new interface font, and JetBrains Mono is the new code font.
- Redesigned tabs.
- New Agent Chat panel in the activity bar. Chat with Claude Code or Codex using the CLIs you already have installed and signed in; no API keys needed.
- Agent chats support slash commands, `@` file mentions and `$` skills, with a menu that completes them as you type.
- Attach images to a message by pasting, dropping or using the paperclip button.
- The chat sidebar has pins, custom sections, an archive, search and grouping by project. Chats can be forked, and side chats open next to the main one.
- Wu can play a sound and show a notification when the agent finishes, needs your input or hits an error.
- Voice dictation in the chat box, using a local speech model that downloads on first use.
- New Agent Chat page in settings.
- Idle windows on macOS stop redrawing until something changes, which saves power.
- Fixed some list scrolling glitches and images that were sized wrongly in some layouts.

## 1.0.10 - 2026-09-26

- Project search uses much less memory. Files in the results are only parsed for syntax highlighting once they're shown on screen.
- Breadcrumbs and sticky headers fill in as soon as a newly opened file finishes parsing, instead of waiting for the cursor to move.
- Selected files in lists like the project panel stand out more in the Catppuccin themes.
- Fixed a crash when uninstalling an extension whose theme has the same name as a built-in theme.
- Opening a result from the search panel highlights the matches in that file the same way in-file search does.
- Fixed cursor and scroll positions sometimes not being saved for files that were just opened.

## 1.0.9 - 2026-09-20

- Files copied in the project panel can now be pasted into another Wu window or into other apps.
- Closing the last tab keeps the window open by default.
- The project panel context menu has a Get Info item (Properties on Windows and Linux) that shows a file or folder's path, size, created and modified dates, and permissions.
- Removed the bundled Ayu and Gruvbox themes.

## 1.0.8 - 2026-09-12

- Material Icon Theme is now the default icon theme, with light and dark variants that follow the theme mode.
- Synced with Zed 1.19.2: multi-select in the Git panel, automatic language detection for untitled buffers, project search on type, recency-sorted command palette, the `reveal_if_open` setting, and many fixes.
- Removed "Delete Permanently" from the project panel context menu. Delete always moves to the Trash.
- Right-clicking the empty space below the file tree now opens the context menu.
- Tabs for files that no longer exist show "File not found. It was deleted or moved." without offering to recreate the file.
- Release builds compile every crate as a single codegen unit again for better runtime performance.

## 1.0.7 - 2026-09-11

- Files that were deleted while Wu was closed reopen as strikethrough tabs with a "file not found" message instead of a blank editor.
- Tabs show the file's icon before its name.
- The project panel's Delete action moves files to the Trash, with a separate Delete Permanently option.
- Activity bar icons match VS Code's, with more vertical spacing, and all left-dock panels share one width.
- Search moved into its own panel, and activity bar items can be reordered.
- The file tree scrolls a little past its last entry.
