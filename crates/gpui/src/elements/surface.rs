use crate::{
    App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    ObjectFit, Pixels, Style, StyleRefinement, Styled, Window,
};
use anyhow::{Result, ensure};
#[cfg(target_os = "macos")]
use core_video::pixel_buffer::CVPixelBuffer;
use refineable::Refineable;
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

/// Identifies what a surface shows, such as one browser tab, across its frames. Renderers keep
/// one texture for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceId(u64);

impl SurfaceId {
    /// Creates an ID that no other surface has.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self(NEXT_ID.fetch_add(1, Relaxed))
    }
}

/// Identifies the pixels of one [`SurfaceFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceFrameId(u64);

/// One frame of a surface whose pixels are in memory: rows from the top, without padding, in
/// BGRA with premultiplied alpha. Clones share the pixels.
///
/// Drawn by the Linux and web renderers. The Windows renderer doesn't draw surfaces yet, and
/// macOS uses `CVPixelBuffer`s instead.
#[derive(Clone)]
pub struct SurfaceFrame {
    id: SurfaceFrameId,
    surface_id: SurfaceId,
    width: u32,
    height: u32,
    bytes: Arc<Vec<u8>>,
}

impl SurfaceFrame {
    /// The size of a pixel in [`Self::bytes`].
    pub const BYTES_PER_PIXEL: u32 = 4;

    /// Creates the next frame of a surface. Fails if it is empty or `bytes` doesn't have the
    /// length its size, in device pixels, calls for.
    pub fn new(surface_id: SurfaceId, width: u32, height: u32, bytes: Vec<u8>) -> Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);

        ensure!(width > 0 && height > 0, "a surface frame can't be empty");
        let expected = u128::from(width) * u128::from(height) * u128::from(Self::BYTES_PER_PIXEL);
        ensure!(
            bytes.len() as u128 == expected,
            "a {width}x{height} surface frame needs {expected} bytes, not {}",
            bytes.len()
        );
        Ok(Self {
            id: SurfaceFrameId(NEXT_ID.fetch_add(1, Relaxed)),
            surface_id,
            width,
            height,
            bytes: Arc::new(bytes),
        })
    }

    /// The ID of these pixels. Clones have the same one.
    pub fn id(&self) -> SurfaceFrameId {
        self.id
    }

    /// The surface this is a frame of.
    pub fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    /// The width in device pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// The height in device pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The pixels.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl PartialEq for SurfaceFrame {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for SurfaceFrame {}

impl fmt::Debug for SurfaceFrame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SurfaceFrame")
            .field("id", &self.id)
            .field("surface_id", &self.surface_id)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// A source of a surface's content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceSource {
    /// A macOS image buffer from CoreVideo
    #[cfg(target_os = "macos")]
    Surface(CVPixelBuffer),
    /// A frame whose pixels are in memory
    #[cfg(not(target_os = "macos"))]
    Frame(SurfaceFrame),
}

#[cfg(not(target_os = "macos"))]
impl From<SurfaceFrame> for SurfaceSource {
    fn from(value: SurfaceFrame) -> Self {
        SurfaceSource::Frame(value)
    }
}

#[cfg(target_os = "macos")]
impl From<CVPixelBuffer> for SurfaceSource {
    fn from(value: CVPixelBuffer) -> Self {
        SurfaceSource::Surface(value)
    }
}

/// A surface element.
pub struct Surface {
    source: SurfaceSource,
    object_fit: ObjectFit,
    style: StyleRefinement,
}

/// Create a new surface element.
pub fn surface(source: impl Into<SurfaceSource>) -> Surface {
    Surface {
        source: source.into(),
        object_fit: ObjectFit::Contain,
        style: Default::default(),
    }
}

impl Surface {
    /// Set the object fit for the image.
    pub fn object_fit(mut self, object_fit: ObjectFit) -> Self {
        self.object_fit = object_fit;
        self
    }
}

impl Element for Surface {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        match &self.source {
            #[cfg(target_os = "macos")]
            SurfaceSource::Surface(surface) => {
                let size = crate::size(surface.get_width().into(), surface.get_height().into());
                let new_bounds = self.object_fit.get_bounds(bounds, size);
                // TODO: Add support for corner_radii
                window.paint_surface(new_bounds, surface.clone());
            }
            #[cfg(not(target_os = "macos"))]
            SurfaceSource::Frame(frame) => {
                let size = crate::size(
                    crate::DevicePixels(frame.width() as i32),
                    crate::DevicePixels(frame.height() as i32),
                );
                let new_bounds = self.object_fit.get_bounds(bounds, size);
                window.paint_surface_frame(new_bounds, frame.clone());
            }
        }
    }
}

impl IntoElement for Surface {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Styled for Surface {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_surface_frame_checks_its_size() {
        let surface_id = SurfaceId::new();
        assert!(SurfaceFrame::new(surface_id, 2, 3, vec![0; 24]).is_ok());
        assert!(SurfaceFrame::new(surface_id, 2, 3, vec![0; 23]).is_err());
        assert!(SurfaceFrame::new(surface_id, 2, 3, vec![0; 25]).is_err());
        assert!(SurfaceFrame::new(surface_id, 0, 3, Vec::new()).is_err());
        assert!(SurfaceFrame::new(surface_id, u32::MAX, u32::MAX, Vec::new()).is_err());
    }

    #[test]
    fn test_surface_frame_ids() {
        let surface_id = SurfaceId::new();
        assert_ne!(surface_id, SurfaceId::new());

        let first = SurfaceFrame::new(surface_id, 1, 1, vec![0; 4]).unwrap();
        let second = SurfaceFrame::new(surface_id, 1, 1, vec![0; 4]).unwrap();
        assert_eq!(first, first.clone());
        assert_ne!(first, second);
        assert_eq!(first.surface_id(), second.surface_id());
    }
}
