use settings::{RegisterSetting, Settings};

/// The settings for the SVG preview.
#[derive(Clone, Copy, Debug, Default, RegisterSetting)]
pub struct SvgPreviewSettings {
    /// Whether to open SVG files in the rendered preview instead of the text editor.
    pub open_svg_files_in_preview: bool,
}

impl Settings for SvgPreviewSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            open_svg_files_in_preview: content
                .svg_preview
                .as_ref()
                .and_then(|svg_preview| svg_preview.open_svg_files_in_preview)
                .unwrap_or(true),
        }
    }
}
