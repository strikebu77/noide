use ratatui::{layout::Rect, Frame};

use crate::ui::helpers::{render_confirm_delete, render_confirm_dialog, render_confirm_discard, truncate_name};
use crate::{App, C_BTN_DISCARD_BG, C_BTN_DISCARD_FG, C_BTN_SYNC_BG, C_BTN_SYNC_FG, C_GIT_DEL};

/// Render any active confirmation/error dialog overlay.
///
/// AGENTS.md invariant #4: this MUST be the last rendering call in `draw()` so
/// dialogs overlay all other content.
pub(crate) fn draw_dialogs(f: &mut Frame, area: Rect, app: &App) {
    if let Some((repo, enable)) = &app.dialog.confirm_auto_fetch {
        let title = if *enable { "Trust this repo for background git fetch?" } else { "Disable background git fetch?" };
        let path = truncate_name(&repo.worktree.to_string_lossy(), 48);
        render_confirm_dialog(f, area, title, &path, &[("y", " confirm  "), ("Esc", " cancel")],
            C_BTN_SYNC_FG, C_BTN_SYNC_BG);
    }
    if let Some((ref rel_path, _)) = app.dialog.confirm_discard {
        render_confirm_discard(f, area, &rel_path.to_string_lossy());
    }
    if let Some(discard) = &app.dialog.confirm_discard_hunk {
        let filename = discard.path.file_name().unwrap_or(discard.path.as_os_str());
        let display_name = truncate_name(&filename.to_string_lossy(), 40);
        let title = format!("Discard hunk {} in {display_name}?", discard.index + 1);
        render_confirm_dialog(
            f, area, &title, "This cannot be undone.",
            &[("y", " confirm  "), ("Esc", " cancel")],
            C_BTN_DISCARD_FG, C_BTN_DISCARD_BG,
        );
    }
    if let Some(target) = &app.dialog.confirm_delete {
        render_confirm_delete(f, area, &target.rel_path.to_string_lossy(), target.is_dir());
    }
    if let Some(ref msg) = app.dialog.error {
        render_confirm_dialog(
            f, area, msg, "",
            &[("Enter", " dismiss")],
            C_GIT_DEL, C_BTN_DISCARD_BG,
        );
    }
    if let Some((_, reason)) = &app.dialog.confirm_auth {
        // Actionable credentials prompt: Enter hands the terminal to git/ssh for
        // a native passphrase/password entry (see ExitState::auth_retry). The
        // reason (already capped upstream) is the red subtitle.
        let subtitle: String = reason.chars().take(50).collect();
        render_confirm_dialog(
            f, area,
            "Git authentication failed.",
            &subtitle,
            &[("Enter", " unlock & sync  "), ("Esc", " cancel")],
            C_BTN_SYNC_FG, C_BTN_SYNC_BG,
        );
    }
}
