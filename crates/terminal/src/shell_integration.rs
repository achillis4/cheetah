//! Shells run a small script of ours, which marks the prompts and reports how the commands ended.
//!
//! The marks travel as links on the text of the prompt, so that they stay in place when the
//! terminal scrolls and changes size. The results come as window titles, which arrive in order
//! with the rest of the output.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use collections::{BTreeMap, HashMap};
use task::Shell;
use util::shell::get_system_shell;

const LINK_PREFIX: &str = "cheetah-prompt:";
const TITLE_PREFIX: &str = "cheetah-exit:";
const BASH_SCRIPT: &str = "bash/cheetah.bash";
const MAX_RESULTS: u64 = 20_000;

/// The start of a prompt. The numbers go up by one for every prompt of the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prompt {
    pub line: i32,
    pub number: u64,
}

/// A prompt whose command has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FinishedCommand {
    pub line: i32,
    pub number: u64,
    pub exit_code: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NearbyCommand {
    Previous,
    Next,
}

pub(crate) fn prompt_number(link: &str) -> Option<u64> {
    link.strip_prefix(LINK_PREFIX)?.parse().ok()
}

pub(crate) fn is_prompt_link(link: &str) -> bool {
    link.starts_with(LINK_PREFIX)
}

#[derive(Debug, Default)]
pub(crate) struct CommandResults {
    exit_codes: BTreeMap<u64, i32>,
}

pub(crate) enum TitleMeaning {
    Title,
    Result,
    /// A program restored the title from before it started, and that was one of our reports.
    NoTitle,
}

impl CommandResults {
    pub(crate) fn read_title(&mut self, title: &str) -> TitleMeaning {
        let Some(report) = title.strip_prefix(TITLE_PREFIX) else {
            return TitleMeaning::Title;
        };
        let Some((number, exit_code)) = report.split_once(':').and_then(|(number, exit_code)| {
            Some((number.parse::<u64>().ok()?, exit_code.parse::<i32>().ok()?))
        }) else {
            return TitleMeaning::NoTitle;
        };
        if self.exit_codes.insert(number, exit_code).is_some() {
            return TitleMeaning::NoTitle;
        }
        self.exit_codes = self
            .exit_codes
            .split_off(&number.saturating_sub(MAX_RESULTS));
        TitleMeaning::Result
    }

    pub(crate) fn finished(&self, prompts: &[Prompt]) -> Vec<FinishedCommand> {
        prompts
            .iter()
            .filter_map(|prompt| {
                Some(FinishedCommand {
                    line: prompt.line,
                    number: prompt.number,
                    exit_code: *self.exit_codes.get(&prompt.number)?,
                })
            })
            .collect()
    }
}

/// Makes the shell run our script, if there is one for it. The scripts are written to `directory`.
pub fn integrate(
    shell: Shell,
    environment: &mut HashMap<String, String>,
    directory: &Path,
) -> Result<Shell> {
    let (program, arguments) = match &shell {
        Shell::System => (get_system_shell(), &[][..]),
        Shell::Program(program) => (program.clone(), &[][..]),
        Shell::WithArguments { program, args, .. } => (program.clone(), args.as_slice()),
    };
    let variable = |environment: &HashMap<String, String>, name: &str| {
        environment
            .get(name)
            .cloned()
            .or_else(|| std::env::var(name).ok())
    };
    let name = Path::new(&program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    match name {
        "bash" => {
            let login = match arguments {
                // Terminals start login shells on macOS.
                [] => cfg!(target_os = "macos"),
                [argument] if argument == "-l" || argument == "--login" => true,
                _ => return Ok(shell),
            };
            let script = write_script(
                directory,
                BASH_SCRIPT,
                include_str!("shell_integration/bash.sh"),
            )?;
            if login {
                environment.insert("CHEETAH_SHELL_LOGIN".into(), "1".into());
            }
            let title_override = match &shell {
                Shell::WithArguments { title_override, .. } => title_override.clone(),
                _ => None,
            };
            return Ok(Shell::WithArguments {
                program,
                args: vec!["--rcfile".into(), script.to_string_lossy().into_owned()],
                title_override,
            });
        }
        "zsh" => {
            write_script(
                directory,
                "zsh/.zshenv",
                include_str!("shell_integration/zsh.zsh"),
            )?;
            if let Some(original) = variable(environment, "ZDOTDIR") {
                environment.insert("CHEETAH_ZDOTDIR".into(), original);
            }
            environment.insert(
                "ZDOTDIR".into(),
                directory.join("zsh").to_string_lossy().into_owned(),
            );
        }
        "fish" => {
            write_script(
                directory,
                "fish/vendor_conf.d/cheetah.fish",
                include_str!("shell_integration/fish.fish"),
            )?;
            let directory = directory.to_string_lossy().into_owned();
            let others = variable(environment, "XDG_DATA_DIRS")
                .filter(|others| !others.is_empty())
                .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
            environment.insert("XDG_DATA_DIRS".into(), format!("{directory}:{others}"));
            environment.insert("CHEETAH_FISH_DATA_DIR".into(), directory);
        }
        _ => {}
    }
    Ok(shell)
}

fn write_script(directory: &Path, name: &str, text: &str) -> Result<PathBuf> {
    let path = directory.join(name);
    if std::fs::read_to_string(&path).is_ok_and(|existing| existing == text) {
        return Ok(path);
    }
    let parent = path.parent().context("script without a directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {parent:?}"))?;
    std::fs::write(&path, text).with_context(|| format!("writing {path:?}"))?;
    Ok(path)
}

/// The arguments of a process, without the ones from `integrate`.
pub(crate) fn arguments_to_show(argv: &[String]) -> Vec<&str> {
    let arguments = argv.iter().skip(1).map(String::as_str).collect::<Vec<_>>();
    match arguments.as_slice() {
        ["--rcfile", script, rest @ ..] if Path::new(script).ends_with(BASH_SCRIPT) => {
            rest.to_vec()
        }
        _ => arguments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        TerminalBounds, TerminalBuilder,
        terminal_settings::{AlternateScroll, CursorShape},
    };
    use gpui::{
        AppContext as _, Entity, TestAppContext, VisualTestContext, bounds, point, px, size,
    };
    use std::time::Duration;
    use util::paths::PathStyle;

    fn terminal<'a>(
        output: &str,
        cx: &'a mut TestAppContext,
    ) -> (Entity<crate::Terminal>, &'a mut VisualTestContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let window = cx.add_empty_window();
        let builder = window.update(|window, cx| {
            TerminalBuilder::new_display_only(
                CursorShape::default(),
                AlternateScroll::On,
                None,
                window.window_handle().window_id().as_u64(),
                cx.background_executor(),
                PathStyle::local(),
            )
        });
        let terminal = window.new(|cx| builder.subscribe(cx));
        terminal.update(window, |terminal, _| {
            terminal.set_size(TerminalBounds::new(
                px(20.),
                px(10.),
                bounds(point(px(0.), px(0.)), size(px(400.), px(200.))),
            ));
        });
        write(&terminal, "", window);
        write(&terminal, output, window);
        (terminal, window)
    }

    fn write(terminal: &Entity<crate::Terminal>, output: &str, cx: &mut VisualTestContext) {
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(output.replace('\n', "\r\n").as_bytes(), cx)
        });
        cx.run_until_parked();
        terminal.update_in(cx, |terminal, window, cx| terminal.sync(window, cx));
    }

    fn prompt(number: u64) -> String {
        format!("\x1b]8;id=cheetah-{number};{LINK_PREFIX}{number}\x07~/code\n$ \x1b]8;;\x07")
    }

    fn result(number: u64, exit_code: i32) -> String {
        format!("\x1b]2;{TITLE_PREFIX}{number}:{exit_code}\x07")
    }

    fn finished(terminal: &Entity<crate::Terminal>, cx: &mut VisualTestContext) -> Vec<(i32, i32)> {
        terminal.read_with(cx, |terminal, _| {
            terminal
                .finished_commands()
                .iter()
                .map(|command| (command.line, command.exit_code))
                .collect()
        })
    }

    #[gpui::test]
    fn test_marks_follow_the_prompts(cx: &mut TestAppContext) {
        let output = [
            prompt(1),
            "true\n".into(),
            result(1, 0),
            // An empty line is not a command.
            prompt(2),
            "\n".into(),
            prompt(3),
            "printf x\nx".into(),
            result(3, 7),
            prompt(4),
        ]
        .concat();
        let (terminal, cx) = terminal(&output, cx);
        assert_eq!(finished(&terminal, cx), [(0, 0), (4, 7)]);

        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.breadcrumb_text, "");
            // The marks are not links to click.
            assert!(
                terminal
                    .last_content
                    .cells
                    .iter()
                    .all(|cell| cell.hyperlink().is_none())
            );
        });

        let rows = terminal.read_with(cx, |terminal, _| terminal.last_content.screen_lines);
        write(&terminal, &"\n".repeat(rows), cx);
        assert_eq!(finished(&terminal, cx), []);

        let top_line = |terminal: &Entity<crate::Terminal>, cx: &mut VisualTestContext| {
            terminal.update_in(cx, |terminal, window, cx| {
                terminal.sync(window, cx);
                terminal.last_content.display_offset as i32
            })
        };
        let bottom = top_line(&terminal, cx);
        assert_eq!(bottom, 0);
        let mut offsets = Vec::new();
        for command in [
            NearbyCommand::Previous,
            NearbyCommand::Previous,
            NearbyCommand::Next,
            NearbyCommand::Next,
        ] {
            assert!(terminal.update(cx, |terminal, _| terminal.scroll_to_command(command)));
            offsets.push(top_line(&terminal, cx));
        }
        let [last, second_to_last, ..] = offsets.as_slice() else {
            unreachable!()
        };
        assert!(*last > 0 && last < second_to_last, "{offsets:?}");
        assert_eq!(offsets[2..], [*last, 0]);
    }

    #[gpui::test]
    fn test_other_titles_and_links_still_work(cx: &mut TestAppContext) {
        let (terminal, cx) = terminal(
            "\x1b]2;vim\x07\x1b]8;;https://example.com\x07link\x1b]8;;\x07",
            cx,
        );
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.breadcrumb_text, "vim");
            assert!(terminal.last_content.cells[0].hyperlink().is_some());
        });
        // What restoring the title does when the last one was a report.
        write(&terminal, &result(1, 0), cx);
        write(&terminal, &result(1, 0), cx);
        terminal.update(cx, |terminal, _| {
            assert_eq!(terminal.breadcrumb_text, "");
            assert!(!terminal.scroll_to_command(NearbyCommand::Previous));
        });
    }

    #[test]
    fn test_integrating_shells() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name).to_string_lossy().into_owned();
        let integrate = |shell: Shell, environment: &[(&str, &str)]| {
            let mut environment = environment
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect::<HashMap<_, _>>();
            let shell = super::integrate(shell, &mut environment, directory.path()).unwrap();
            (shell, environment)
        };
        let with_arguments = |program: &str, arguments: &[&str]| Shell::WithArguments {
            program: program.to_string(),
            args: arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect(),
            title_override: None,
        };

        let script = path(BASH_SCRIPT);
        let (shell, environment) = integrate(with_arguments("/bin/bash", &["--login"]), &[]);
        assert_eq!(shell, with_arguments("/bin/bash", &["--rcfile", &script]));
        assert!(Path::new(&script).exists());
        assert_eq!(environment["CHEETAH_SHELL_LOGIN"], "1");
        let argv = ["bash", "--rcfile", &script].map(|argument| argument.to_string());
        assert_eq!(arguments_to_show(&argv), Vec::<&str>::new());

        let other = with_arguments("/bin/bash", &["-c", "make"]);
        assert_eq!(integrate(other.clone(), &[]), (other, HashMap::default()));
        let argv = ["bash", "-c", "make"].map(|argument| argument.to_string());
        assert_eq!(arguments_to_show(&argv), ["-c", "make"]);

        let zsh = Shell::Program("/usr/bin/zsh".to_string());
        let (shell, environment) = integrate(zsh.clone(), &[("ZDOTDIR", "/home/me/zsh")]);
        assert_eq!(shell, zsh);
        assert_eq!(environment["ZDOTDIR"], path("zsh"));
        assert_eq!(environment["CHEETAH_ZDOTDIR"], "/home/me/zsh");
        assert!(directory.path().join("zsh/.zshenv").exists());

        let fish = Shell::Program("fish".to_string());
        let (shell, environment) = integrate(fish.clone(), &[("XDG_DATA_DIRS", "/a:/b")]);
        assert_eq!(shell, fish);
        assert_eq!(
            environment["XDG_DATA_DIRS"],
            format!("{}:/a:/b", path("")).replace("/:", ":")
        );
        assert!(
            directory
                .path()
                .join("fish/vendor_conf.d/cheetah.fish")
                .exists()
        );
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn test_bash_reports_its_commands(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        // Comes with its own hook, and with a prompt that takes two lines.
        std::fs::write(
            directory.path().join(".bashrc"),
            "PROMPT_COMMAND='last=$?;'\nPS1='[$last]\\n$ '\n",
        )
        .unwrap();
        let mut environment = HashMap::from_iter([(
            "HOME".to_string(),
            directory.path().to_string_lossy().into_owned(),
        )]);
        let shell = integrate(
            Shell::Program("/bin/bash".to_string()),
            &mut environment,
            directory.path(),
        )
        .unwrap();
        let builder = cx
            .update(|cx| {
                let settings = settings::SettingsStore::test(cx);
                cx.set_global(settings);
                TerminalBuilder::new(
                    None,
                    crate::TerminalMode::interactive(),
                    shell,
                    environment,
                    CursorShape::default(),
                    AlternateScroll::On,
                    None,
                    Vec::new(),
                    Duration::ZERO,
                    false,
                    0,
                    cx,
                    Vec::new(),
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        let terminal = cx.new(|cx| builder.subscribe(cx));
        terminal.update(cx, |terminal, _| {
            terminal.input(b"true\n\n(exit 3)\n".to_vec());
        });
        // The output comes from a real process, but it is read on the clock of the test.
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(20));
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            if terminal.read_with(cx, |terminal, _| {
                terminal.command_results.exit_codes.len() == 2
            }) {
                break;
            }
        }
        terminal.read_with(cx, |terminal, _| {
            let exit_codes = &terminal.command_results.exit_codes;
            assert_eq!(exit_codes.iter().collect::<Vec<_>>(), [(&1, &0), (&3, &3)]);
        });
    }
}
