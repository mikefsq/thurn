//! The visual editor supplies the image decoder for the shared document.
pub use thurn_mail::rich_doc::*;
pub type Doc = Document<RenderedPicture>;
pub type Picture = Embedded<RenderedPicture>;

pub struct RenderedPicture(pub peniko::ImageData);

impl Decode for RenderedPicture {
    fn decode(bytes: &[u8]) -> Option<Self> {
        let rgba = image::load_from_memory(bytes).ok()?.into_rgba8();
        let (width, height) = rgba.dimensions();
        let image = peniko::ImageData {
            data: peniko::Blob::new(std::sync::Arc::new(rgba.into_raw())),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: peniko::ImageAlphaType::Alpha,
            width, height,
        };
        Some(Self(image))
    }
}
