use super::*;
use gpui::{ContentMask, SurfaceFrame, SurfaceId, point, size};

const TARGET_SIZE: u32 = 64;
const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];
const CLEAR: [u8; 4] = [0, 0, 0, 255];

fn rectangle(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
    Bounds {
        origin: point(ScaledPixels(x), ScaledPixels(y)),
        size: size(ScaledPixels(width), ScaledPixels(height)),
    }
}

fn frame(surface_id: SurfaceId, width: u32, height: u32, pixels: &[[u8; 4]]) -> SurfaceFrame {
    SurfaceFrame::new(surface_id, width, height, pixels.concat()).expect("a valid frame")
}

fn surface(frame: &SurfaceFrame, x: f32, y: f32) -> PaintSurface {
    PaintSurface {
        order: 0,
        frame: Some(frame.clone()),
        bounds: rectangle(x, y, frame.width() as f32, frame.height() as f32),
        content_mask: ContentMask {
            bounds: rectangle(0., 0., TARGET_SIZE as f32, TARGET_SIZE as f32),
        },
    }
}

struct TestRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    layouts: WgpuBindGroupLayouts,
    pipelines: WgpuPipelines,
    globals: wgpu::BindGroup,
    sampler: wgpu::Sampler,
    textures: SurfaceTextures,
}

impl TestRenderer {
    fn new(surface_format: wgpu::TextureFormat) -> Self {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: None,
        });
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
        let layouts = WgpuRenderer::create_bind_group_layouts(&device, false);
        let pipelines = WgpuRenderer::create_pipelines(
            &device,
            &layouts,
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::CompositeAlphaMode::Opaque,
            1,
            false,
            false,
        );
        let globals_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::bytes_of(&GlobalParams {
                viewport_size: [TARGET_SIZE as f32; 2],
                premultiplied_alpha: 0,
                pad: 0,
            }),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let gamma_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: std::mem::size_of::<GammaParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        });
        let globals = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &layouts.globals,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: globals_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: gamma_buffer.as_entire_binding(),
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            device,
            queue,
            layouts,
            pipelines,
            globals,
            sampler,
            textures: SurfaceTextures::new(surface_format, 32),
        }
    }

    /// Draws the surfaces on opaque black and returns a function that reads a pixel.
    fn draw(&mut self, surfaces: &[PaintSurface]) -> impl Fn(u32, u32) -> [u8; 4] + use<> {
        self.textures.update(&self.device, &self.queue, surfaces);
        let target = self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: TARGET_SIZE,
                height: TARGET_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let bytes_per_row = TARGET_SIZE * 4;
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(bytes_per_row * TARGET_SIZE),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let view = target.create_view(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            draw_surfaces(
                &self.device,
                &self.pipelines.surfaces,
                &self.layouts.surfaces,
                &self.globals,
                &self.sampler,
                &self.textures,
                surfaces,
                &mut pass,
            );
        }
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: None,
                },
            },
            target.size(),
        );
        self.queue.submit([encoder.finish()]);
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, |result| result.unwrap());
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        let pixels = readback.slice(..).get_mapped_range().to_vec();
        move |x, y| {
            let start = (y * bytes_per_row + x * 4) as usize;
            pixels[start..start + 4].try_into().unwrap()
        }
    }
}

#[test]
fn draws_frames_where_they_are_painted() {
    // Rgba8Unorm is the fallback of adapters without BGRA textures.
    for format in [
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureFormat::Rgba8Unorm,
    ] {
        let mut renderer = TestRenderer::new(format);
        let first = frame(SurfaceId::new(), 2, 2, &[RED, GREEN, BLUE, WHITE]);
        let second = frame(SurfaceId::new(), 1, 1, &[GREEN]);
        let pixel = renderer.draw(&[surface(&first, 10., 20.), surface(&second, 40., 5.)]);

        assert_eq!(pixel(10, 20), RED);
        assert_eq!(pixel(11, 20), GREEN);
        assert_eq!(pixel(10, 21), BLUE);
        assert_eq!(pixel(11, 21), WHITE);
        assert_eq!(pixel(40, 5), GREEN);
        for (x, y) in [(9, 20), (12, 20), (10, 19), (10, 22), (41, 5)] {
            assert_eq!(pixel(x, y), CLEAR, "at {x}, {y}");
        }
    }
}

#[test]
fn clips_and_blends_frames() {
    let mut renderer = TestRenderer::new(wgpu::TextureFormat::Bgra8Unorm);
    let below = frame(SurfaceId::new(), 4, 1, &[BLUE; 4]);
    let half_red = frame(SurfaceId::new(), 4, 1, &[[0, 0, 128, 128]; 4]);
    let mut above = surface(&half_red, 0., 0.);
    above.content_mask.bounds = rectangle(1., 0., 2., 1.);
    let pixel = renderer.draw(&[surface(&below, 0., 0.), above]);

    assert_eq!(pixel(0, 0), BLUE);
    assert_eq!(pixel(1, 0), [127, 0, 128, 255]);
    assert_eq!(pixel(2, 0), [127, 0, 128, 255]);
    assert_eq!(pixel(3, 0), BLUE);
}

#[test]
fn shows_the_latest_frame_and_drops_hidden_surfaces() {
    let mut renderer = TestRenderer::new(wgpu::TextureFormat::Bgra8Unorm);
    let surface_id = SurfaceId::new();
    let first = frame(surface_id, 1, 1, &[RED]);
    assert_eq!(renderer.draw(&[surface(&first, 0., 0.)])(0, 0), RED);
    let texture = renderer
        .textures
        .view(&surface(&first, 0., 0.))
        .cloned()
        .expect("a texture");

    let second = frame(surface_id, 1, 1, &[GREEN]);
    let second = surface(&second, 0., 0.);
    assert_eq!(
        renderer.draw(std::slice::from_ref(&second))(0, 0),
        GREEN,
        "a frame of the same size"
    );
    assert_eq!(renderer.textures.view(&second), Some(&texture));

    let resized = frame(surface_id, 2, 1, &[BLUE, WHITE]);
    let pixel = renderer.draw(&[surface(&resized, 0., 0.)]);
    assert_eq!((pixel(0, 0), pixel(1, 0)), (BLUE, WHITE));

    let other = frame(SurfaceId::new(), 1, 1, &[RED]);
    drop(renderer.draw(&[surface(&other, 0., 0.)]));
    assert!(renderer.textures.view(&surface(&resized, 0., 0.)).is_none());
    drop(renderer.draw(&[]));
    assert!(renderer.textures.view(&surface(&other, 0., 0.)).is_none());
}

#[test]
fn skips_frames_larger_than_a_texture_can_be() {
    let mut renderer = TestRenderer::new(wgpu::TextureFormat::Bgra8Unorm);
    let surface_id = SurfaceId::new();
    let small = frame(surface_id, 1, 1, &[RED]);
    drop(renderer.draw(&[surface(&small, 0., 0.)]));
    let large = frame(surface_id, 33, 1, &[GREEN; 33]);
    assert_eq!(renderer.draw(&[surface(&large, 0., 0.)])(0, 0), CLEAR);
}
