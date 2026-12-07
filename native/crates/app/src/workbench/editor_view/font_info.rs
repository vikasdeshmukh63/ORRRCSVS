//! fontInfo.ts `BareFontInfo._create` and fontInfoFromSettings.ts: the code editor's font family, size and line
//! height from `editor.fontFamily`, `editor.fontSize` and `editor.lineHeight`, scaled by the editor zoom.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use gpui::{Window, font};

use super::EDITOR_FONT;
use crate::editor::OpenEditor;
use crate::workbench::Workbench;
use crate::workbench::editor_options::{FONT_FAMILY, FONT_SIZE, LINE_HEIGHT};

/// fontInfo.ts `GOLDEN_LINE_HEIGHT_RATIO`.
const GOLDEN_LINE_HEIGHT_RATIO: f32 = if cfg!(target_os = "macos") { 1.5 } else { 1.35 };
/// fontInfo.ts `MINIMUM_LINE_HEIGHT`.
const MINIMUM_LINE_HEIGHT: f32 = 8.;

/// The font a code editor draws its text with, the zoom applied.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(in crate::workbench) struct EditorFont {
    pub(in crate::workbench) family: &'static str,
    pub(in crate::workbench) size: f32,
    pub(in crate::workbench) line_height: f32,
}

impl Workbench {
    /// fontInfoFromSettings.ts `createBareFontInfoFromValidatedSettings` of `editor`'s options, with the editor zoom.
    pub(in crate::workbench) fn editor_font(&self, editor: &OpenEditor, window: &Window) -> EditorFont {
        let family = resolve_family(&self.editor_option(editor, &FONT_FAMILY), window);
        bare_font_info(family, self.editor_option(editor, &FONT_SIZE), self.editor_option(editor, &LINE_HEIGHT), self.editor_zoom.multiplier())
    }

    /// `editor_font` outside a code editor: no language override.
    pub(in crate::workbench) fn global_editor_font(&self, window: &Window) -> EditorFont {
        let family = resolve_family(&self.global_editor_option(&FONT_FAMILY), window);
        bare_font_info(family, self.global_editor_option(&FONT_SIZE), self.global_editor_option(&LINE_HEIGHT), self.editor_zoom.multiplier())
    }

    /// `editor_font_info`'s size without its family lookup (a lock and the option's `String`): the em of the
    /// decorations, read once per inlay hint, color box or code lens.
    pub(in crate::workbench) fn editor_font_size(&self, editor: &OpenEditor) -> f32 {
        self.editor_option(editor, &FONT_SIZE) * self.editor_zoom.multiplier()
    }

    /// `editor_font_size` of the active code editor, else the configuration's.
    pub(in crate::workbench) fn active_editor_font_size(&self) -> f32 {
        self.active_editor_option(&FONT_SIZE) * self.editor_zoom.multiplier()
    }

    /// `editor_font`'s family where the editor's text resolved it, for the parts drawn inside it.
    pub(in crate::workbench) fn editor_font_family(&self, editor: &OpenEditor) -> &'static str {
        RESOLVED.lock().unwrap().get(&self.editor_option(editor, &FONT_FAMILY)).copied().unwrap_or(EDITOR_FONT)
    }

    /// `editor_font` as the editor's text resolved it: the font info of the widgets drawn over a code editor.
    pub(in crate::workbench) fn editor_font_info(&self, editor: &OpenEditor) -> EditorFont {
        bare_font_info(self.editor_font_family(editor), self.editor_option(editor, &FONT_SIZE), self.editor_option(editor, &LINE_HEIGHT), self.editor_zoom.multiplier())
    }

    /// `editor_font_info` of the active code editor, else `global_editor_font_info`.
    pub(in crate::workbench) fn active_editor_font_info(&self) -> EditorFont {
        match self.editors.active() {
            Some(editor) => self.editor_font_info(editor),
            None => self.global_editor_font_info(),
        }
    }

    /// `global_editor_font` as an editor resolved it, else in the port's editor font: the font info of the views
    /// that read the `editor` configuration (`createBareFontInfoFromRawSettings`).
    pub(in crate::workbench) fn global_editor_font_info(&self) -> EditorFont {
        let family = RESOLVED.lock().unwrap().get(&self.global_editor_option(&FONT_FAMILY)).copied().unwrap_or(EDITOR_FONT);
        bare_font_info(family, self.global_editor_option(&FONT_SIZE), self.global_editor_option(&LINE_HEIGHT), self.editor_zoom.multiplier())
    }
}

#[cfg(test)]
impl Workbench {
    /// For tests that measure in the editor's font: macOS's default Menlo 12px with 18px lines, on every platform
    /// (elsewhere upstream's default is 14px at a 1.35 ratio). `editor.lineHeight` 1.5 is a multiple of the size, so
    /// a test that changes `editor.fontSize` gets the same line height everywhere.
    pub(in crate::workbench) fn pin_editor_font(&mut self) {
        // `default_settings` has no user folder to write to: settings of a folder of the test's own.
        if !self.settings.lock().unwrap().user_home().exists() {
            let home = std::env::temp_dir().join(format!("code-gpui-{}-{}", crate::test_name(), std::process::id()));
            std::fs::create_dir_all(&home).unwrap();
            *self.settings.lock().unwrap() = config::service::Settings::load(config::registry::Registry::with_extensions(&[]), home, None);
        }
        self.update_setting("editor.fontFamily", serde_json::json!(EDITOR_FONT));
        self.update_setting("editor.fontSize", serde_json::json!(12));
        self.update_setting("editor.lineHeight", serde_json::json!(1.5));
        assert_eq!(self.global_editor_option(&LINE_HEIGHT), 1.5, "the settings take the pinned font");
    }
}

pub(in crate::workbench) fn bare_font_info(family: &'static str, font_size: f32, line_height: f32, zoom: f32) -> EditorFont {
    let line_height = match line_height {
        0. => GOLDEN_LINE_HEIGHT_RATIO * font_size,
        height if height < MINIMUM_LINE_HEIGHT => height * font_size,
        height => height,
    };
    let line_height = line_height.round().max(MINIMUM_LINE_HEIGHT);
    EditorFont { family, size: font_size * zoom, line_height: (line_height * zoom).trunc() }
}

/// The CSS `font-family` list's families in order, unquoted; a generic `monospace` is the port's editor font.
pub(in crate::workbench) fn font_family_candidates(list: &str) -> impl Iterator<Item = &str> {
    list.split(',').map(|name| name.trim().trim_matches(|quote| quote == '"' || quote == '\'').trim()).filter(|name| !name.is_empty()).map(|name| if name.eq_ignore_ascii_case("monospace") { EDITOR_FONT } else { name })
}

/// Each `font-family` list resolved (`editor.fontFamily`, `terminal.integrated.fontFamily`), to its family.
static RESOLVED: LazyLock<Mutex<HashMap<String, &'static str>>> = LazyLock::new(Default::default);

/// The first family of `list` the platform has, as the browser picks it, else the port's editor font. Each list
/// is resolved once; a family lives as long as the process, one per installed family at most.
pub(in crate::workbench) fn resolve_family(list: &str, window: &Window) -> &'static str {
    if let Some(family) = RESOLVED.lock().unwrap().get(list) {
        return family;
    }
    let text_system = window.text_system();
    let installed = |name: &str| {
        let font_id = text_system.resolve_font(&font(name.to_string()));
        text_system.get_font_for_id(font_id).is_some_and(|font| font.family == name)
    };
    let family = font_family_candidates(list).find(|name| *name == EDITOR_FONT || installed(name)).unwrap_or(EDITOR_FONT);
    let family = intern(family);
    RESOLVED.lock().unwrap().insert(list.to_string(), family);
    family
}

fn intern(family: &str) -> &'static str {
    static FAMILIES: LazyLock<Mutex<Vec<&'static str>>> = LazyLock::new(Default::default);
    let mut families = FAMILIES.lock().unwrap();
    if let Some(interned) = families.iter().find(|interned| **interned == family) {
        return interned;
    }
    let interned: &'static str = Box::leak(family.to_owned().into_boxed_str());
    families.push(interned);
    interned
}

#[cfg(test)]
mod tests;
