pub use settings::PdfRenderer;
use settings::{RegisterSetting, Settings};

/// The settings for the PDF viewer.
#[derive(Clone, Debug, Default, RegisterSetting)]
pub struct PdfViewerSettings {
    /// Which engine renders PDF pages.
    ///
    /// Default: "auto"
    pub renderer: PdfRenderer,
}

impl Settings for PdfViewerSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            renderer: content
                .pdf_viewer
                .as_ref()
                .and_then(|pdf_viewer| pdf_viewer.renderer)
                .unwrap_or_default(),
        }
    }
}
