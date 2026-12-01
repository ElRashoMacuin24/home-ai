use std::{
    fs::File,
    io::BufWriter,
    path::Path,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use home_ui::{Canvas, Renderer, Theme};
use winit::{dpi::PhysicalSize, window::Window};

use crate::metrics::Samples;

pub(crate) struct Gpu {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    timer: Option<GpuTimer>,
}

impl Gpu {
    pub(crate) fn open(
        window: Arc<Window>,
        uncapped: bool,
        measure: bool,
    ) -> Result<(Self, Display)> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .context("no GPU can present to the voice display")?;
        let timing_features =
            wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        let required_features = if measure && adapter.features().contains(timing_features) {
            timing_features
        } else {
            wgpu::Features::empty()
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("Home Signal"),
            required_features,
            ..Default::default()
        }))
        .context("could not open the display GPU")?;
        let timer = required_features
            .contains(timing_features)
            .then(|| GpuTimer::new(&device, &queue));
        let gpu = Self {
            instance,
            adapter,
            device,
            queue,
            timer,
        };
        let display = Display::new(&gpu, surface, window, uncapped)?;
        Ok((gpu, display))
    }

    pub(crate) fn add_display(&self, window: Arc<Window>, uncapped: bool) -> Result<Display> {
        Display::new(
            self,
            self.instance.create_surface(window.clone())?,
            window,
            uncapped,
        )
    }

    pub(crate) fn info(&self) -> wgpu::AdapterInfo {
        self.adapter.get_info()
    }

    pub(crate) fn collect(&mut self, samples: &mut Samples, wait: bool) {
        if let Some(timer) = &mut self.timer {
            let poll = if wait {
                wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(Duration::from_secs(5)),
                }
            } else {
                wgpu::PollType::Poll
            };
            let _ = self.device.poll(poll);
            timer.collect(samples);
        }
    }

    pub(crate) fn capture(
        &self,
        display: &Display,
        canvas: &Canvas,
        theme: &Theme,
        seconds: f32,
        path: &Path,
    ) -> Result<()> {
        let [width, height] = display.extent();
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("screenshot"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut renderer = Renderer::new(&self.device, format, width, height);
        let pitch = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = readback_buffer(
            &self.device,
            "screenshot readback",
            u64::from(pitch) * u64::from(height),
        );
        let mut encoder = self.device.create_command_encoder(&Default::default());
        renderer.render(
            &self.device,
            &self.queue,
            &mut encoder,
            &texture.create_view(&Default::default()),
            canvas,
            theme,
            seconds,
        );
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(height),
                },
            },
            texture.size(),
        );
        let submission = self.queue.submit([encoder.finish()]);
        let ready = map_read(&readback);
        self.device.poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(Duration::from_secs(5)),
        })?;
        ready
            .try_recv()
            .context("screenshot readback did not complete")??;
        let mapped = readback.slice(..).get_mapped_range()?;
        let pixels: Vec<u8> = mapped
            .chunks_exact(pitch as usize)
            .flat_map(|row| row[..width as usize * 4].iter().copied())
            .collect();
        drop(mapped);
        readback.unmap();
        let file =
            File::create(path).with_context(|| format!("create screenshot {}", path.display()))?;
        let mut png = png::Encoder::new(BufWriter::new(file), width, height);
        png.set_color(png::ColorType::Rgba);
        png.set_depth(png::BitDepth::Eight);
        png.write_header()?.write_image_data(&pixels)?;
        Ok(())
    }
}

pub(crate) struct Display {
    pub(crate) window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
    drawable: bool,
}

impl Display {
    fn new(
        gpu: &Gpu,
        surface: wgpu::Surface<'static>,
        window: Arc<Window>,
        uncapped: bool,
    ) -> Result<Self> {
        let size = window.inner_size();
        let caps = surface.get_capabilities(&gpu.adapter);
        let mut config = surface
            .get_default_config(&gpu.adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| anyhow!("selected GPU cannot present to this display"))?;
        config.format = caps
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .unwrap_or(config.format);
        config.present_mode = if uncapped {
            wgpu::PresentMode::AutoNoVsync
        } else {
            wgpu::PresentMode::Fifo
        };
        config.desired_maximum_frame_latency = 1;
        surface.configure(&gpu.device, &config);
        let renderer = Renderer::new(&gpu.device, config.format, config.width, config.height);
        Ok(Self {
            window,
            surface,
            config,
            renderer,
            drawable: size.width > 0 && size.height > 0,
        })
    }

    pub(crate) fn resize(&mut self, gpu: &Gpu, size: PhysicalSize<u32>) {
        self.drawable = size.width > 0 && size.height > 0;
        if self.drawable && self.extent() != [size.width, size.height] {
            self.config.width = size.width;
            self.config.height = size.height;
            self.surface.configure(&gpu.device, &self.config);
            self.renderer.resize(&gpu.device, size.width, size.height);
        }
    }

    pub(crate) fn extent(&self) -> [u32; 2] {
        [self.config.width, self.config.height]
    }

    pub(crate) fn present_mode(&self) -> wgpu::PresentMode {
        self.config.present_mode
    }

    pub(crate) fn acquire(&mut self, gpu: &Gpu) -> Result<Option<wgpu::SurfaceTexture>> {
        if !self.drawable {
            return Ok(None);
        }
        use wgpu::CurrentSurfaceTexture::*;
        match self.surface.get_current_texture() {
            Success(texture) | Suboptimal(texture) => Ok(Some(texture)),
            Timeout | Occluded => Ok(None),
            Outdated => {
                self.surface.configure(&gpu.device, &self.config);
                Ok(None)
            }
            Lost => {
                self.surface = gpu.instance.create_surface(self.window.clone())?;
                self.surface.configure(&gpu.device, &self.config);
                Ok(None)
            }
            Validation => bail!("GPU surface validation failed"),
        }
    }

    pub(crate) fn present(
        &mut self,
        gpu: &mut Gpu,
        output: wgpu::SurfaceTexture,
        canvas: &Canvas,
        theme: &Theme,
        seconds: f32,
        measure: bool,
    ) -> Instant {
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        let timer = if measure { gpu.timer.as_mut() } else { None };
        let slot = timer.as_ref().and_then(|timer| timer.begin(&mut encoder));
        self.renderer.render(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            &output.texture.create_view(&Default::default()),
            canvas,
            theme,
            seconds,
        );
        if let (Some(timer), Some(slot)) = (timer.as_ref(), slot) {
            timer.end(&mut encoder, slot);
        }
        gpu.queue.submit([encoder.finish()]);
        // This marks submission to the window system, before compositing and scanout.
        self.window.pre_present_notify();
        let submitted = Instant::now();
        gpu.queue.present(output);
        if let (Some(timer), Some(slot)) = (timer, slot) {
            timer.slots[slot].pending = Some(map_read(&timer.slots[slot].buffer));
        }
        submitted
    }
}

struct Readback {
    buffer: wgpu::Buffer,
    pending: Option<mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>>,
}

struct GpuTimer {
    query: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    slots: [Readback; 8],
    nanos_per_tick: f64,
}

impl GpuTimer {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        Self {
            query: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("frame timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            }),
            resolve: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("frame timestamp resolve"),
                size: 16,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }),
            slots: std::array::from_fn(|_| Readback {
                buffer: readback_buffer(device, "frame timestamp readback", 16),
                pending: None,
            }),
            nanos_per_tick: f64::from(queue.get_timestamp_period()),
        }
    }

    fn begin(&self, encoder: &mut wgpu::CommandEncoder) -> Option<usize> {
        let index = self.slots.iter().position(|slot| slot.pending.is_none())?;
        encoder.write_timestamp(&self.query, 0);
        Some(index)
    }

    fn end(&self, encoder: &mut wgpu::CommandEncoder, index: usize) {
        encoder.write_timestamp(&self.query, 1);
        encoder.resolve_query_set(&self.query, 0..2, &self.resolve, 0);
        encoder.copy_buffer_to_buffer(&self.resolve, 0, &self.slots[index].buffer, 0, Some(16));
    }

    fn collect(&mut self, samples: &mut Samples) {
        for slot in &mut self.slots {
            let Some(pending) = &slot.pending else {
                continue;
            };
            match pending.try_recv() {
                Ok(Ok(())) => {
                    if let Ok(bytes) = slot.buffer.slice(..).get_mapped_range() {
                        let start =
                            u64::from_le_bytes(bytes[0..8].try_into().expect("timestamp width"));
                        let end =
                            u64::from_le_bytes(bytes[8..16].try_into().expect("timestamp width"));
                        samples.push(
                            end.saturating_sub(start) as f64 * self.nanos_per_tick / 1_000_000.0,
                        );
                    }
                    slot.buffer.unmap();
                    slot.pending = None;
                }
                Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => slot.pending = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }
}

fn readback_buffer(device: &wgpu::Device, label: &str, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn map_read(buffer: &wgpu::Buffer) -> mpsc::Receiver<Result<(), wgpu::BufferAsyncError>> {
    let (send, receive) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |status| {
            let _ = send.send(status);
        });
    receive
}
