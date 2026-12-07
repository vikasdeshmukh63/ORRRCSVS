use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use config::registry::Registry;
use config::service::Settings;
use exthost::scan::scan_extension;
use gpui::{TestAppContext, VisualTestContext};
use serde_json::json;

use super::*;
use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::theme::load_theme;

#[test]
fn confirm_before_close_asks_always_or_for_keyboard_only() {
    assert!(asks_before_close(&json!("always"), false));
    assert!(asks_before_close(&json!("keyboardOnly"), true));
    assert!(!asks_before_close(&json!("keyboardOnly"), false));
    assert!(!asks_before_close(&json!("never"), true));
}

/// A folder with `a.txt` (holding "a") open and `settings_json` as its folder and user settings (`files.hotExit`
/// is an application setting).
fn open<'a>(cx: &'a mut TestAppContext, settings_json: &str) -> (gpui::Entity<Workbench>, &'a mut VisualTestContext, PathBuf) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    static OPENED: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("code-gpui-lifecycle-{}-{}", std::process::id(), OPENED.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    std::fs::write(dir.join(".vscode/settings.json"), settings_json).unwrap();
    std::fs::create_dir_all(dir.join("User")).unwrap();
    std::fs::write(dir.join("User/settings.json"), settings_json).unwrap();
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    let workspace = config::workspace::Workspace::folder(dir.clone());
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), dir.join("User"), Some(workspace.clone()))));
    let (workbench, cx) = cx.add_window_view(|window, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), Some(workspace), Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx);
        workbench.open_file(dir.join("a.txt"), true, window, cx);
        workbench
    });
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("type", vec![json!({ "text": "x" })], window, cx));
    cx.run_until_parked();
    (workbench, cx, dir)
}

/// Runs a quit shutdown; true when nothing vetoed.
fn quit(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext) -> bool {
    let shut_down = Rc::new(Cell::new(false));
    let done = shut_down.clone();
    workbench.update_in(cx, |workbench, window, cx| workbench.shutdown(ShutdownReason::Quit, window, cx, move |_, _, _| done.set(true)));
    cx.run_until_parked();
    shut_down.get()
}

fn a_is_dirty(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext, dir: &Path) -> bool {
    workbench.read_with(cx, |workbench, _| workbench.editors.model("file", &dir.join("a.txt")).unwrap().is_dirty())
}

/// workingCopyBackupTracker.test.ts 'onWillShutdown - auto save is ON'.
#[gpui::test]
fn auto_save_saves_before_the_shutdown(cx: &mut TestAppContext) {
    let (workbench, cx, dir) = open(cx, r#"{ "files.autoSave": "onFocusChange", "files.hotExit": "off" }"#);
    assert!(a_is_dirty(&workbench, cx, &dir));
    assert!(quit(&workbench, cx));
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "xa");
    assert!(!a_is_dirty(&workbench, cx, &dir));
}

/// workingCopyBackupTracker.test.ts 'onWillShutdown - no veto if user does not want to save': without dialogs
/// (extension tests) `showSaveConfirm` answers Don't Save, which reverts.
#[gpui::test]
fn dont_save_reverts_and_shuts_down(cx: &mut TestAppContext) {
    let (workbench, cx, dir) = open(cx, r#"{ "files.hotExit": "off" }"#);
    workbench.update(cx, |workbench, _| workbench.skip_dialogs = true);
    assert!(quit(&workbench, cx));
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "a");
    assert!(!a_is_dirty(&workbench, cx, &dir));
}

/// Leaves dirty `a.txt` in its group and opens `b.txt` in a new active group.
fn open_b_in_another_group(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext, dir: &Path) {
    std::fs::write(dir.join("b.txt"), "b").unwrap();
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.open_file(dir.join("b.txt"), true, window, cx);
        _ = workbench.execute_command("workbench.action.moveEditorToNextGroup", vec![], window, cx);
    });
    cx.run_until_parked();
    assert!(workbench.read_with(cx, |workbench, _| workbench.editors.has_several_groups()));
    assert!(a_is_dirty(workbench, cx, dir));
}

/// The shutdown auto saves a dirty file whose only editor is in a group other than the active one.
#[gpui::test]
fn auto_save_saves_a_file_in_another_group_before_the_shutdown(cx: &mut TestAppContext) {
    let (workbench, cx, dir) = open(cx, r#"{ "files.autoSave": "onWindowChange", "files.hotExit": "off" }"#);
    open_b_in_another_group(&workbench, cx, &dir);
    assert!(quit(&workbench, cx));
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "xa");
    assert!(!a_is_dirty(&workbench, cx, &dir));
}

/// Don't Save reverts a dirty file whose only editor is in a group other than the active one.
#[gpui::test]
fn dont_save_reverts_a_file_in_another_group(cx: &mut TestAppContext) {
    let (workbench, cx, dir) = open(cx, r#"{ "files.hotExit": "off" }"#);
    workbench.update(cx, |workbench, _| workbench.skip_dialogs = true);
    open_b_in_another_group(&workbench, cx, &dir);
    assert!(quit(&workbench, cx));
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "a");
    assert!(!a_is_dirty(&workbench, cx, &dir));
}

/// fileCommands.ts `saveAll`: `editorService.saveAll` saves the dirty editors of every group.
#[gpui::test]
fn save_all_saves_a_file_in_another_group(cx: &mut TestAppContext) {
    let (workbench, cx, dir) = open(cx, "{}");
    open_b_in_another_group(&workbench, cx, &dir);
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.files.saveAll", vec![], window, cx));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "xa");
    assert!(!a_is_dirty(&workbench, cx, &dir));
}

/// mainThreadWorkspace.ts `$saveAll`.
#[gpui::test]
fn the_hosts_save_all_saves_a_file_in_another_group(cx: &mut TestAppContext) {
    let (workbench, cx, dir) = open(cx, "{}");
    open_b_in_another_group(&workbench, cx, &dir);
    workbench.update(cx, |workbench, cx| _ = workbench.save_all(false, cx));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "xa");
    assert!(!a_is_dirty(&workbench, cx, &dir));
}

/// mainThreadEditors.ts `_workbench.revertAllDirty` reverts `workingCopyService.dirtyWorkingCopies`, whatever their group.
#[gpui::test]
fn revert_all_dirty_reverts_a_file_in_another_group(cx: &mut TestAppContext) {
    let (workbench, cx, dir) = open(cx, "{}");
    open_b_in_another_group(&workbench, cx, &dir);
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("_workbench.revertAllDirty", vec![], window, cx));
    cx.run_until_parked();
    assert!(!a_is_dirty(&workbench, cx, &dir));
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "a");
}

/// window.ts `updateDocumentEdited` follows `workingCopyService.hasDirty`, whatever the dirty file's group.
#[gpui::test]
fn the_window_is_edited_while_a_file_in_another_group_is_dirty(cx: &mut TestAppContext) {
    let (workbench, cx, dir) = open(cx, "{}");
    open_b_in_another_group(&workbench, cx, &dir);
    let edited = workbench.update_in(cx, |workbench, window, _| {
        workbench.sync_window_title(window);
        workbench.lifecycle.document_edited
    });
    assert!(edited);
}
