use crate::wgpu_atlas::swizzle_upload_data;
use collections::HashMap;
use gpui::{PaintSurface, SurfaceFrame, SurfaceFrameId, SurfaceId};
use std::borrow::Cow;

struct SurfaceTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    uploaded_frame: SurfaceFrameId,
}

/// The textures of the surfaces in the current scene. A surface keeps its texture between
/// frames, so redrawing the window for another reason doesn't upload its pixels again.
pub(crate) struct SurfaceTextures {
    format: wgpu::TextureFormat,
    max_texture_size: u32,
    textures: HashMap<SurfaceId, SurfaceTexture>,
}

impl SurfaceTextures {
    pub(crate) fn new(format: wgpu::TextureFormat, max_texture_size: u32) -> Self {
        Self {
            format,
            max_texture_size,
            textures: HashMap::default(),
        }
    }

    /// Uploads the frames that changed and drops the textures of surfaces that aren't drawn
    /// anymore, such as those of a hidden tab.
    pub(crate) fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surfaces: &[PaintSurface],
    ) {
        if surfaces.is_empty() {
            self.textures.clear();
            return;
        }
        self.textures.retain(|surface_id, _| {
            surfaces
                .iter()
                .filter_map(surface_frame)
                .any(|frame| frame.surface_id() == *surface_id)
        });
        for frame in surfaces.iter().filter_map(surface_frame) {
            self.upload(device, queue, frame);
        }
    }

    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, frame: &SurfaceFrame) {
        let size = wgpu::Extent3d {
            width: frame.width(),
            height: frame.height(),
            depth_or_array_layers: 1,
        };
        if size.width.max(size.height) > self.max_texture_size {
            log::error!(
                "skipping a {}x{} surface: the largest texture is {} pixels wide",
                size.width,
                size.height,
                self.max_texture_size
            );
            self.textures.remove(&frame.surface_id());
            return;
        }

        let current = self
            .textures
            .get_mut(&frame.surface_id())
            .filter(|surface| surface.texture.size() == size);
        let texture = match current {
            Some(surface) if surface.uploaded_frame == frame.id() => return,
            Some(surface) => {
                surface.uploaded_frame = frame.id();
                surface.texture.clone()
            }
            None => {
                let texture = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("surface_texture"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                self.textures.insert(
                    frame.surface_id(),
                    SurfaceTexture {
                        view: texture.create_view(&wgpu::TextureViewDescriptor::default()),
                        texture: texture.clone(),
                        uploaded_frame: frame.id(),
                    },
                );
                texture
            }
        };

        let bytes = if self.format == wgpu::TextureFormat::Bgra8Unorm {
            Cow::Borrowed(frame.bytes())
        } else {
            Cow::Owned(swizzle_upload_data(frame.bytes(), self.format))
        };
        queue.write_texture(
            texture.as_image_copy(),
            &bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size.width * SurfaceFrame::BYTES_PER_PIXEL),
                rows_per_image: None,
            },
            size,
        );
    }

    pub(crate) fn view(&self, surface: &PaintSurface) -> Option<&wgpu::TextureView> {
        let frame = surface_frame(surface)?;
        Some(&self.textures.get(&frame.surface_id())?.view)
    }
}

#[cfg(not(target_os = "macos"))]
fn surface_frame(surface: &PaintSurface) -> Option<&SurfaceFrame> {
    surface.frame.as_ref()
}

/// Surfaces hold CoreVideo buffers on macOS, where this renderer is only compiled, not used.
#[cfg(target_os = "macos")]
fn surface_frame(_: &PaintSurface) -> Option<&SurfaceFrame> {
    None
}
