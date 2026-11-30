use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    Frame,
};

use crate::ui::helpers::{button_style, format_breadcrumbs, put_str, render_hline};
use crate::{
    App, PressedButton, C_BTN_SYNC_BG, C_BTN_SYNC_FG, C_FG, C_FG_DIM, C_GIT_MOD, SPINNER,
};

/// Render the top header bar: breadcrumbs on the left, branch + sync button on
/// the right. Writes `app.sync.rect` (used by mouse click hit-testing) and
/// advances `app.sync.spinner_frame` while the sync thread is running.
pub(crate) fn draw_header(f: &mut Frame, header: Rect, app: &mut App) {
    let y = header.y;
    render_hline(f, Rect { y: header.y + 1, height: 1, ..header });

    let git_left = draw_git_right(f, header, app);
    let breadcrumb_max = (git_left.saturating_sub(header.x + 1)) as usize;
    let (bc_prefix, bc_active) = format_breadcrumbs(&app.cwd, breadcrumb_max);
    let bc_x = put_str(
        f, header.x + 1, y, git_left, &bc_prefix,
        Style::default().fg(C_FG_DIM),
    );
    put_str(
        f, bc_x, y, git_left, &bc_active,
        Style::default().fg(C_FG).add_modifier(Modifier::BOLD),
    );
}

/// Render `[op-badge] [branch] [stash] [sync-button]` right-aligned in
/// `header`. The op badge is the in-progress repository operation (MERGING,
/// REBASING 2/5, …); the stash segment is `*N` when stashes exist. Writes
/// `app.sync.rect` when the sync button is clickable and advances
/// `spinner_frame` while `sync.running`. The branch name itself is a button
/// (VSCode's status-bar pattern): writes `app.switch.rect`, presses via
/// `PressedButton::Branch`, opens the branch picker on click; while a branch
/// switch runs it shows the shared spinner instead and is not clickable.
/// Returns the leftmost x actually touched (so callers can place extra text
/// to the left of it). If no repo is present, renders nothing and returns
/// `header.right()` unchanged.
pub(crate) fn draw_git_right(f: &mut Frame, header: Rect, app: &mut App) -> u16 {
    let y = header.y;
    let right = header.right();
    app.sync.rect = Rect::default();
    app.switch.rect = Rect::default();
    let Some(branch) = app.git.branch.as_ref() else {
        return right;
    };

    let op_text = match app.git.op {
        Some(ref op) => format!(" {op} "),
        None => String::new(),
    };
    let branch_text = if app.switch.running {
        let ch = SPINNER[app.switch.spinner_frame % SPINNER.len()];
        app.switch.spinner_frame = app.switch.spinner_frame.wrapping_add(1);
        format!("  {ch} {branch} ")
    } else {
        format!("  {branch} ")
    };
    let stash_text = if app.git.stash_count > 0 {
        format!("*{} ", app.git.stash_count)
    } else {
        String::new()
    };
    let (sync_text, ahead, behind) = match app.git.ahead_behind {
        Some((a, b)) if app.sync.running => {
            let ch = SPINNER[app.sync.spinner_frame % SPINNER.len()];
            app.sync.spinner_frame = app.sync.spinner_frame.wrapping_add(1);
            (format!(" {ch} "), a, b)
        }
        Some((a, b)) => (format!(" {b}\u{2193} {a}\u{2191} "), a, b),
        None => (String::new(), 0, 0),
    };

    let total_w = op_text.chars().count()
        + branch_text.chars().count()
        + stash_text.chars().count()
        + sync_text.chars().count();
    let mut gx = right.saturating_sub(total_w as u16 + 1);
    let left_start = gx;
    if !op_text.is_empty() {
        gx = put_str(
            f, gx, y, right, &op_text,
            Style::default().fg(C_GIT_MOD).add_modifier(Modifier::BOLD),
        );
    }
    let bx0 = gx;
    let branch_pressed = app.sel.pressed_button == Some(PressedButton::Branch);
    gx = put_str(
        f, gx, y, right, &branch_text,
        if branch_pressed {
            Style::default().fg(C_FG).add_modifier(Modifier::REVERSED)
        } else {
            Style::default().fg(C_FG)
        },
    );
    if !app.git_mutation_busy() {
        app.switch.rect = Rect::new(bx0, y, gx.saturating_sub(bx0), 1);
    }
    if !stash_text.is_empty() {
        gx = put_str(f, gx, y, right, &stash_text, Style::default().fg(C_FG_DIM));
    }
    if !sync_text.is_empty() {
        let x0 = gx;
        if app.sync.running {
            let _ = put_str(
                f, gx, y, right, &sync_text,
                button_style(C_BTN_SYNC_FG, C_BTN_SYNC_BG, true),
            );
        } else if ahead > 0 || behind > 0 {
            let pressed = app.sel.pressed_button == Some(PressedButton::Sync);
            let end = put_str(
                f, gx, y, right, &sync_text,
                button_style(C_BTN_SYNC_FG, C_BTN_SYNC_BG, pressed),
            );
            if !app.git_mutation_busy() {
                app.sync.rect = Rect::new(x0, y, end - x0, 1);
            }
        } else {
            let _ = put_str(
                f, gx, y, right, &sync_text, Style::default().fg(C_FG_DIM),
            );
        }
    }
    left_start
}
