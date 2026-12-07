use super::*;

/// fontInfo.ts `BareFontInfo._create`: 0 is the golden ratio of the font size, under 8 a multiple of it, rounded and
/// at least 8; the zoom scales the size and the line height, which `FontInfo` truncates.
#[test]
fn the_line_height_follows_the_font_size_like_upstream() {
    let golden = if cfg!(target_os = "macos") { 1.5 } else { 1.35 };
    assert_eq!(bare_font_info(EDITOR_FONT, 12., 0., 1.), EditorFont { family: EDITOR_FONT, size: 12., line_height: (12. * golden as f32).round() });
    assert_eq!(bare_font_info(EDITOR_FONT, 13.5, 1.6, 1.).line_height, 22.);
    assert_eq!(bare_font_info(EDITOR_FONT, 12., 30., 1.).line_height, 30.);
    assert_eq!(bare_font_info(EDITOR_FONT, 6., 1., 1.).line_height, 8.);
    let zoomed = bare_font_info(EDITOR_FONT, 12., 18., 1.1);
    assert!((zoomed.size - 13.2).abs() < 1e-4);
    assert_eq!(zoomed.line_height, 19.);
}

/// A CSS `font-family` list: its families in order, quotes and blanks dropped, `monospace` the port's editor font.
#[test]
fn a_font_family_list_is_split_like_css() {
    let families: Vec<_> = font_family_candidates(" 'JetBrains Mono', \"Fira Code\",, monospace ").collect();
    assert_eq!(families, ["JetBrains Mono", "Fira Code", EDITOR_FONT]);
}

/// textEditor.ts `updateEditorConfiguration`: the code editor measures and draws with the user's `editor.fontSize`,
/// `editor.fontFamily` and `editor.lineHeight`, its language's block over them.
#[gpui::test]
fn the_code_editor_draws_with_the_configured_font(cx: &mut gpui::TestAppContext) {
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("code-gpui-editor-font-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("User")).unwrap();
    let settings = r#"{ "editor.fontSize": 13.5, "editor.fontFamily": "'No Such Font', monospace", "[plaintext]": { "editor.lineHeight": 24 } }"#;
    std::fs::write(dir.join("User/settings.json"), settings).unwrap();
    std::fs::write(dir.join("a.txt"), "a\n").unwrap();
    let settings = config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None);
    let settings = std::sync::Arc::new(std::sync::Mutex::new(settings));
    let host = crate::host_sync::HostSync::new(std::sync::mpsc::channel().0);
    let (workbench, cx) = cx.add_window_view(|window, cx| {
        let mut workbench = Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), settings, host, cx);
        workbench.open_file(dir.join("a.txt"), true, window, cx);
        workbench
    });
    cx.run_until_parked();
    // `GOLDEN_LINE_HEIGHT_RATIO` of 13.5: 20.25 on macOS, 18.225 elsewhere.
    let golden = if cfg!(target_os = "macos") { 20. } else { 18. };
    workbench.update_in(cx, |workbench, window, _| {
        let metrics = workbench.editor_metrics(workbench.editors.active().unwrap(), window);
        assert_eq!((metrics.font_family, metrics.font_size, metrics.line_height), (EDITOR_FONT, 13.5, 24.));
        assert_eq!(workbench.global_editor_font(window), EditorFont { family: EDITOR_FONT, size: 13.5, line_height: golden });
        assert_eq!(workbench.global_editor_font_info().line_height, golden);
    });
    std::fs::remove_dir_all(dir).unwrap();
}
