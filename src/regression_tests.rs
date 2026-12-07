use super::*;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::test_support::{TestDir, git as git_cmd};

#[test]
fn auto_fetch_requires_confirmation_for_each_repository() {
    use crate::git::autofetch::AutoFetchRepo;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let first = TestDir::git();
    let second = TestDir::git();
    let settings_dir = TestDir::new();
    let settings = settings_dir.0.join("noide/auto-fetch.conf");
    let mut app = first.app();
    app.sync.auto_fetch_settings = Some(settings.clone());
    let key = |app: &mut App, code| input::process_key(app, KeyEvent::new(code, KeyModifiers::NONE));

    key(&mut app, KeyCode::Char('f'));
    key(&mut app, KeyCode::Esc);
    assert!(AutoFetchRepo::approved(&first.0, &settings).is_none());
    key(&mut app, KeyCode::Char('f'));
    key(&mut app, KeyCode::Char('y'));
    assert!(app.sel.copy_requested.is_none());
    assert!(AutoFetchRepo::approved(&first.0, &settings).is_some(), "{:?}", app.dialog.error);
    assert!(AutoFetchRepo::approved(&second.0, &settings).is_none());
    key(&mut app, KeyCode::Char('а'));
    key(&mut app, KeyCode::Char('н'));
    assert!(AutoFetchRepo::approved(&first.0, &settings).is_none());
}

#[test]
fn russian_shortcuts_in_the_browser_and_log() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers as Mods};

    let repo = TestDir::with_initial_commit();
    let file = Path::new("file.txt");
    fs::write(repo.join(file), "text\n").unwrap();
    let mut app = repo.app_with_status();
    app.state.select(app.find_unified_index(file, false));
    let press = |app: &mut App, ch, modifiers| {
        input::process_key(app, KeyEvent::new(KeyCode::Char(ch), modifiers))
    };

    press(&mut app, 'н', Mods::NONE);
    assert!(matches!(app.sel.copy_requested.take(), Some(CopyRequest::Path(path)) if path == file));
    press(&mut app, 'Н', Mods::SHIFT);
    assert!(matches!(app.sel.copy_requested.take(), Some(CopyRequest::Path(path)) if path == repo.join(file)));

    press(&mut app, 'п', Mods::SHIFT);
    assert!(app.git_mode.active);
    let selection = Selection { anchor: (2, 1), end: (3, 1) };
    app.sel.selection = Some(selection);
    press(&mut app, 'с', Mods::CONTROL);
    assert!(matches!(app.sel.copy_requested.take(), Some(CopyRequest::Selection(s)) if s == selection));
    assert!(!press(&mut app, 'й', Mods::NONE));
    assert!(!app.git_mode.active);
    assert!(press(&mut app, 'й', Mods::NONE));
}

#[test]
fn russian_shortcuts_preserve_search_and_picker_text() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers as Mods};

    let repo = TestDir::with_initial_commit();
    let mut app = repo.app_with_status();
    let press = |app: &mut App, ch, modifiers| {
        input::process_key(app, KeyEvent::new(KeyCode::Char(ch), modifiers));
    };

    press(&mut app, 'и', Mods::NONE);
    assert!(app.picker.open);
    press(&mut app, 'а', Mods::NONE);
    press(&mut app, 'Я', Mods::SHIFT);
    assert_eq!(app.picker.query, "аЯ");

    press(&mut app, 'А', Mods::SHIFT);
    assert!(app.search.active);
    press(&mut app, 'А', Mods::SHIFT);
    press(&mut app, 'г', Mods::NONE);
    assert_eq!(app.search.query, "Аг");
    app.force_full_redraw = false;
    press(&mut app, 'д', Mods::CONTROL);
    assert!(app.force_full_redraw);
    press(&mut app, 'г', Mods::CONTROL);
    assert!(app.search.query.is_empty());
    assert_eq!(app.search.cursor, 0);

    input::process_key(&mut app, KeyCode::Esc.into());
    assert!(app.picker.open);
    assert_eq!(app.picker.query, "аЯ");
    press(&mut app, 'г', Mods::CONTROL);
    assert!(app.picker.query.is_empty());
    assert_eq!(app.picker.cursor, 0);
}

fn entry(name: &str) -> Entry {
    Entry {
        path: name.into(),
        name: name.into(),
        rel_path: name.into(),
        is_dir: false,
        depth: 0,
        expanded: false,
        item_count: None,
        diff_stat: None,
        git_status: GitFileStatus::Untracked,
        git_dir_summary: None,
    }
}

fn worktree_diff(repo: &git2::Repository, root: &Path, file: &Entry) -> git::diff::DiffLoadResult {
    let input = git::diff::FileDiffView::Browser.read(repo, root, file, false, None).unwrap();
    input.build(repo).unwrap().0
}

#[test]
fn trash_confirmation_cancels_when_a_file_is_replaced_by_a_directory() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let f = TestDir::git();
    let path = f.0.join("selected");
    fs::write(&path, "first").unwrap();
    let mut app = f.app();
    app.entries = vec![entry("selected")];
    app.state.select(Some(0));
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    input::process_key(&mut app, key('D'));
    let target = app.dialog.confirm_delete.as_ref().unwrap();
    assert_eq!(target.verified_path(&app.cwd), Some(path.as_path()));
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("keep"), "replacement").unwrap();

    input::process_key(&mut app, key('y'));
    assert!(app.dialog.confirm_delete.is_none());
    assert!(app.dialog.error.unwrap().contains("changed"));
    assert_eq!(fs::read(path.join("keep")).unwrap(), b"replacement");
}

#[cfg(unix)]
#[test]
fn trash_confirmation_revalidates_the_parent_and_preserves_leaf_symlinks() {
    use crate::trash_target::TrashTarget;
    use std::os::unix::fs::symlink;

    let f = TestDir::git();
    let first = f.0.join("first");
    let other = f.0.join("other");
    let alias = f.0.join("alias");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&other).unwrap();
    symlink(&first, &alias).unwrap();
    symlink("missing", first.join("leaf")).unwrap();
    // Even the same leaf inode under a different parent requires a new prompt.
    fs::hard_link(first.join("leaf"), other.join("leaf")).unwrap();
    let target = TrashTarget::capture(&f.0, Path::new("alias/leaf")).unwrap();
    assert!(!target.is_dir());
    assert_eq!(target.verified_path(&f.0), Some(first.join("leaf").as_path()));
    fs::remove_file(&alias).unwrap();
    symlink(&other, alias).unwrap();
    assert!(target.verified_path(&f.0).is_none());
    assert!(other.join("leaf").symlink_metadata().unwrap().is_symlink());
}

#[test]
fn trash_confirmation_detects_a_new_file_with_the_same_name_and_size() {
    use crate::trash_target::TrashTarget;

    let f = TestDir::git();
    let path = f.0.join("a");
    fs::write(&path, "abc").unwrap();
    let target = TrashTarget::capture(&f.0, Path::new("a")).unwrap();
    fs::rename(&path, f.0.join("old")).unwrap();
    fs::write(&path, "abc").unwrap();
    assert!(target.verified_path(&f.0).is_none());
}

#[test]
fn search_reveal_loads_git_status_for_newly_expanded_files() {
    let f = TestDir::git();
    let path = "src/nested/a.rs";
    fs::create_dir_all(f.0.join("src/nested")).unwrap();
    fs::write(f.0.join(path), "original\n").unwrap();
    git_cmd(&f.0, &["add", "--", path]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    fs::write(f.0.join(path), "modified\n").unwrap();

    let mut app = f.app_with_status();
    app.git_status_spawn = false;
    assert!(app.find_unified_index(Path::new(path), false).is_none());
    app.search.open(&app.cwd);
    app.search.set_results(vec![search::SearchHit::File {
        rel_path: path.into(),
        match_range: (0, 1),
    }]);
    let enter = crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    );
    input::process_key(&mut app, enter);
    assert_eq!(app.selected_entry().unwrap().path, Path::new(path));
    assert!(!app.git_status_spawn, "the current snapshot already covers the revealed file");
    assert_eq!(app.selected_entry().unwrap().git_status, GitFileStatus::Modified);
    assert_eq!(app.preview.diff.hunk_starts.len(), 1);
}

#[test]
fn search_result_navigation_clears_the_previous_text_selection() {
    let f = TestDir::git();
    fs::write(f.0.join("a.txt"), "alpha\n").unwrap();
    fs::write(f.0.join("b.txt"), "bravo\n").unwrap();
    let mut app = f.app();
    app.state.select(app.find_unified_index(Path::new("a.txt"), false));
    app.update_preview_auto();
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
    let frame = term.draw(|frame| draw(frame, &mut app)).unwrap();
    let x = app.sel.text.content_x;
    let y = app.preview.rect.y + 1;
    let selection = Selection { anchor: (x, y), end: (x + 4, y) };
    app.sel.selection = Some(selection);
    assert_eq!(app.sel.text.copy(frame.buffer, selection).as_deref(), Some("alpha"));

    app.search.open(&app.cwd);
    app.search.set_results(vec![search::SearchHit::Line {
        rel_path: "b.txt".into(),
        line_no: 1,
        text: "bravo".into(),
        text_offset: 0,
        match_ranges: vec![(0, 5)],
    }]);
    let enter = crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    );
    input::process_key(&mut app, enter);
    preview_cells(&mut app);
    assert_eq!(app.selected_entry().unwrap().path, Path::new("b.txt"));
    assert!(app.sel.selection.is_none());
}

#[test]
fn opening_a_search_hit_keeps_the_stream_highlights_and_selection() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use search::{SearchHit, SearchMsg};

    let f = TestDir::new();
    let query = "éNeedle";
    let path = "éNeedle.txt";
    fs::write(f.0.join(path), format!("{}{query}\n", "line\n".repeat(49))).unwrap();
    let mut app = f.app();
    preview_cells(&mut app);
    let key = |app: &mut App, code| input::process_key(app, KeyEvent::new(code, KeyModifiers::NONE));
    key(&mut app, KeyCode::Char('F'));
    app.search.query = query.into();
    app.search.cursor = query.len();
    app.search.match_case = true;
    app.search.cwd_at_spawn = Some(app.cwd.clone());
    app.search.set_results_rect(Rect::new(0, 0, 80, 1));
    let (tx, rx) = std::sync::mpsc::channel();
    app.search.done_rx = Some(rx);
    app.search.running = true;
    let file_hit = SearchHit::File { rel_path: path.into(), match_range: (0, query.len()) };
    tx.send(SearchMsg::Hit(file_hit)).unwrap();
    tx.send(SearchMsg::Hit(SearchHit::Line {
        rel_path: path.into(),
        line_no: 50,
        text: query.into(),
        text_offset: 0,
        match_ranges: vec![(0, query.len())],
    })).unwrap();
    assert!(app.search.drain(Duration::ZERO));
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Left);
    key(&mut app, KeyCode::Enter);

    assert!(!app.search.active);
    assert!(app.search.running);
    assert_eq!(app.selected_entry().unwrap().path, Path::new(path));
    let highlighted: String = preview_cells(&mut app).iter()
        .filter(|cell| cell.bg == C_SEARCH_HL_BG)
        .map(|cell| cell.symbol())
        .collect();
    assert_eq!(highlighted, query);

    key(&mut app, KeyCode::Char('F'));
    assert!(app.search.active && app.search.running && !app.search.pending);
    assert_eq!(app.search.cursor, query.len() - 1);
    assert_eq!((app.search.selected, app.search.scroll), (1, 1));
    key(&mut app, KeyCode::Right);
    assert!(app.search.active);
    key(&mut app, KeyCode::Right);
    assert!(!app.search.active);

    tx.send(SearchMsg::Done { reusable: true }).unwrap();
    assert!(app.search.drain(Duration::ZERO));
    key(&mut app, KeyCode::Char('F'));
    assert!(!app.search.running && !app.search.pending);
    assert_eq!(app.search.query, query);
    assert!(app.search.match_case);
    assert_eq!((app.search.results().len(), app.search.selected, app.search.scroll), (2, 1, 1));
    input::process_key(&mut app, KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    key(&mut app, KeyCode::Enter);
    assert!(app.search.active);
    assert!(app.search.query.is_empty() && app.search.results().is_empty());
}

#[test]
fn search_folder_navigation_keeps_the_query_and_refreshes_removed_hits() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use search::SearchHit;

    let f = TestDir::new();
    fs::create_dir(f.0.join("needle")).unwrap();
    fs::write(f.0.join("needle/gone.txt"), "needle").unwrap();
    let mut app = f.app();
    let key = |app: &mut App, code| input::process_key(app, KeyEvent::new(code, KeyModifiers::NONE));
    key(&mut app, KeyCode::Char('F'));
    app.search.query = "needle".into();
    app.search.cursor = app.search.query.len();
    app.search.cwd_at_spawn = Some(app.cwd.clone());
    app.search.set_results(vec![SearchHit::Folder {
        rel_path: "needle".into(), match_range: (0, 6),
    }]);
    key(&mut app, KeyCode::Enter);
    assert!(!app.search.active && !app.search.pending);
    assert_eq!(app.cwd, f.0.join("needle"));
    assert!(app.search.results().is_empty());

    key(&mut app, KeyCode::Char('F'));
    assert_eq!(app.search.query, "needle");
    assert!(app.search.pending);
    app.search.spawn(app.cwd.clone(), true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.search.running {
        app.search.drain(Duration::from_millis(10));
        assert!(Instant::now() < deadline);
    }
    assert!(matches!(app.search.results(), [SearchHit::Line { rel_path, .. }] if &**rel_path == "gone.txt"));

    fs::remove_file(app.cwd.join("gone.txt")).unwrap();
    key(&mut app, KeyCode::Enter);
    assert!(app.search.active && app.search.pending);
    assert_eq!(app.search.query, "needle");
    assert!(app.search.results().is_empty());
}

#[test]
fn tracked_files_inside_ignored_directory_keep_their_status() {
    let f = TestDir::git();
    let dir = f.0.join("generated");
    fs::create_dir(&dir).unwrap();
    for name in ["clean", "modified", "staged"] {
        fs::write(dir.join(name), "base\n").unwrap();
    }
    git_cmd(&f.0, &["add", "generated"]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    fs::write(f.0.join(".gitignore"), "generated/\n").unwrap();
    for name in ["modified", "staged", "ignored"] {
        fs::write(dir.join(name), "new\n").unwrap();
    }
    git_cmd(&f.0, &["add", "-u"]);
    git_cmd(&f.0, &["reset", "--", "generated/modified"]);
    let mut app = App::new(dir);
    app.load_git_status();
    for (name, status) in [
        ("clean", GitFileStatus::Clean),
        ("modified", GitFileStatus::Modified),
        ("ignored", GitFileStatus::Ignored),
    ] {
        assert_eq!(app.entries.iter().find(|e| e.name == name).unwrap().git_status, status, "{name}");
    }
    assert_eq!(app.staged_files.len(), 1);
    assert_eq!(app.staged_files[0].0, "staged");

    fs::write(f.0.join("generated/modified"), "base\n").unwrap();
    let mut root = f.app_with_status();
    let parent = root.entries.iter().position(|e| e.name == "generated").unwrap();
    root.expand_with_status(parent);
    for (name, status) in [("clean", GitFileStatus::Clean), ("staged", GitFileStatus::Clean),
                           ("ignored", GitFileStatus::Ignored)] {
        assert_eq!(root.entries.iter().find(|e| e.name == name).unwrap().git_status, status,
                   "{name}: {:?}", root.browser_status.as_ref().unwrap().status_map);
    }
}

fn refresh_fixture() -> (TestDir, App, String) {
    let f = TestDir::git();
    let original: String = (0..160).map(|i| format!("let value_{i} = {i};\n")).collect();
    fs::write(f.0.join("a.rs"), &original).unwrap();
    git_cmd(&f.0, &["add", "a.rs"]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    let changed = original.replace("value_10 = 10", "value_10 = 999");
    fs::write(f.0.join("a.rs"), &changed).unwrap();
    let mut app = f.app_with_status();
    app.state.select(app.find_unified_index(Path::new("a.rs"), false));
    app.update_preview_auto();
    app.preview.content_w = 60;
    (f, app, changed)
}

#[test]
#[ignore = "manual release-mode diff refresh measurement"]
fn diff_refresh_measurement() {
    let f = TestDir::git();
    let path = f.0.join("settings.txt");
    let contents = |changed: bool| -> String {
        (0..8_000).map(|i| {
            let value = if changed && i % 8 == 0 { i + 1 } else { i };
            format!("setting_{i:04} = {value}\n")
        }).collect()
    };
    fs::write(&path, contents(false)).unwrap();
    git_cmd(&f.0, &["add", "settings.txt"]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    fs::write(&path, contents(true)).unwrap();
    let mut app = f.app();
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    for staged in [false, true] {
        if staged { git_cmd(&f.0, &["add", "settings.txt"]); }
        app.load_git_status();
        app.state.select(app.find_unified_index(Path::new("settings.txt"), staged));
        app.update_preview_auto();
        assert_eq!(app.preview.diff.hunks.len(), 1_000);
        term.draw(|frame| draw(frame, &mut app)).unwrap();
        let mut refresh_times = Vec::new();
        let mut frame_times = Vec::new();
        for edit in 0..21 {
            fs::write(f.0.join("other.txt"), edit.to_string()).unwrap();
            let refresh = watcher::FsRefresh::Scoped { paths: None, root: f.0.clone(), dirs: vec![f.0.clone()] };
            let start = Instant::now();
            app.reload_dir_bg_scoped(refresh);
            let refreshed = start.elapsed();
            term.draw(|frame| draw(frame, &mut app)).unwrap();
            frame_times.push(start.elapsed());
            refresh_times.push(refreshed);
        }
        refresh_times.sort_unstable();
        frame_times.sort_unstable();
        eprintln!("staged={staged}, 8,000 lines, 1,000 hunks, median refresh {:?}, including draw {:?}",
            refresh_times[10], frame_times[10]);
    }
}

#[test]
#[ignore = "manual release-mode diff navigation measurement"]
fn diff_navigation_measurement() {
    for move_sections in [false, true] {
        measure_diff_navigation(move_sections);
    }
}

fn measure_diff_navigation(move_sections: bool) {
    let change = if move_sections { "two moved sections" } else { "1,000 value edits" };
    let f = TestDir::git();
    let names = ["first.txt", "second.txt"];
    let write_files = |changed: bool| {
        for name in names {
            let mut lines: Vec<_> = (0..8_000).map(|i| {
                let value = if changed && !move_sections && i % 8 == 0 { i + 1 } else { i };
                format!("{name} setting_{i:04} = {value}\n")
            }).collect();
            if changed && move_sections {
                lines[2_000..6_000].rotate_left(2_000);
            }
            fs::write(f.0.join(name), lines.concat()).unwrap();
        }
    };
    write_files(false);
    git_cmd(&f.0, &["add", "."]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    write_files(true);
    let mut app = f.app();
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    for staged in [false, true] {
        if staged { git_cmd(&f.0, &["add", "."]); }
        app.load_git_status();
        app.state.select(app.find_unified_index(Path::new(names[0]), staged));
        app.update_preview_auto();
        term.draw(|frame| draw(frame, &mut app)).unwrap();
        let mut samples = Vec::new();
        for i in 0..24 {
            let down = i % 2 == 0;
            let start = Instant::now();
            app.apply(if down { Action::Down } else { Action::Up });
            term.draw(|frame| draw(frame, &mut app)).unwrap();
            let elapsed = start.elapsed();
            assert_eq!(app.selected_entry().unwrap().name, names[usize::from(down)]);
            assert_eq!(app.in_staged_section(), staged);
            assert!(!app.preview.diff.hunks.is_empty());
            if !move_sections { assert_eq!(app.preview.diff.hunks.len(), 1_000); }
            if i >= 3 { samples.push(elapsed); }
        }
        samples.sort_unstable();
        eprintln!("file browser staged={staged}, 8,000 lines/file, {change}, median navigate and draw {:?}",
            samples[samples.len() / 2]);

        app.enter_git_mode();
        let header = app.git_mode.working_header_index(staged).unwrap();
        app.git_mode.state.select(Some(header));
        app.git_mode.toggle_selected();
        app.git_mode.move_selection(1);
        app.git_mode_refresh_preview();
        term.draw(|frame| draw(frame, &mut app)).unwrap();
        samples.clear();
        for i in 0..24 {
            let down = i % 2 == 0;
            let start = Instant::now();
            app.git_mode.move_selection(if down { 1 } else { -1 });
            app.git_mode_refresh_preview();
            term.draw(|frame| draw(frame, &mut app)).unwrap();
            let elapsed = start.elapsed();
            assert!(matches!(app.git_mode.current_row(),
                Some(git_mode::GitRow::WorkingFile { staged: side, entry })
                    if *side == staged && entry.name == names[usize::from(down)]));
            assert_eq!(app.preview.diff.segs[0].path.as_ref(), Path::new(names[usize::from(down)]));
            assert!(!app.preview.diff.hunk_starts.is_empty());
            if !move_sections { assert_eq!(app.preview.diff.hunk_starts.len(), 1_000); }
            assert!(app.preview.diff.hunks.is_empty());
            if i >= 3 { samples.push(elapsed); }
        }
        samples.sort_unstable();
        eprintln!("Git log staged={staged}, 8,000 lines/file, {change}, median navigate and draw {:?}",
            samples[samples.len() / 2]);
        app.exit_git_mode();
    }
}

fn highlight_viewport(app: &mut App) {
    let target = app.preview.scroll + app.preview.page_height();
    app.preview.diff.advance_visible_highlights(
        app.preview.scroll, target, Instant::now() + Duration::from_secs(5), || true,
    );
    while app.preview.highlight_pending_for(target) {
        advance_hl(&app.preview.content, &mut app.preview.hl_state, &mut app.preview.highlights);
    }
}

#[test]
fn refresh_keeps_file_mode_scroll_and_visible_highlights() {
    let (f, mut app, changed) = refresh_fixture();
    app.apply(Action::ToggleDiff);
    app.preview.scroll = 70;
    highlight_viewport(&mut app);
    let colors = app.preview.highlights[70].clone();

    // Both a save below the viewport and a completely unrelated save used to
    // reset the user's choice of file view and blank the syntax colors.
    fs::write(f.0.join("a.rs"), changed.replace("value_150 = 150", "value_150 = 888")).unwrap();
    app.reload_dir_bg();
    assert!(!app.preview.diff_mode, "background refresh must keep the chosen file view");
    assert_eq!(app.preview.scroll, 70);
    assert_eq!(app.preview.highlights.get(70), Some(&colors));
    app.load_git_status();
    assert!(!app.preview.diff_mode);
    assert_eq!(app.preview.scroll, 70);
}

#[test]
fn refresh_keeps_diff_anchor_when_hunks_are_inserted_above_it() {
    let (f, mut app, changed) = refresh_fixture();
    app.preview.scroll = app.preview.diff.view.iter().position(|l| l.new_lineno == Some(71)).unwrap();
    highlight_viewport(&mut app);
    fs::write(f.0.join("a.rs"), changed.replace("value_40 = 40", "value_40 = 888")).unwrap();
    app.reload_dir_bg();
    assert_eq!(app.preview.diff.view[app.preview.scroll].new_lineno, Some(71));
    assert!(!app.preview.diff.segs[0].new.spans.is_empty(), "a save must not blank all syntax colors");
}

#[test]
fn refresh_updates_index_only_diff_changes() {
    let (f, mut app, changed) = refresh_fixture();
    git_cmd(&f.0, &["add", "a.rs"]);
    app.load_git_status();
    app.state.select(app.find_unified_index(Path::new("a.rs"), true));
    app.update_preview_auto();
    app.preview.scroll = 60;
    let source_row = app.preview.diff.view[60].new_lineno.unwrap() - 1;

    // Change HEAD while the index and worktree (including mtime) stay put.
    git_cmd(&f.0, &["commit", "-qm", "staged change"]);
    app.refresh_diff_if_changed();
    assert!(app.preview.diff.hunk_starts.is_empty(), "mtime alone cannot detect a changed Git baseline");
    app.load_git_status();
    app.update_preview_auto();
    assert_eq!(app.preview.content, changed);
    assert_eq!(app.preview.scroll, source_row);
}

#[test]
fn refresh_revalidates_raw_patch_bytes_and_the_on_disk_index() {
    let f = TestDir::git();
    let path = f.0.join("data.txt");
    fs::write(&path, b"base\n").unwrap();
    git_cmd(&f.0, &["add", "data.txt"]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    fs::write(&path, b"value \xff\n").unwrap();
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let mut app = f.app_with_status();
    app.state.select(app.find_unified_index(Path::new("data.txt"), false));
    app.update_preview_auto();
    assert!(app.preview.diff.hunks[0].patch.ends_with(b"+value \xff\n"));

    // Same path, size, timestamp and displayed text, but a different patch.
    fs::write(&path, b"value \xfe\n").unwrap();
    fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
    app.refresh_diff_if_changed();
    assert!(app.preview.diff.hunks[0].patch.ends_with(b"+value \xfe\n"));

    git_cmd(&f.0, &["add", "data.txt"]);
    app.refresh_diff_if_changed();
    assert!(app.preview.diff.hunks.is_empty());
    git_cmd(&f.0, &["reset", "-q", "HEAD", "--", "data.txt"]);
    app.refresh_diff_if_changed();
    assert!(app.preview.diff.hunks[0].patch.ends_with(b"+value \xfe\n"));
}

#[test]
fn revisiting_diffs_reuses_rows_and_stages_the_current_raw_bytes() {
    let f = TestDir::git();
    let a = f.0.join("a.txt");
    let b = f.0.join("b.txt");
    for path in [&a, &b] { fs::write(path, b"base\n").unwrap(); }
    git_cmd(&f.0, &["add", "."]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    for path in [&a, &b] { fs::write(path, b"value \xff\n").unwrap(); }
    let mtime = fs::metadata(&a).unwrap().modified().unwrap();
    let mut app = f.app_with_status();
    app.state.select(app.find_unified_index(Path::new("a.txt"), false));
    app.update_preview_auto();
    let rows = Arc::clone(&app.preview.diff.view);
    let hunks = Arc::clone(&app.preview.diff.hunks);
    let navigate = |app: &mut App, action| {
        app.apply(action);
        app.flush_nav_preview();
    };

    navigate(&mut app, Action::Down);
    assert!(app.preview.diff.hunks[0].patch.starts_with(b"diff --git \"a/b.txt\" \"b/b.txt\""));
    navigate(&mut app, Action::Up);
    assert!(Arc::ptr_eq(&rows, &app.preview.diff.view));
    assert!(Arc::ptr_eq(&hunks, &app.preview.diff.hunks));

    navigate(&mut app, Action::Down);
    fs::write(&a, b"value \xfe\n").unwrap();
    fs::File::options().write(true).open(&a).unwrap().set_modified(mtime).unwrap();
    navigate(&mut app, Action::Up);
    assert!(!Arc::ptr_eq(&hunks, &app.preview.diff.hunks));
    app.apply(Action::StageHunk(0));
    assert_eq!(git_cmd(&f.0, &["show", ":a.txt"]), b"value \xfe\n");
    assert_eq!(git_cmd(&f.0, &["show", ":b.txt"]), b"base\n");

    fs::write(&a, b"unstaged edit\n").unwrap();
    app.load_git_status();
    let select_a = |app: &mut App, staged| {
        app.state.select(app.find_unified_index(Path::new("a.txt"), staged));
        app.update_preview_auto();
        assert_eq!(app.in_staged_section(), staged);
    };
    select_a(&mut app, true);
    let staged = Arc::clone(&app.preview.diff.hunks);
    assert!(staged[0].patch.ends_with(b"-base\n+value \xfe\n"));
    select_a(&mut app, false);
    assert!(app.preview.diff.hunks[0].patch.ends_with(b"-value \xfe\n+unstaged edit\n"));
    select_a(&mut app, true);
    assert!(Arc::ptr_eq(&staged, &app.preview.diff.hunks));
}

#[test]
fn git_log_reuses_only_current_working_file_diffs() {
    let f = TestDir::git();
    let dir = f.0.join("nested");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("config.txt");
    fs::write(&path, "base\n").unwrap();
    git_cmd(&f.0, &["add", "."]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    fs::write(&path, "index\n").unwrap();
    git_cmd(&f.0, &["add", "."]);
    fs::write(&path, "first\n").unwrap();

    let mut app = App::new(dir);
    app.load_git_status();
    app.state.select(app.find_unified_index(Path::new("config.txt"), false));
    app.update_preview_auto();
    assert_eq!(app.preview.diff.hunks.len(), 1);
    app.enter_git_mode();
    // The browser scan covered only nested/. Complete the log's repo-wide scan.
    app.load_git_status();
    for staged in [false, true] {
        let header = app.git_mode.working_header_index(staged).unwrap();
        app.git_mode.state.select(Some(header));
        app.git_mode.toggle_selected();
    }
    let select = |app: &mut App, staged, old: &str, new: &str| {
        let row = app.git_mode.rows.iter().position(|row| matches!(row,
            git_mode::GitRow::WorkingFile { staged: side, entry }
                if *side == staged && entry.rel_path == "nested/config.txt")).unwrap();
        app.git_mode.state.select(Some(row));
        app.git_mode_refresh_preview();
        assert!(app.preview.diff.hunks.is_empty());
        let seg = &app.preview.diff.segs[0];
        assert_eq!((&*seg.old.content, &*seg.new.content), (old, new));
        Arc::clone(&app.preview.diff.view)
    };

    let working = select(&mut app, false, "index\n", "first\n");
    let staged = select(&mut app, true, "base\n", "index\n");
    assert!(Arc::ptr_eq(&working, &select(&mut app, false, "index\n", "first\n")));
    assert!(Arc::ptr_eq(&staged, &select(&mut app, true, "base\n", "index\n")));

    // Neither a status scan nor a timestamp change is needed for invalidation.
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, "other\n").unwrap();
    fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
    assert!(!Arc::ptr_eq(&working, &select(&mut app, false, "index\n", "other\n")));
    assert!(Arc::ptr_eq(&staged, &select(&mut app, true, "base\n", "index\n")));
    git_cmd(&f.0, &["add", "."]);
    fs::write(&path, "again\n").unwrap();
    select(&mut app, false, "other\n", "again\n");
    select(&mut app, true, "base\n", "other\n");
    git_cmd(&f.0, &["commit", "-qm", "new HEAD"]);
    select(&mut app, true, "other\n", "other\n");
    assert!(app.preview.diff.hunk_starts.is_empty());
}

#[test]
fn refresh_working_combined_diff_keeps_content_until_replacement_arrives() {
    let (f, mut app, changed) = refresh_fixture();
    app.enter_git_mode();
    let idx = app.git_mode.working_header_index(false).unwrap();
    app.git_mode.state.select(Some(idx));
    app.git_mode_refresh_preview();
    let repo = git2::Repository::open(&f.0).unwrap();
    let (staged, generation, tx) = app.git_mode.begin_working_preview().unwrap();
    tx.send((generation, staged, git::load_working_full_diff(&repo, git::WorkingSide::Unstaged))).unwrap();
    assert!(app.try_finish_git_mode_working_preview());
    app.preview.scroll = 3;
    highlight_viewport(&mut app);
    let old_view = app.preview.diff.view.len();

    fs::write(f.0.join("a.rs"), changed.replace("value_150 = 150", "value_150 = 888")).unwrap();
    app.load_git_status();
    app.git_mode_refresh_preview();
    assert_eq!(app.preview.placeholder, None, "refresh must not flash a loading placeholder");
    assert_eq!(app.preview.diff.view.len(), old_view);
    assert_eq!(app.preview.scroll, 3);

    // Scrolling while a refresh is in flight must also survive its delivery.
    app.preview.scroll = 4;
    let (staged, generation, tx) = app.git_mode.begin_working_preview().unwrap();
    tx.send((generation, staged, git::load_working_full_diff(&repo, git::WorkingSide::Unstaged))).unwrap();
    assert!(app.try_finish_git_mode_working_preview());
    assert_eq!(app.preview.scroll, 4);
    assert!(app.preview.diff.view.len() > old_view);
}

#[test]
fn refresh_clamps_wrapped_line_offset_after_line_shrinks() {
    let mut preview = preview::PreviewState::new();
    preview.content_w = 10;
    preview.content = "short\nnext\n".into();
    preview.rebuild_line_spans();
    preview.clamp_scroll(0, 8);
    assert_eq!(preview.voffset, 0, "a stale wrap offset must not skip the shortened line");
}

#[test]
fn wrapped_previews_keep_search_highlights_after_scrolling() {
    let f = TestDir::git();
    let path = Path::new("long.txt");
    fs::write(f.0.join(path), "original\n").unwrap();
    git_cmd(&f.0, &["add", "long.txt"]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    let prefix = "a".repeat(8_001);
    let text = format!("{prefix}éNEEDLE");
    fs::write(f.0.join(path), &text).unwrap();
    let mut app = f.app_with_status();
    app.state.select(app.find_unified_index(path, false));
    app.update_preview_auto();
    app.search.query = "NEEDLE".into();
    app.search.cwd_at_spawn = Some(f.0.clone());
    app.search.set_results(vec![search::SearchHit::Line {
        rel_path: "long.txt".into(),
        line_no: 1,
        text_offset: 0,
        match_ranges: vec![(prefix.len() + 'é'.len_utf8(), text.len())],
        text,
    }]);

    let mut term = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
    for diff_mode in [true, false] {
        assert_eq!(app.preview.diff_mode, diff_mode);
        term.draw(|frame| draw(frame, &mut app)).unwrap();
        let width = app.preview.content_w;
        let match_column = prefix.len() + 1;
        app.preview.scroll = if diff_mode {
            app.preview.diff.view.iter()
                .position(|line| line.kind == git::DiffLineKind::Added).unwrap()
        } else {
            0
        };
        app.preview.voffset = match_column / width - usize::from(diff_mode);
        term.draw(|frame| draw(frame, &mut app)).unwrap();
        let x = app.sel.text.content_x + (match_column % width) as u16;
        let y = app.preview.rect.y + 1 + u16::from(diff_mode);
        let cell = &term.backend().buffer()[(x, y)];
        assert_eq!(cell.symbol(), "N");
        assert_eq!(cell.bg, C_SEARCH_HL_BG);
        if diff_mode {
            app.apply(Action::ToggleDiff);
        }
    }
}

#[test]
fn refresh_and_mode_toggle_preserve_wrapped_source_position() {
    let (f, mut app, changed) = refresh_fixture();
    let changed = changed.replace("let value_70 = 70;", &format!("let value_70 = \"{}\";", "x".repeat(160)));
    fs::write(f.0.join("a.rs"), changed).unwrap();
    app.reload_dir();
    app.apply(Action::ToggleDiff);
    app.preview.content_w = 20;
    app.preview.scroll = 70;
    app.preview.voffset = 4;
    app.apply(Action::ToggleDiff);
    assert_eq!(app.preview.diff.view[app.preview.scroll].new_lineno, Some(71));
    assert_eq!(app.preview.voffset, 4);
    app.apply(Action::ToggleDiff);
    assert_eq!((app.preview.scroll, app.preview.voffset), (70, 4));
}

fn preview_cells(app: &mut App) -> Vec<ratatui::buffer::Cell> {
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
    term.draw(|frame| draw(frame, app)).unwrap();
    let rect = app.preview.rect;
    let buffer = term.backend().buffer();
    (rect.y..rect.bottom()).flat_map(|y| (rect.x..rect.right()).map(move |x| buffer[(x, y)].clone())).collect()
}

#[test]
fn file_write_refreshes_preview_and_git_without_relisting() {
    use notify::event::{CreateKind, DataChange, ModifyKind};
    use notify::{Event, EventKind};

    let f = TestDir::git();
    let path = Path::new("selected.txt");
    fs::write(f.0.join(path), "before\n").unwrap();
    git_cmd(&f.0, &["add", "selected.txt"]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    let mut app = f.app();
    app.state.select(app.find_unified_index(path, false));
    app.update_preview_auto();
    app.git_status_spawn = false;
    let (mut watcher, tx) = watcher::Watchers::test_with_events(&f.0);
    let expire = |watcher: &mut watcher::Watchers| {
        watcher.drain_events();
        let past = Instant::now() - Duration::from_secs(1);
        watcher.test_mark_fs_dirty_span(past, past);
        watcher.take_fs_refresh()
    };
    let write = |text| {
        fs::write(f.0.join(path), text).unwrap();
        tx.send(Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(f.0.join(path))).unwrap();
    };

    let added = f.0.join("added.txt");
    fs::write(&added, "only a create event should add this row").unwrap();
    write("after an in-place edit\n");
    let refresh = expire(&mut watcher);
    assert!(matches!(&refresh, watcher::FsRefresh::Scoped { dirs, .. } if dirs.is_empty()));
    app.reload_dir_bg_scoped(refresh);
    assert_eq!(app.preview.content, "after an in-place edit\n");
    assert_eq!(app.selected_entry().unwrap().path, path);
    assert!(app.find_unified_index(Path::new("added.txt"), false).is_none());
    assert!(app.git_status_spawn);

    write("after another in-place edit\n");
    tx.send(Event::new(EventKind::Create(CreateKind::File)).add_path(added)).unwrap();
    app.reload_dir_bg_scoped(expire(&mut watcher));
    assert!(app.find_unified_index(Path::new("added.txt"), false).is_some());
    assert_eq!(app.selected_entry().unwrap().path, path);
    assert_eq!(app.preview.content, "after another in-place edit\n");
}

#[test]
fn indexed_search_sees_edits_renames_and_changes_of_directory() {
    let f = TestDir::git();
    let other = TestDir::git();
    fs::write(f.0.join("first"), "needle").unwrap();
    fs::write(f.0.join("second"), "absent").unwrap();
    fs::write(other.0.join("third"), "needle").unwrap();
    let mut app = f.app();
    app.search.open(&app.cwd);
    app.search.query = "needle".into();
    app.search.touch();
    let search = |app: &mut App, expected: &str| {
        app.search.spawn(app.cwd.clone(), true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.search.running {
            app.search.drain(Duration::from_millis(10));
            assert!(Instant::now() < deadline);
        }
        assert!(matches!(app.search.results(), [search::SearchHit::Line { rel_path, .. }] if &**rel_path == expected));
    };
    search(&mut app, "first");
    fs::write(f.0.join("first"), "absent").unwrap();
    fs::write(f.0.join("second"), "needle").unwrap();
    app.reload_dir_bg_scoped(watcher::FsRefresh::Scoped { paths: None, root: f.0.clone(), dirs: vec![] });
    assert!(app.search.pending);
    search(&mut app, "second");
    app.search.close();
    fs::rename(f.0.join("second"), f.0.join("renamed")).unwrap();
    app.reload_dir_bg_scoped(watcher::FsRefresh::Scoped {
        paths: None, root: f.0.clone(), dirs: vec![f.0.clone()],
    });
    assert!(!app.search.pending);
    app.search.open(&app.cwd);
    assert!(app.search.pending);
    search(&mut app, "renamed");
    app.cwd = other.0.clone();
    search(&mut app, "third");
}

#[test]
fn refresh_unchanged_preview_keeps_every_visible_cell() {
    for file_view in [false, true] {
        let (f, mut app, _) = refresh_fixture();
        if file_view { app.apply(Action::ToggleDiff); }
        app.preview.scroll = 70;
        preview_cells(&mut app); // establish the real viewport geometry
        highlight_viewport(&mut app);
        let before = preview_cells(&mut app);
        fs::write(f.0.join("unrelated.txt"), "new file").unwrap();
        app.reload_dir_bg_scoped(watcher::FsRefresh::Scoped { paths: None, root: f.0.clone(), dirs: vec![f.0.clone()] });
        assert_eq!(preview_cells(&mut app), before, "refresh flashed text/colors in file_view={file_view}");
        app.spawn_git_status();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.try_finish_git_status() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(preview_cells(&mut app), before, "status completion flashed text/colors in file_view={file_view}");
    }
}

#[test]
fn refresh_reparses_changed_syntax_without_drawing_stale_text() {
    let (f, mut app, changed) = refresh_fixture();
    app.apply(Action::ToggleDiff);
    app.preview.scroll = 70;
    highlight_viewport(&mut app);
    // A block-comment opener changes the syntax state of all visible lines.
    let changed = changed.replace("let value_2 = 2;", "/* comment");
    fs::write(f.0.join("a.rs"), &changed).unwrap();
    app.reload_dir_bg();
    assert!(app.preview.highlight_pending_for(90), "cached colors must not count as parser progress");
    for (i, spans) in app.preview.highlights.iter().enumerate() {
        let rendered: String = spans.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(rendered, changed.lines().nth(i).unwrap());
    }
    highlight_viewport(&mut app);
    let refreshed = app.preview.highlights.clone();
    app.update_preview();
    app.preview.scroll = 70;
    highlight_viewport(&mut app);
    assert_eq!(refreshed, app.preview.highlights, "reused colors must converge to a fresh parse");
}

#[test]
fn refresh_preserves_source_line_after_inserting_text_above_viewport() {
    let (f, mut app, changed) = refresh_fixture();
    app.apply(Action::ToggleDiff);
    app.preview.scroll = 70;
    fs::write(f.0.join("a.rs"), format!("// inserted\n// another\n{changed}")).unwrap();
    app.reload_dir_bg();
    assert_eq!(app.preview.scroll, 72);
    // Navigation still starts at the top of a different file.
    fs::write(f.0.join("b.rs"), "fn other() {}\n").unwrap();
    app.reload_dir_bg();
    app.state.select(app.find_unified_index(Path::new("b.rs"), false));
    app.update_preview_auto();
    assert_eq!(app.preview.scroll, 0);
    assert!(!app.preview.manual_mode);
}

#[test]
fn refresh_disambiguates_repeated_blank_lines_using_surrounding_text() {
    let (f, mut app, _) = refresh_fixture();
    let content: String = (0..100).map(|i| format!("let value_{i} = {i};\n\n")).collect();
    fs::write(f.0.join("a.rs"), &content).unwrap();
    app.apply(Action::ToggleDiff);
    app.refresh_preview();
    app.preview.scroll = 71; // blank line following value_35
    fs::write(f.0.join("a.rs"), format!("// inserted\n\n{content}")).unwrap();
    app.reload_dir_bg();
    assert_eq!(app.preview.scroll, 73, "must retain this blank line, not another nearby one");
}

#[test]
fn refresh_stage_and_unstage_keep_source_position_and_file_choice() {
    for file_view in [false, true] {
        let (_f, mut app, _) = refresh_fixture();
        if file_view { app.apply(Action::ToggleDiff); }
        app.preview.scroll = if file_view { 70 } else {
            app.preview.diff.view.iter().position(|l| l.new_lineno == Some(71)).unwrap()
        };
        for action in [Action::StageFile, Action::UnstageFile] {
            app.apply(action);
            assert_eq!(app.preview.diff_mode, !file_view);
            if file_view { assert_eq!(app.preview.scroll, 70); } else {
                assert_eq!(app.preview.diff.view[app.preview.scroll].new_lineno, Some(71));
            }
        }
    }
}

#[test]
fn refresh_status_preserves_file_list_viewport_when_staged_rows_appear() {
    let (f, mut app, _) = refresh_fixture();
    for i in 0..30 { fs::write(f.0.join(format!("z{i:02}.txt")), "file").unwrap(); }
    app.reload_dir();
    app.state.select(app.find_unified_index(Path::new("z20.txt"), false));
    *app.state.offset_mut() = 10;
    let selected_row = app.state.selected().unwrap() - app.state.offset();
    git_cmd(&f.0, &["add", "a.rs"]);
    app.load_git_status();
    assert_eq!(app.selected_entry().unwrap().path, Path::new("z20.txt"));
    assert_eq!(app.state.selected().unwrap() - app.state.offset(), selected_row);
}

#[test]
fn refresh_deleted_file_diff_stays_selected_during_background_scan() {
    for scoped in [false, true] {
        let (f, mut app, _) = refresh_fixture();
        fs::remove_file(f.0.join("a.rs")).unwrap();
        app.reload_dir();
        assert_eq!(app.selected_entry().unwrap().git_status, GitFileStatus::Deleted);
        app.preview.scroll = 70;
        let rows = app.preview.diff.view.len();
        if scoped {
            app.reload_dir_bg_scoped(watcher::FsRefresh::Scoped { paths: None, root: f.0.clone(), dirs: vec![f.0.clone()] });
        } else { app.reload_dir_bg(); }
        assert_eq!(app.selected_entry().unwrap().path, Path::new("a.rs"));
        assert_eq!(app.preview.scroll, 70);
        assert_eq!(app.preview.diff.view.len(), rows);
        git_cmd(&f.0, &["add", "a.rs"]);
        app.load_git_status();
        assert!(app.entries.iter().all(|e| e.path != Path::new("a.rs")), "confirmed removed synthetic rows must go away");
        assert_eq!(app.selected_entry().unwrap().path, Path::new("a.rs"));
        assert!(app.in_staged_section());
    }
}

#[test]
fn refresh_working_file_keeps_scroll_and_boundary_navigation_is_a_noop() {
    let (f, mut app, changed) = refresh_fixture();
    app.git.first_commits.clear(); // Exercise the file boundary before history arrives.
    app.enter_git_mode();
    app.git_mode.unstaged.as_mut().unwrap().expanded = true;
    app.git_mode.rebuild_rows();
    let file = app.git_mode.rows.iter().position(|row| matches!(row,
        git_mode::GitRow::WorkingFile { entry, .. } if entry.rel_path == "a.rs")).unwrap();
    app.git_mode.state.select(Some(file));
    app.git_mode_refresh_preview();
    app.preview.scroll = app.preview.diff.view.iter().position(|l| l.new_lineno == Some(71)).unwrap();
    fs::write(f.0.join("a.rs"), changed.replace("value_40 = 40", "value_40 = 888")).unwrap();
    app.load_git_status();
    app.git_mode_refresh_preview();
    assert_eq!(app.preview.diff.view[app.preview.scroll].new_lineno, Some(71));
    // With no loaded commits this file is the final row. Down must not
    // re-trigger the initial jump to the first hunk.
    app.git_mode.move_selection(1);
    assert!(!app.git_mode.preview_dirty);
}

#[test]
fn refresh_image_preserves_decoded_pixels_and_protocol() {
    let (f, mut app, _) = refresh_fixture();
    image::RgbaImage::from_pixel(8, 8, image::Rgba([80, 120, 200, 255]))
        .save(f.0.join("photo.png")).unwrap();
    app.reload_dir();
    app.state.select(app.find_unified_index(Path::new("photo.png"), false));
    app.preview.diff_mode = false;
    app.preview.manual_mode = true;
    app.update_preview();
    preview_cells(&mut app);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.preview.image_pending_for(app.preview.page_height()) {
        app.advance_pending_images();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let before = preview_cells(&mut app);
    app.reload_dir_bg();
    assert!(matches!(app.preview.image, Some(img::PaneImg::Ready { proto: Some(_), .. })));
    assert_eq!(preview_cells(&mut app), before);
}

#[test]
fn staging_preserves_non_utf8_bytes() {
    let f = TestDir::git();
    let bytes = b"caf\xe9\n";
    fs::write(f.0.join("latin.txt"), bytes).unwrap();
    let repo = git2::Repository::open(&f.0).unwrap();
    let result = worktree_diff(&repo, &f.0, &entry("latin.txt"));
    let mut child = Command::new("git")
        .arg("-C")
        .arg(&f.0)
        .args(["apply", "--cached", "--whitespace=nowarn"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&result.hunks[0].patch)
        .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
    let actual = git_cmd(&f.0, &["show", ":latin.txt"]);
    eprintln!("expected bytes={bytes:?}; actual indexed bytes={actual:?}");
    assert_eq!(actual, bytes, "hunk staging changed the file encoding");
}

#[cfg(target_os = "linux")]
#[test]
fn distinct_filenames_keep_distinct_action_paths() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let f = TestDir::git();
    let original = f.0.join(OsString::from_vec(b"a\xff.txt".to_vec()));
    fs::write(&original, b"first file").unwrap();
    fs::write(f.0.join("a\u{fffd}.txt"), b"second file").unwrap();
    let entries: Vec<_> = read_dir_entries(&f.0, "", 0).unwrap()
        .into_iter()
        .filter(|e| !e.is_dir)
        .collect();
    assert_eq!(entries.len(), 2);
    eprintln!(
        "Both action paths equal: {}",
        entries[0].path == entries[1].path
    );
    assert_ne!(
        entries[0].path, entries[1].path,
        "both selections resolve to the second file"
    );
}

#[test]
fn history_respects_file_size_limit() {
    let f = TestDir::git();
    let content = "line of text\n".repeat(250_000);
    fs::write(f.0.join("large.txt"), &content).unwrap();
    git_cmd(&f.0, &["add", "large.txt"]);
    git_cmd(&f.0, &["commit", "-qm", "large text"]);
    let repo = git2::Repository::open(&f.0).unwrap();
    let oid = repo.head().unwrap().target().unwrap();
    let t = Instant::now();
    let result = git::load_commit_file_diff(&repo, oid, "large.txt", None).unwrap();
    eprintln!(
        "history bytes={} rows={} elapsed={:?}",
        content.len(),
        result.view.len(),
        t.elapsed()
    );
    assert!(
        result.view.len() <= 1,
        "oversized history file bypassed the placeholder"
    );
}

#[test]
fn workdir_large_binary_measurement() {
    let f = TestDir::git();
    let file = fs::File::create(f.0.join("large.dat")).unwrap();
    file.set_len(256 * 1024 * 1024).unwrap();
    let repo = git2::Repository::open(&f.0).unwrap();
    let t = Instant::now();
    let result = worktree_diff(&repo, &f.0, &entry("large.dat"));
    eprintln!(
        "256MiB sparse input: rows={} elapsed={:?}",
        result.view.len(),
        t.elapsed()
    );
    assert_eq!(result.view.len(), 1);
}

#[test]
fn staged_tree_scaling() {
    for n in [5_000, 10_000, 20_000] {
        let files: Vec<_> = (0..n)
            .map(|i| (format!("dir{i:05}/file.txt"), GitFileStatus::Added, None))
            .collect();
        let t = Instant::now();
        let result = staged_tree(&files, "", 0, |_| true);
        eprintln!(
            "staged tree files={n} rows={} elapsed={:?}",
            result.len(),
            t.elapsed()
        );
        assert_eq!(result.len(), n * 2);
        assert!(
            result
                .chunks_exact(2)
                .all(|r| r[0].is_dir && r[0].expanded && r[1].depth == 1)
        );
    }
}

#[test]
fn narrow_preview_does_not_panic() {
    let f = TestDir::git();
    fs::write(f.0.join("file.txt"), b"content\n").unwrap();
    let mut app = f.app();
    app.state
        .select(app.entries.iter().position(|e| e.name == "file.txt"));
    app.update_preview_auto();
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(2, 24)).unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
}

#[test]
fn browser_copies_paths_from_a_repository_subdirectory() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    let repo = TestDir::git();
    let browser_root = repo.join("src");
    let folder = Path::new("my folder");
    let file = folder.join("draft [1].txt");
    fs::create_dir_all(browser_root.join(folder)).unwrap();
    fs::write(browser_root.join(&file), "draft\n").unwrap();
    let mut app = App::new(browser_root.clone());

    let relative = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
    input::process_key(&mut app, relative);
    assert!(matches!(app.sel.copy_requested.take(), Some(CopyRequest::Path(path))
        if path == Path::new("src").join(folder)));

    for code in [KeyCode::Right, KeyCode::Down] {
        input::process_key(&mut app, KeyEvent::new(code, KeyModifiers::NONE));
    }
    assert!(app.preview.nav_dirty);
    input::process_key(&mut app, relative);
    assert!(matches!(app.sel.copy_requested.take(), Some(CopyRequest::Path(path))
        if path == Path::new("src").join(&file)));
    assert!(app.preview.nav_dirty, "path copy leaves the preview rebuild deferred");

    let absolute = KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT);
    input::process_key(&mut app, absolute);
    assert!(matches!(app.sel.copy_requested.take(), Some(CopyRequest::Path(path))
        if path == browser_root.join(&file)));

    let mut term = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
    let frame = term.draw(|f| draw(f, &mut app)).unwrap();
    let (column, row) = (app.preview.rect.x + 1, app.preview.rect.y + 1);
    assert_eq!(frame.buffer[(column, row)].symbol(), "1");
    assert!(!frame.buffer[(column, row)].modifier.contains(Modifier::UNDERLINED));
    for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
        input::process_mouse(&mut app, MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE });
    }
    assert!(matches!(app.sel.copy_requested.take(), Some(CopyRequest::Line { path, number: 1, commit: None })
        if *path == Path::new("src").join(&file)));
}

#[test]
fn browser_copies_paths_for_deleted_files_in_both_lists() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let repo = TestDir::git();
    let browser_root = repo.join("src");
    let file = browser_root.join("removed.txt");
    fs::create_dir(&browser_root).unwrap();
    fs::write(&file, "base\n").unwrap();
    git_cmd(&repo, &["add", "--", "src/removed.txt"]);
    git_cmd(&repo, &["commit", "-qm", "base"]);
    let mut app = App::new(browser_root);
    fs::remove_file(&file).unwrap();
    let relative = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);

    for staged in [false, true] {
        if staged {
            git_cmd(&repo, &["add", "-u", "--", "src/removed.txt"]);
        }
        app.load_git_status();
        app.state.select(app.find_unified_index(Path::new("removed.txt"), staged));
        assert_eq!(app.in_staged_section(), staged);
        assert_eq!(app.selected_entry().unwrap().git_status, GitFileStatus::Deleted);
        input::process_key(&mut app, relative);
        assert!(matches!(app.sel.copy_requested.take(), Some(CopyRequest::Path(path))
            if path == Path::new("src/removed.txt")));
    }

    app.state.select(Some(0)); // Staged header.
    input::process_key(&mut app, relative);
    assert!(app.sel.copy_requested.is_none());
}

#[test]
fn preview_does_not_emit_osc52_from_file() {
    let f = TestDir::git();
    let payload = b"\x1b]52;c;UkVWSUVX\x07";
    fs::write(f.0.join("file.txt"), payload).unwrap();
    let mut app = f.app();
    app.state
        .select(app.entries.iter().position(|e| e.name == "file.txt"));
    app.update_preview_auto();
    let backend = ratatui::backend::CrosstermBackend::new(Vec::new());
    let mut term = Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 120, 24)),
        },
    )
    .unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
    let bytes = term.backend_mut().writer_mut();
    let contains = bytes.windows(payload.len()).any(|s| s == payload);
    eprintln!("Untrusted OSC52 reaches terminal output verbatim: {contains}");
    assert!(!contains, "viewing a file emits a clipboard command");
}

#[test]
fn missing_upstream_does_not_use_unrelated_origin_counts() {
    let f = TestDir::git();
    git_cmd(&f.0, &["commit", "--allow-empty", "-qm", "base"]);
    git_cmd(&f.0, &["branch", "-M", "main"]);
    git_cmd(&f.0, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git_cmd(&f.0, &["commit", "--allow-empty", "-qm", "ahead"]);
    let repo = git2::Repository::open(&f.0).unwrap();
    assert_eq!(GitState::from_repo(&repo).ahead_behind, Some((1, 0)));
    git_cmd(&f.0, &["remote", "add", "other", "."]);
    git_cmd(&f.0, &["config", "branch.main.remote", "other"]);
    git_cmd(&f.0, &["config", "branch.main.merge", "refs/heads/trunk"]);
    assert_eq!(GitState::from_repo(&repo).ahead_behind, None);
}

#[test]
fn sync_rejects_changed_checkout() {
    let f = TestDir::git();
    fs::write(f.0.join("file.txt"), b"base\n").unwrap();
    git_cmd(&f.0, &["add", "."]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    git_cmd(&f.0, &["branch", "-M", "main"]);
    git_cmd(&f.0, &["branch", "feature"]);
    fs::write(f.0.join("file.txt"), b"main change\n").unwrap();
    git_cmd(&f.0, &["commit", "-qam", "main change"]);
    // A local upstream keeps the reproduction entirely on disk.
    git_cmd(&f.0, &["config", "branch.main.remote", "."]);
    git_cmd(&f.0, &["config", "branch.main.merge", "refs/heads/main"]);
    git_cmd(&f.0, &["checkout", "-q", "feature"]);
    let before = git_cmd(&f.0, &["rev-parse", "feature"]);
    let result = git::sync::run_git_sync(f.0.clone(), "main".into(), 0, 1, git::SyncMode::Background);
    let after = git_cmd(&f.0, &["rev-parse", "feature"]);
    eprintln!(
        "sync main error={:?}; feature unexpectedly changed={}",
        result.error,
        before != after
    );
    assert_eq!(
        before, after,
        "syncing main modified feature after a checkout"
    );
}

#[test]
fn untracked_decoration_scaling() {
    use std::collections::{HashMap, HashSet};
    let f = TestDir::git();
    let mut app = f.app();
    for n in [5_000, 10_000, 20_000] {
        app.entries = (0..n)
            .map(|i| Entry {
                is_dir: true,
                ..entry(&format!("dir{i:05}"))
            })
            .collect();
        let result = git::GitStatusResult {
            cwd: f.0.clone(),
            git: GitState {
                repo_root: Some(f.0.clone()),
                ..GitState::default()
            },
            rel_prefix: String::new(),
            cwd_ignored: false,
            status_map: HashMap::new(),
            dir_counts: HashMap::new(),
            ignored_dirs: HashSet::new(),
            untracked_dirs: (0..n).map(|i| format!("dir{i:05}")).collect(),
            unstaged_stats: HashMap::new(),
            staged_files: Vec::new(),
            working: None,
            working_index: None,
        };
        let t = Instant::now();
        app.apply_git_status(result);
        eprintln!("untracked decoration dirs={n} elapsed={:?}", t.elapsed());
        assert!(
            app.entries
                .iter()
                .all(|e| e.git_status == GitFileStatus::Untracked)
        );
    }
}

#[test]
fn highlight_long_line_measurement() {
    for (name, unit) in [
        ("large.json", "\"key\":123,"),
        ("large.rs", "let x = 123; "),
        ("large.js", "const x = 123; "),
    ] {
        let text = format!("{{{}null}}\n", unit.repeat(16_000));
        let mut state = init_hl_state(name, Some(&text));
        let mut out = Vec::new();
        let t = Instant::now();
        advance_hl(&text, &mut state, &mut out);
        eprintln!(
            "highlight {name} bytes={} elapsed={:?}",
            text.len(),
            t.elapsed()
        );
        assert!(
            state.is_none() && out.is_empty(),
            "oversized syntax lines should settle as plain text"
        );
    }
}

#[test]
fn partial_image_block_does_not_panic() {
    use git::diff::{DiffLineKind, ImgSizing, make_diff_line, make_single_span};
    let fixture = TestDir::git();
    let mut app = fixture.app();
    let mut view: Vec<_> = (0..18)
        .map(|_| {
            make_diff_line(
                DiffLineKind::Unchanged,
                None,
                None,
                make_single_span("context", false),
            )
        })
        .collect();
    let mut images = Vec::new();
    // A short image centered in a 12-row block whose first row is just
    // visible at the bottom of the viewport, as happens during scrolling.
    git::diff::push_image_block(
        &mut view,
        &mut images,
        git::diff::ImgSide::Bytes(vec![1]),
        git::diff::ImgSide::Absent,
        None,
    );
    app.preview.diff.view = view.into();
    app.preview.diff.set_images(images, ImgSizing::Fixed);
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
    term.draw(|f| draw(f, &mut app)).unwrap();
    app.install_diff_image(
        0,
        Ok((Arc::new(image::DynamicImage::new_rgba8(4, 4)), (4, 4))),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.img.work_running() {
        app.advance_pending_images();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let slot = &app.preview.diff.images[0];
    eprintln!(
        "image block start={} rows={} actual={:?} preview={:?}",
        slot.spec.view_start,
        slot.spec.rows,
        slot.proto.as_ref().unwrap().size(),
        app.preview.rect
    );
    term.draw(|f| draw(f, &mut app)).unwrap();
}

#[test]
fn full_diff_word_budget_measurement() {
    let make = |mut seed: u32| -> String {
        let mut s = String::new();
        for _ in 0..1900 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            s.push((b'a' + ((seed >> 16) % 26) as u8) as char);
            s.push(' ');
        }
        s.push('\n');
        s.repeat(200)
    };
    let fixture = TestDir::git();
    fs::write(fixture.0.join("data.txt"), make(123)).unwrap();
    git_cmd(&fixture.0, &["add", "data.txt"]);
    git_cmd(&fixture.0, &["commit", "-qm", "base"]);
    let content = make(456);
    fs::write(fixture.0.join("data.txt"), &content).unwrap();
    let repo = git2::Repository::open(&fixture.0).unwrap();
    let mut file = entry("data.txt");
    file.git_status = GitFileStatus::Modified;
    let t = Instant::now();
    let result = worktree_diff(&repo, &fixture.0, &file);
    eprintln!(
        "actual full diff: {} bytes each side, {} view rows, {:?}",
        content.len(),
        result.view.len(),
        t.elapsed()
    );
    assert!(t.elapsed() < std::time::Duration::from_secs(3));
    assert!(!result.hunks.is_empty());
}

#[test]
fn switch_option_like_ref_preserves_dirty_worktree() {
    let fixture = TestDir::git();
    fs::write(fixture.0.join("file.txt"), b"committed\n").unwrap();
    git_cmd(&fixture.0, &["add", "file.txt"]);
    git_cmd(&fixture.0, &["commit", "-qm", "base"]);
    git_cmd(&fixture.0, &["update-ref", "refs/heads/-f", "HEAD"]);
    let repo = git2::Repository::open(&fixture.0).unwrap();
    assert!(git::list_branches(&repo).iter().any(|b| b.name == "-f"));
    fs::write(fixture.0.join("file.txt"), b"uncommitted work\n").unwrap();
    assert!(git::run_git_switch(&fixture.0, "-f").is_err());
    let bytes = fs::read(fixture.0.join("file.txt")).unwrap();
    eprintln!("selected branch -f; worktree bytes after switch={bytes:?}");
    assert_eq!(
        bytes, b"uncommitted work\n",
        "branch text was interpreted as force-checkout"
    );
}

#[cfg(unix)]
#[test]
fn raw_filename_identity_survives_selection_and_status_application() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::os::unix::ffi::OsStringExt;
    let f = TestDir::git();
    let raw = PathBuf::from(std::ffi::OsString::from_vec(b"a\xff.txt".to_vec()));
    let mut invalid = entry("a�.txt");
    invalid.path = raw.clone();
    let valid = entry("a�.txt");
    let mut app = f.app();
    app.entries = vec![invalid, valid];
    app.state.select(Some(0));
    assert_eq!(app.selected_path().unwrap().0, f.0.join(&raw));
    assert_eq!(app.find_unified_index(&raw, false), Some(0));
    assert_eq!(app.find_unified_index(Path::new("a�.txt"), false), Some(1));
    let repo = git2::Repository::open(&f.0).unwrap();
    let mut status = git::scan_status_with_repo(&repo, f.0.clone(), false);
    status.git.repo_root = Some(f.0.clone());
    status
        .status_map
        .insert("a�.txt".into(), GitFileStatus::Modified);
    status.unstaged_stats.insert("a�.txt".into(), (1, 2));
    app.apply_git_status(status);
    assert_eq!(app.entries[0].diff_stat, None);
    assert_eq!(app.entries[1].diff_stat, Some((1, 2)));
    assert_eq!(app.selected_path().unwrap().0, f.0.join(&raw));
    assert_eq!(app.entries[0].git_status, GitFileStatus::Clean);
    assert_eq!(app.entries[1].git_status, GitFileStatus::Modified);
    input::process_key(&mut app, KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(matches!(app.sel.copy_requested, Some(CopyRequest::Path(path))
        if path.as_os_str().as_encoded_bytes() == b"a\xff.txt"));
}

#[cfg(unix)]
#[test]
fn scoped_status_never_borrows_a_lossy_directory_alias() {
    use std::os::unix::ffi::OsStrExt;
    let f = TestDir::git();
    let alias = f.0.join("dir�");
    fs::create_dir(&alias).unwrap();
    fs::write(alias.join("staged"), "test").unwrap();
    git_cmd(&f.0, &["add", "."]);
    let repo = git2::Repository::open(&f.0).unwrap();
    let raw = f.0.join(std::ffi::OsStr::from_bytes(b"dir\xff"));
    let status = git::scan_status_with_repo(&repo, raw, true);
    assert!(status.staged_files.is_empty());
    assert_eq!(status.working.unwrap().0.len(), 1);
}

#[test]
fn diff_detects_changes_between_distinct_invalid_utf8_bytes() {
    let f = TestDir::git();
    fs::write(f.0.join("data.txt"), b"same\nold \xe9\n").unwrap();
    git_cmd(&f.0, &["add", "data.txt"]);
    git_cmd(&f.0, &["commit", "-qm", "base"]);
    let expected = b"same\nold \xff\n";
    fs::write(f.0.join("data.txt"), expected).unwrap();
    let repo = git2::Repository::open(&f.0).unwrap();
    let mut file = entry("data.txt");
    file.git_status = GitFileStatus::Modified;
    let result = worktree_diff(&repo, &f.0, &file);
    assert_eq!(
        result.hunks.len(),
        1,
        "lossy display equality must not hide a byte change"
    );
    let mut child = Command::new("git")
        .arg("-C")
        .arg(&f.0)
        .args(["apply", "--cached"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&result.hunks[0].patch)
        .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
    assert_eq!(git_cmd(&f.0, &["show", ":data.txt"]), expected);
}

#[test]
fn sync_and_checkout_requests_are_mutually_exclusive() {
    let f = TestDir::git();
    let mut app = f.app();
    app.git.branch = Some("main".into());
    app.git.ahead_behind = Some((1, 0));
    app.apply(Action::GitSync);
    assert!(app.sync.pending.is_some());
    app.open_branch_picker();
    assert!(!app.picker.open);
    app.sync.pending = None;
    app.sync.running = true;
    app.open_branch_picker();
    assert!(!app.picker.open);
    app.sync.running = false;
    app.switch.pending = Some((f.0.clone(), "next".into()));
    app.apply(Action::GitSync);
    assert!(app.sync.pending.is_none());
    app.switch.pending = None;
    app.switch.running = true;
    app.apply(Action::GitSync);
    assert!(app.sync.pending.is_none());
    app.switch.running = false;
    app.apply(Action::GitSync);
    app.git.branch = Some("other".into());
    assert_eq!(app.sync.pending.unwrap().branch, "main");
}

#[test]
fn tiny_previews_clip_selection_and_diff_gutters() {
    let f = TestDir::git();
    fs::write(f.0.join("text"), "content\n").unwrap();
    let mut app = f.app();
    app.state
        .select(app.entries.iter().position(|e| e.name == "text"));
    app.update_preview_auto();
    app.sel.selection = Some(Selection {
        anchor: (0, 0),
        end: (100, 100),
    });
    for diff in [false, true] {
        if diff {
            app.preview.diff.view = Arc::new([git::diff::make_diff_line(
                git::DiffLineKind::Added,
                None,
                Some(1),
                git::diff::make_single_span("changed", true),
            )]);
        }
        for w in 0..12 {
            for h in [0, 1, 5, 24, 80] {
                let mut term = Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
                term.draw(|frame| draw(frame, &mut app)).unwrap();
            }
        }
    }
}

#[test]
fn selection_uses_release_position_and_copies_wrapped_unicode_text() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    let f = TestDir::git();
    fs::write(f.0.join("text"), "ab字e\u{301}👩‍💻\tZ  \r\n\r\nlast").unwrap();
    let mut app = f.app();
    app.state.select(app.find_unified_index(Path::new("text"), false));
    app.update_preview_auto();
    let area = Rect::new(0, 0, 8, 8); // five text columns after the gutter
    app.preview.rect = area;
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height)).unwrap();
    let frame = term.draw(|f| ui::preview::draw_preview(f, area, &mut app)).unwrap();
    let x = app.sel.text.content_x;
    let top = area.y + 1;
    let mouse = |app: &mut App, kind, column, row| {
        input::process_mouse(app, MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE });
    };
    let left = MouseButton::Left;
    mouse(&mut app, MouseEventKind::Down(left), x + 3, top); // continuation of 字
    mouse(&mut app, MouseEventKind::Up(left), x + 3, top);
    assert_eq!(app.sel.text.copy(frame.buffer, app.sel.selection.unwrap()).as_deref(), Some("字"));

    mouse(&mut app, MouseEventKind::Down(left), x + 1, top + 4);
    mouse(&mut app, MouseEventKind::Drag(left), x + 3, top);
    mouse(&mut app, MouseEventKind::Up(left), x + 2, top);
    mouse(&mut app, MouseEventKind::Drag(left), x + 1, top); // no button press in progress
    input::process_key(&mut app, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(app.sel.copy_requested, Some(CopyRequest::Selection(_))));
    assert_eq!(
        app.sel.text.copy(frame.buffer, app.sel.selection.unwrap()).as_deref(),
        Some("字e\u{301}👩‍💻  Z  \n\nla"),
    );
    let frame = term.draw(|f| ui::preview::draw_preview(f, area, &mut app)).unwrap();
    assert!(frame.buffer[(x + 2, top)].modifier.contains(Modifier::REVERSED));
    assert!(frame.buffer[(x + 3, top)].modifier.contains(Modifier::REVERSED));
    assert!(!frame.buffer[(x + 1, top)].modifier.contains(Modifier::REVERSED));
    input::process_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.sel.selection.is_none());

    mouse(&mut app, MouseEventKind::Down(left), x, top);
    input::process_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
    assert!(app.sel.selection.is_none());
    assert!(!app.sel.text.starts_at(ratatui::layout::Position::new(x, top)));
}

#[test]
fn streamed_selection_copies_across_wraps_and_blank_lines() {
    let f = TestDir::git();
    let path = f.0.join("large.txt");
    let contents = format!("ab字e\u{301}👩‍💻Z  \r\n\r\nlast\n{}", "padding\n".repeat(50_000));
    fs::write(&path, contents).unwrap();
    let mut app = f.app();
    app.state.select(app.find_unified_index(Path::new("large.txt"), false));
    app.update_preview_auto();
    let gutter = app.preview.stream.as_ref().unwrap().gutter() as u16;
    let area = Rect::new(0, 0, gutter + 6, 8);
    app.preview.rect = area;
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height)).unwrap();
    term.draw(|f| ui::preview::draw_preview(f, area, &mut app)).unwrap();
    let stream = app.preview.stream.as_mut().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !stream.poll() {
        assert!(Instant::now() < deadline, "stream page did not load");
        std::thread::sleep(Duration::from_millis(1));
    }
    let frame = term.draw(|f| ui::preview::draw_preview(f, area, &mut app)).unwrap();
    let x = app.sel.text.content_x;
    let selection = Selection { anchor: (x, 1), end: (x + 3, 4) };
    assert_eq!(
        app.sel.text.copy(frame.buffer, selection).as_deref(),
        Some("ab字e\u{301}👩‍💻Z  \n\nlast"),
    );
    app.sel.selection = Some(selection);
    let smaller = Rect { width: area.width - 1, ..area };
    term.draw(|f| ui::preview::draw_preview(f, smaller, &mut app)).unwrap();
    assert!(app.sel.selection.is_none());
}

#[test]
fn browser_and_log_selection_exclude_diff_controls_and_images() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use git::diff::{DiffLineKind as Kind, InlineSpan, make_diff_line, make_single_span};

    let f = TestDir::git();
    let mut app = f.app();
    app.preview.diff.view = Arc::new([
        make_diff_line(Kind::Removed, Some(1), None, make_single_span("old  ", false)),
        make_diff_line(Kind::HunkButtons, Some(0), None, Vec::new()),
        make_diff_line(Kind::Image, Some(0), Some(0), Vec::new()),
        make_diff_line(Kind::FileHeader, Some(1), Some(1), make_single_span("file.txt", false)),
        make_diff_line(Kind::HunkHeader, Some(0), Some(1), Vec::new()),
        make_diff_line(Kind::Added, None, Some(1), vec![
            InlineSpan::new("e".into(), true),
            InlineSpan::new("\u{301}new".into(), false),
        ]),
    ]);
    app.preview.diff.file_headers = Arc::new([3]);
    app.preview.diff.hunk_starts = Arc::new([4]);
    let area = Rect::new(0, 0, 50, 8);
    app.preview.rect = area;
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height)).unwrap();
    for log in [false, true] {
        app.git_mode.active = log;
        let frame = term.draw(|f| ui::preview::draw_preview(f, area, &mut app)).unwrap();
        let x = app.sel.text.content_x;
        let mouse = |app: &mut App, kind, column, row| {
            input::process_mouse(app, MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE });
        };
        let left = MouseButton::Left;
        for (col, row) in [(0, 0), (x, 1), (x, 2), (x, 3), (x, 4), (x, 7)] {
            mouse(&mut app, MouseEventKind::Down(left), col, row);
            assert!(app.sel.selection.is_none());
        }
        mouse(&mut app, MouseEventKind::Down(left), x, 0);
        mouse(&mut app, MouseEventKind::Up(left), 100, 100);
        input::process_key(&mut app, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(app.sel.copy_requested, Some(CopyRequest::Selection(_))));
        assert_eq!(app.sel.text.copy(frame.buffer, app.sel.selection.unwrap()).as_deref(), Some("old  \ne\u{301}new"));
        input::process_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.sel.selection.is_none());
        assert_eq!(app.git_mode.active, log);
    }
}

#[test]
fn short_diff_preview_keeps_its_footer_inside_the_pane() {
    let (_fixture, mut app, _) = refresh_fixture();
    assert_eq!(app.preview.diff.hunk_starts.len(), 1);
    for height in [1, 2, 3, 4] {
        let area = Rect::new(0, 0, 60, height);
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height)).unwrap();
        term.draw(|f| ui::preview::draw_preview(f, area, &mut app)).unwrap();
        let bottom: String = (0..area.width)
            .map(|x| term.backend().buffer()[(x, height - 1)].symbol())
            .collect();
        assert_eq!(bottom.contains("Hunk 1/1"), height == 4);
    }
}

#[test]
fn wrapped_file_names_render_and_click_as_one_entry() {
    let fixture = TestDir::git();
    let name = "a_very_long_filename_without_spaces.txt";
    fs::write(fixture.0.join(name), "").unwrap();
    fs::write(fixture.0.join("z.txt"), "").unwrap();
    let mut app = fixture.app();
    // Isolate the file pane so its width and height are deterministic.
    app.entries.retain(|e| !e.name.starts_with('.'));
    app.list_rect = Rect::new(0, 0, 16, 8);
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(16, 8)).unwrap();
    term.draw(|f| ui::list::draw_list(f, app.list_rect, &mut app)).unwrap();
    let height = ui::list::row_height(&app, 0);
    assert!(height > 1);
    let buffer = term.backend().buffer();
    let displayed: String = (0..height as u16).flat_map(|y| (5..16).map(move |x| (x, y)))
        .map(|pos| buffer[pos].symbol()).collect();
    assert_eq!(displayed.trim_end(), name);
    for line in 0..height {
        assert_eq!(ui::list::row_at_line(&app, line), Some(0));
    }
    assert_eq!(ui::list::row_at_line(&app, height), Some(1));
    app.state.select(Some(1));
    input::process_mouse(&mut app, crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 7, row: 1, modifiers: crossterm::event::KeyModifiers::NONE,
    });
    assert_eq!(app.state.selected(), Some(0));

    // The same layout drives both working-tree and historical Git file rows.
    app.git_mode.list_rect = app.list_rect;
    app.git_mode.rows = vec![
        git_mode::GitRow::Working { staged: false },
        git_mode::GitRow::WorkingFile { staged: false, entry: app.entries[0].clone() },
        git_mode::GitRow::File { ci: 0, entry: app.entries[1].clone() },
    ];
    let git_height = app.git_mode.row_height(1) as usize;
    assert!(git_height > 1);
    for line in 2..2 + git_height {
        assert_eq!(app.git_mode.row_at_line(line), Some(1));
    }
    assert_eq!(app.git_mode.row_at_line(2 + git_height), Some(2));
}

#[test]
fn wrapped_search_paths_keep_selection_visible_and_clickable() {
    let mut search = search::SearchState::default();
    search.set_results_rect(Rect::new(0, 0, 16, 6));
    search.set_results((0..12).map(|i| search::SearchHit::File {
        rel_path: format!("folder/long_filename_{i}.txt").into(), match_range: (0, 4),
    }).collect());
    search.selected = 8;
    search.ensure_visible();
    let before: usize = (search.scroll..search.selected).map(|i| search.result_height(i)).sum();
    assert!(before + search.result_height(search.selected) <= 6);
    assert_eq!(search.row_at_line(before + 1), Some(8));
    search.scroll_by(100);
    let last_offset = search.max_scroll();
    assert_eq!(search.scroll, last_offset);

    assert!(search.result_height(0) > 1);
    search.set_results_rect(Rect::new(0, 0, 80, 6));
    assert_eq!(search.result_height(0), 1);
    search.set_results_rect(Rect::new(0, 0, 16, 6));
    assert!(search.result_height(0) > 1);
    search.query.clear();
    search.touch();
    search.set_results(vec![search::SearchHit::File {
        rel_path: "short.rs".into(), match_range: (0, 1),
    }]);
    assert_eq!(search.result_height(0), 1);
}

#[test]
fn default_file_edit_uses_a_text_editor_for_any_extension() {
    let path = Path::new("/project/example.command");
    let command = util::default_editor_command(path);
    let args: Vec<_> = command.get_args().collect();
    #[cfg(target_os = "macos")]
    {
        assert_eq!(command.get_program(), "/usr/bin/open");
        assert_eq!(args, [std::ffi::OsStr::new("-t"), path.as_os_str()]);
    }
    #[cfg(not(target_os = "macos"))]
    {
        #[cfg(windows)]
        assert!(Path::new(command.get_program()).ends_with("System32/notepad.exe"));
        #[cfg(not(windows))]
        assert_eq!(command.get_program(), "vi");
        assert_eq!(args, [path.as_os_str()]);
    }
}

#[cfg(unix)]
#[test]
fn editor_accepts_quoted_arguments_and_a_literal_filename() {
    let f = TestDir::git();
    let path = f.0.join("name with spaces.txt");
    fs::write(&path, "file").unwrap();
    let editor = std::ffi::OsStr::new(r#"sh -c 'test "$1" = "two words" && test -f "$2"' editor 'two words'"#);
    assert!(util::editor_command(editor, &path).unwrap().status().unwrap().success());
}

#[test]
fn editor_resolves_the_program_separately_from_path_arguments() {
    use std::ffi::OsStr;
    let f = TestDir::git();
    let file = f.0.join("selected file");
    let editor = f.0.join("My Editor");
    fs::write(&editor, "").unwrap();
    let command = util::editor_command(editor.as_os_str(), &file).unwrap();
    assert_eq!(command.get_program(), editor);
    assert_eq!(command.get_args().collect::<Vec<_>>(), [file.as_os_str()]);

    for options in ["code", "code --config project/config"] {
        let command = util::editor_command(OsStr::new(options), &file).unwrap();
        assert_eq!(command.get_program(), "code");
        let mut expected: Vec<_> = options.split_whitespace().skip(1).map(OsStr::new).collect();
        expected.push(file.as_os_str());
        assert_eq!(command.get_args().collect::<Vec<_>>(), expected);
    }
    assert!(util::editor_command(OsStr::new("code '"), &file).is_err());
}

#[cfg(unix)]
#[test]
fn desktop_opener_is_reaped_after_returning() {
    use std::os::unix::fs::PermissionsExt;
    let f = TestDir::git();
    let script = f.0.join("open");
    let pid_file = f.0.join("pid");
    fs::write(&script, r#"#!/bin/sh
echo "$$" > "$1"
"#).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    util::spawn_detached(script.to_str().unwrap(), &pid_file).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(pid) = fs::read_to_string(&pid_file)
            && !pid.trim().is_empty()
            && !Command::new("kill").args(["-0", pid.trim()]).output().unwrap().status.success()
        {
            break;
        }
        assert!(Instant::now() < deadline, "opener still in process table");
        std::thread::sleep(Duration::from_millis(10));
    }
}
