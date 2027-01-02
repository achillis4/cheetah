//! Sounds for what a line holds, for those who can't see its markers.

use gpui::{AppContext as _, Context, Window};
use language::DiagnosticSeverity;
use multi_buffer::{MultiBufferRow, ToPoint as _};
use settings::Settings as _;
use text::Point;
use util::ResultExt as _;

use crate::{Editor, EditorSettings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineSignal {
    Error,
    Warning,
    Breakpoint,
    Folded,
}

impl LineSignal {
    fn play(self, window: &Window, cx: &mut Context<Editor>) {
        // A test has no speakers, and its executor doesn't run other programs.
        if cfg!(test) {
            return;
        }
        if cfg!(target_os = "macos") {
            let sound = match self {
                LineSignal::Error => "Basso",
                LineSignal::Warning => "Funk",
                LineSignal::Breakpoint => "Pop",
                LineSignal::Folded => "Tink",
            };
            cx.background_spawn(async move {
                util::command::new_command("afplay")
                    .arg(format!("/System/Library/Sounds/{sound}.aiff"))
                    .status()
                    .await
                    .log_err();
            })
            .detach();
        } else {
            window.play_system_bell();
        }
    }
}

impl Editor {
    /// Plays the sound for the cursor's line when the cursor arrives on it.
    pub(crate) fn signal_cursor_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !EditorSettings::get_global(cx).accessibility_sounds || !self.mode.is_full() {
            return;
        }
        let snapshot = self.snapshot(window, cx);
        let buffer = snapshot.buffer_snapshot();
        let row = self.selections.newest_anchor().head().to_point(&buffer).row;
        if self.signaled_row == Some(row) {
            return;
        }
        self.signaled_row = Some(row);

        let line = Point::new(row, 0)..Point::new(row, buffer.line_len(MultiBufferRow(row)));
        let severity = buffer
            .diagnostics_in_range::<Point>(line)
            .map(|entry| entry.diagnostic.severity)
            // The most severe is the smallest.
            .min();
        let signal = if severity == Some(DiagnosticSeverity::ERROR) {
            Some(LineSignal::Error)
        } else if severity == Some(DiagnosticSeverity::WARNING) {
            Some(LineSignal::Warning)
        } else if self.breakpoint_at_row(row, window, cx).is_some() {
            Some(LineSignal::Breakpoint)
        } else {
            snapshot
                .is_line_folded(MultiBufferRow(row))
                .then_some(LineSignal::Folded)
        };
        self.last_signal = signal;
        if let Some(signal) = signal {
            signal.play(window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use text::Point;

    use super::*;
    use crate::{
        MoveDown, MoveUp,
        editor_tests::{init_test, update_test_editor_settings},
        test::editor_test_context::EditorTestContext,
    };

    #[gpui::test]
    async fn test_line_sounds(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        update_test_editor_settings(cx, &|settings| settings.accessibility_sounds = Some(true));
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("ˇone\nfn f() {\n    two\n}\n");
        cx.update_editor(|editor, window, cx| {
            editor.fold_ranges(vec![Point::new(1, 8)..Point::new(3, 0)], false, window, cx);
            editor.move_down(&MoveDown, window, cx);
            assert_eq!(editor.last_signal, Some(LineSignal::Folded));
            editor.move_up(&MoveUp, window, cx);
            assert_eq!(editor.last_signal, None);
        });
    }
}
