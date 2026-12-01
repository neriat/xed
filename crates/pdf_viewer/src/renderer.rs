use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use futures::channel::oneshot;
use gpui::{Size, size};
use settings::PdfRenderer;

/// Largest bitmap edge we will rasterize, to bound memory use at extreme zoom levels.
const MAX_BITMAP_EDGE: f32 = 8192.;

/// A rasterized page, stored as opaque BGRA pixels (the layout GPUI's `RenderImage` expects).
pub struct RenderedPage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    Hayro,
    #[cfg(target_os = "macos")]
    CoreGraphics,
}

impl BackendKind {
    pub fn label(self) -> &'static str {
        match self {
            BackendKind::Hayro => "hayro",
            #[cfg(target_os = "macos")]
            BackendKind::CoreGraphics => "Apple",
        }
    }

    fn preferred(choice: PdfRenderer) -> Self {
        match choice {
            PdfRenderer::Hayro => BackendKind::Hayro,
            #[cfg(target_os = "macos")]
            PdfRenderer::Auto | PdfRenderer::Native => BackendKind::CoreGraphics,
            #[cfg(not(target_os = "macos"))]
            PdfRenderer::Auto | PdfRenderer::Native => BackendKind::Hayro,
        }
    }
}

/// A PDF engine. Instances never leave the worker thread that created them, which is what
/// lets hayro's non-`Send` caches be used.
trait PdfBackend {
    fn page_sizes(&self) -> Vec<Size<f32>>;
    fn render(&mut self, page: usize, scale: f32) -> Result<RenderedPage>;
}

pub struct DocumentInfo {
    pub backend: BackendKind,
    /// Page sizes in PDF points, with crop box and rotation applied.
    pub page_sizes: Vec<Size<f32>>,
}

struct RenderRequest {
    page: usize,
    scale: f32,
    respond: oneshot::Sender<Result<RenderedPage>>,
}

/// Owns a dedicated thread that holds one open document and renders pages on request.
/// Dropping the worker closes the channel, which ends the thread.
pub struct RenderWorker {
    requests: smol::channel::Sender<RenderRequest>,
}

impl RenderWorker {
    pub fn spawn(
        bytes: Arc<[u8]>,
        choice: PdfRenderer,
    ) -> Result<(Self, oneshot::Receiver<Result<DocumentInfo>>)> {
        let (request_tx, request_rx) = smol::channel::unbounded::<RenderRequest>();
        let (info_tx, info_rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("pdf-render".into())
            .spawn(move || {
                let mut backend = match open_backend(&bytes, BackendKind::preferred(choice)) {
                    Ok((kind, backend)) => {
                        let info = DocumentInfo {
                            backend: kind,
                            page_sizes: backend.page_sizes(),
                        };
                        if info_tx.send(Ok(info)).is_err() {
                            return;
                        }
                        backend
                    }
                    Err(error) => {
                        info_tx.send(Err(error)).ok();
                        return;
                    }
                };
                while let Ok(request) = request_rx.recv_blocking() {
                    // Skip pages the view stopped waiting for (scrolled past or zoom changed).
                    if request.respond.is_canceled() {
                        continue;
                    }
                    let result = backend.render(request.page, request.scale);
                    request.respond.send(result).ok();
                }
            })
            .context("spawning PDF render thread")?;
        Ok((
            Self {
                requests: request_tx,
            },
            info_rx,
        ))
    }

    pub fn render(
        &self,
        page: usize,
        scale: f32,
    ) -> impl std::future::Future<Output = Result<RenderedPage>> + use<> {
        let (respond, response) = oneshot::channel();
        let sent = self.requests.try_send(RenderRequest {
            page,
            scale,
            respond,
        });
        async move {
            sent.map_err(|_| anyhow!("PDF render thread has stopped"))?;
            response
                .await
                .map_err(|_| anyhow!("PDF render thread dropped the request"))?
        }
    }
}

fn open_backend(
    bytes: &Arc<[u8]>,
    preferred: BackendKind,
) -> Result<(BackendKind, Box<dyn PdfBackend>)> {
    match preferred {
        BackendKind::Hayro => Ok((BackendKind::Hayro, Box::new(HayroBackend::open(bytes)?))),
        #[cfg(target_os = "macos")]
        BackendKind::CoreGraphics => match core_graphics::CoreGraphicsBackend::open(bytes) {
            Ok(backend) => Ok((BackendKind::CoreGraphics, Box::new(backend))),
            Err(error) => {
                log::warn!("Apple PDF renderer failed ({error:#}), falling back to hayro");
                Ok((BackendKind::Hayro, Box::new(HayroBackend::open(bytes)?)))
            }
        },
    }
}

fn bitmap_dimensions(page_size: Size<f32>, scale: f32) -> (u32, u32) {
    let longest_edge = page_size.width.max(page_size.height) * scale;
    let scale = if longest_edge > MAX_BITMAP_EDGE {
        scale * MAX_BITMAP_EDGE / longest_edge
    } else {
        scale
    };
    (
        (page_size.width * scale).round().max(1.) as u32,
        (page_size.height * scale).round().max(1.) as u32,
    )
}

struct HayroBackend {
    pdf: hayro::hayro_syntax::Pdf,
    interpreter_settings: hayro::hayro_interpret::InterpreterSettings,
}

impl HayroBackend {
    fn open(bytes: &Arc<[u8]>) -> Result<Self> {
        let pdf = hayro::hayro_syntax::Pdf::new(bytes.to_vec())
            .map_err(|error| anyhow!("hayro could not read the PDF: {error:?}"))?;
        Ok(Self {
            pdf,
            interpreter_settings: Default::default(),
        })
    }
}

impl PdfBackend for HayroBackend {
    fn page_sizes(&self) -> Vec<Size<f32>> {
        self.pdf
            .pages()
            .iter()
            .map(|page| {
                let (width, height) = page.render_dimensions();
                size(width, height)
            })
            .collect()
    }

    fn render(&mut self, page_index: usize, scale: f32) -> Result<RenderedPage> {
        let pages = self.pdf.pages();
        let page = pages
            .get(page_index)
            .with_context(|| format!("page {page_index} out of range"))?;
        let (width, height) = page.render_dimensions();
        let (bitmap_width, _) = bitmap_dimensions(size(width, height), scale);
        let effective_scale = bitmap_width as f32 / width.max(1.);
        // A per-render cache keeps the backend free of self-references; hayro still
        // reuses glyphs within the page.
        let cache = hayro::RenderCache::new();
        let pixmap = hayro::render(
            page,
            &cache,
            &self.interpreter_settings,
            &hayro::RenderSettings::default(),
            &hayro::PixmapSettings {
                x_scale: effective_scale,
                y_scale: effective_scale,
                bg_color: hayro::vello_cpu::color::palette::css::WHITE,
            },
        );
        let mut bgra = pixmap.data_as_u8_slice().to_vec();
        // The white background makes every pixel opaque, so premultiplied equals straight alpha.
        for pixel in bgra.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        Ok(RenderedPage {
            width: u32::from(pixmap.width()),
            height: u32::from(pixmap.height()),
            bgra,
        })
    }
}

#[cfg(target_os = "macos")]
mod core_graphics {
    use std::{ffi::c_void, sync::Arc};

    use anyhow::{Context as _, Result};
    use gpui::{Size, size};
    use objc2_core_foundation::{CFData, CFRetained, CGFloat, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGColorSpace, CGContext, CGDataProvider,
        CGImageAlphaInfo, CGImageByteOrderInfo, CGPDFBox, CGPDFDocument, CGPDFPage,
    };

    use super::{PdfBackend, RenderedPage, bitmap_dimensions};

    pub struct CoreGraphicsBackend {
        document: CFRetained<CGPDFDocument>,
    }

    impl CoreGraphicsBackend {
        pub fn open(bytes: &Arc<[u8]>) -> Result<Self> {
            let data = CFData::from_bytes(bytes);
            let provider = CGDataProvider::with_cf_data(Some(&data))
                .context("CoreGraphics could not create a data provider")?;
            let document = CGPDFDocument::with_provider(Some(&provider))
                .context("CoreGraphics could not read the PDF")?;
            if CGPDFDocument::number_of_pages(Some(&document)) == 0 {
                anyhow::bail!("CoreGraphics found no pages in the PDF");
            }
            Ok(Self { document })
        }

        fn page(&self, page_index: usize) -> Result<CFRetained<CGPDFPage>> {
            // CoreGraphics page numbers are 1-based.
            CGPDFDocument::page(Some(&self.document), page_index + 1)
                .with_context(|| format!("page {page_index} out of range"))
        }
    }

    fn rotated_size(page: &CGPDFPage) -> Size<f32> {
        let crop_box = CGPDFPage::box_rect(Some(page), CGPDFBox::CropBox);
        let (width, height) = (crop_box.size.width as f32, crop_box.size.height as f32);
        if CGPDFPage::rotation_angle(Some(page)).rem_euclid(180) == 90 {
            size(height, width)
        } else {
            size(width, height)
        }
    }

    impl PdfBackend for CoreGraphicsBackend {
        fn page_sizes(&self) -> Vec<Size<f32>> {
            (0..CGPDFDocument::number_of_pages(Some(&self.document)))
                .map(|page_index| {
                    self.page(page_index)
                        .map(|page| rotated_size(&page))
                        .unwrap_or(size(612., 792.))
                })
                .collect()
        }

        fn render(&mut self, page_index: usize, scale: f32) -> Result<RenderedPage> {
            let page = self.page(page_index)?;
            let page_size = rotated_size(&page);
            let (width, height) = bitmap_dimensions(page_size, scale);
            let effective_scale = width as CGFloat / CGFloat::from(page_size.width.max(1.));
            let bytes_per_row = width as usize * 4;
            let mut bgra = vec![0u8; bytes_per_row * height as usize];

            let color_space =
                CGColorSpace::new_device_rgb().context("CoreGraphics color space unavailable")?;
            // Premultiplied-first alpha in 32-bit little-endian words is BGRA in memory.
            let bitmap_info =
                CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
            // SAFETY: `bgra` outlives `context` (dropped at the end of this block) and is
            // exactly `bytes_per_row * height` bytes long.
            let context = unsafe {
                CGBitmapContextCreate(
                    bgra.as_mut_ptr().cast::<c_void>(),
                    width as usize,
                    height as usize,
                    8,
                    bytes_per_row,
                    Some(&color_space),
                    bitmap_info,
                )
            }
            .context("CoreGraphics could not create a bitmap context")?;

            let bounds = CGRect::new(
                CGPoint::new(0., 0.),
                CGSize::new(width as CGFloat, height as CGFloat),
            );
            CGContext::set_rgb_fill_color(Some(&context), 1., 1., 1., 1.);
            CGContext::fill_rect(Some(&context), bounds);

            CGContext::scale_ctm(Some(&context), effective_scale, effective_scale);
            let page_rect = CGRect::new(
                CGPoint::new(0., 0.),
                CGSize::new(
                    CGFloat::from(page_size.width),
                    CGFloat::from(page_size.height),
                ),
            );
            let transform =
                CGPDFPage::drawing_transform(Some(&page), CGPDFBox::CropBox, page_rect, 0, true);
            CGContext::concat_ctm(Some(&context), transform);
            CGContext::draw_pdf_page(Some(&context), Some(&page));
            drop(context);

            Ok(RenderedPage {
                width,
                height,
                bgra,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal two-page PDF: page 1 is US Letter, page 2 is A4 landscape via /Rotate 90.
    fn sample_pdf() -> Arc<[u8]> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 5 0 R >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Rotate 90 /Contents 5 0 R >>",
            "<< /Length 29 >>\nstream\n0 0 1 rg 100 100 200 200 re f\nendstream",
        ];
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{}\nendobj\n", index + 1, object));
        }
        let xref_offset = pdf.len();
        pdf.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
        for offset in offsets {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        ));
        Arc::from(pdf.into_bytes())
    }

    fn check_backend(kind: BackendKind) {
        let (actual_kind, mut backend) = open_backend(&sample_pdf(), kind).expect("open");
        assert_eq!(actual_kind, kind);
        let sizes = backend.page_sizes();
        assert_eq!(sizes, vec![size(612., 792.), size(842., 595.)]);

        let page = backend.render(0, 0.5).expect("render");
        assert_eq!((page.width, page.height), (306, 396));
        assert_eq!(page.bgra.len(), 306 * 396 * 4);
        // Top-left corner is white background.
        assert_eq!(&page.bgra[0..4], &[255, 255, 255, 255]);
        // The filled square spans PDF points 100..300 from the bottom-left; at scale 0.5 its
        // centre is at (100, 396 - 100) in top-left pixel coordinates, and it is pure blue.
        let centre = ((396 - 100) * 306 + 100) * 4;
        assert_eq!(&page.bgra[centre..centre + 4], &[255, 0, 0, 255]);

        let rotated = backend.render(1, 1.).expect("render rotated");
        assert_eq!((rotated.width, rotated.height), (842, 595));
    }

    #[test]
    fn hayro_renders_sample() {
        check_backend(BackendKind::Hayro);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn core_graphics_renders_sample() {
        check_backend(BackendKind::CoreGraphics);
    }

    #[test]
    fn invalid_pdf_is_an_error() {
        let garbage: Arc<[u8]> = Arc::from(b"definitely not a pdf".as_slice());
        assert!(open_backend(&garbage, BackendKind::Hayro).is_err());
        #[cfg(target_os = "macos")]
        assert!(open_backend(&garbage, BackendKind::CoreGraphics).is_err());
    }

    #[test]
    fn bitmap_dimensions_are_capped() {
        let (width, height) = bitmap_dimensions(size(1000., 500.), 100.);
        assert_eq!((width, height), (8192, 4096));
    }
}
