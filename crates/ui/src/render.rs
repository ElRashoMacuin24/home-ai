use std::mem::size_of;

use bytemuck::{bytes_of, cast_slice, Pod, Zeroable};
use wgpu::*;

use crate::{canvas::Vertex, font, Canvas, Effects, Theme};

// sRGB storage retains dark detail at eight bits while the shaders work in linear light.
const SCENE_FORMAT: TextureFormat = TextureFormat::Rgba8UnormSrgb;
const HISTORY_FORMAT: TextureFormat = TextureFormat::Rgba16Float;
const ATTRIBUTES: [VertexAttribute; 3] =
    vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4];

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Viewport {
    extent: [f32; 2],
    scale: f32,
    padding: f32,
    offset: [f32; 2],
    padding2: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Screen {
    extent: [f32; 2],
    seconds: f32,
    decay: f32,
    background: [f32; 4],
    tint: [f32; 4],
    scanlines: f32,
    glow: f32,
    bloom: f32,
    curvature: f32,
    vignette: f32,
    flicker: f32,
    grain: f32,
    fringing: f32,
    roll: f32,
    signal_loss: f32,
    use_history: f32,
    padding: f32,
}

struct ScreenTargets {
    scene: TextureView,
    history: [TextureView; 2],
    bind_groups: [BindGroup; 2],
}

impl ScreenTargets {
    fn new(
        device: &Device,
        extent: Extent3d,
        layout: &BindGroupLayout,
        sampler: &Sampler,
        uniforms: &Buffer,
    ) -> Self {
        let usage = TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING;
        let scene = texture(device, "terminal scene", extent, SCENE_FORMAT, usage)
            .create_view(&TextureViewDescriptor::default());
        let history = std::array::from_fn(|_| {
            texture(
                device,
                "phosphor persistence",
                extent,
                HISTORY_FORMAT,
                usage,
            )
            .create_view(&TextureViewDescriptor::default())
        });
        let bind_groups = std::array::from_fn(|index| {
            device.create_bind_group(&BindGroupDescriptor {
                label: Some("CRT inputs"),
                layout,
                entries: &[
                    entry(0, BindingResource::TextureView(&scene)),
                    entry(1, BindingResource::TextureView(&history[index])),
                    entry(2, BindingResource::Sampler(sampler)),
                    entry(3, uniforms.as_entire_binding()),
                ],
            })
        });
        Self {
            scene,
            history,
            bind_groups,
        }
    }
}

/// Native batched terminal renderer with optional temporal persistence and CRT optics.
pub struct Renderer {
    extent: Extent3d,
    atlas: Texture,
    atlas_needs_upload: bool,
    viewport: Buffer,
    geometry_bind_group: BindGroup,
    geometry_screen: RenderPipeline,
    geometry_scene: RenderPipeline,
    vertex_capacity: usize,
    vertices: Buffer,
    screen: Buffer,
    screen_layout: BindGroupLayout,
    screen_sampler: Sampler,
    persistence: RenderPipeline,
    composite: RenderPipeline,
    targets: Option<ScreenTargets>,
    history_index: usize,
    last_time: Option<f32>,
}

impl Renderer {
    pub fn new(device: &Device, format: TextureFormat, width: u32, height: u32) -> Self {
        let viewport = buffer(
            device,
            "terminal viewport",
            size_of::<Viewport>(),
            BufferUsages::UNIFORM,
        );
        let atlas = texture(
            device,
            "terminal glyph atlas",
            extent(font::ATLAS_WIDTH as u32, font::ATLAS_HEIGHT as u32),
            TextureFormat::R8Unorm,
            TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
        );
        let atlas_view = atlas.create_view(&TextureViewDescriptor::default());
        let atlas_sampler = device.create_sampler(&SamplerDescriptor {
            label: Some("terminal pixel sampler"),
            ..Default::default()
        });
        let geometry_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("terminal geometry inputs"),
            entries: &[
                uniform(0, ShaderStages::VERTEX),
                sampled_texture(1),
                sampler(2, SamplerBindingType::NonFiltering),
            ],
        });
        let geometry_bind_group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("terminal geometry bindings"),
            layout: &geometry_layout,
            entries: &[
                entry(0, viewport.as_entire_binding()),
                entry(1, BindingResource::TextureView(&atlas_view)),
                entry(2, BindingResource::Sampler(&atlas_sampler)),
            ],
        });
        let geometry_pipeline_layout = pipeline_layout(device, &geometry_layout);
        let geometry_shader = shader(device, "terminal geometry", include_str!("terminal.wgsl"));
        let geometry_pipeline = |format| {
            pipeline(
                device,
                &geometry_pipeline_layout,
                &geometry_shader,
                "terminal_vertex",
                "terminal_fragment",
                format,
                &[Some(VertexBufferLayout {
                    array_stride: size_of::<Vertex>() as u64,
                    step_mode: VertexStepMode::Vertex,
                    attributes: &ATTRIBUTES,
                })],
                Some(BlendState::ALPHA_BLENDING),
            )
        };
        let geometry_screen = geometry_pipeline(format);
        let geometry_scene = if format == SCENE_FORMAT {
            geometry_screen.clone()
        } else {
            geometry_pipeline(SCENE_FORMAT)
        };

        let screen = buffer(
            device,
            "CRT controls",
            size_of::<Screen>(),
            BufferUsages::UNIFORM,
        );
        let screen_sampler = device.create_sampler(&SamplerDescriptor {
            label: Some("CRT linear sampler"),
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            ..Default::default()
        });
        let screen_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("CRT input layout"),
            entries: &[
                sampled_texture(0),
                sampled_texture(1),
                sampler(2, SamplerBindingType::Filtering),
                uniform(3, ShaderStages::FRAGMENT),
            ],
        });
        let screen_pipeline_layout = pipeline_layout(device, &screen_layout);
        let screen_shader = shader(device, "CRT phosphor and optics", include_str!("crt.wgsl"));
        let persistence = pipeline(
            device,
            &screen_pipeline_layout,
            &screen_shader,
            "fullscreen_vertex",
            "phosphor_history",
            HISTORY_FORMAT,
            &[],
            None,
        );
        let composite = pipeline(
            device,
            &screen_pipeline_layout,
            &screen_shader,
            "fullscreen_vertex",
            "crt_composite",
            format,
            &[],
            None,
        );
        let vertex_capacity = 8192 * size_of::<Vertex>();

        Self {
            extent: extent(width, height),
            atlas,
            atlas_needs_upload: true,
            viewport,
            geometry_bind_group,
            geometry_screen,
            geometry_scene,
            vertex_capacity,
            vertices: buffer(
                device,
                "terminal vertices",
                vertex_capacity,
                BufferUsages::VERTEX,
            ),
            screen,
            screen_layout,
            screen_sampler,
            persistence,
            composite,
            targets: None,
            history_index: 0,
            last_time: None,
        }
    }

    pub fn resize(&mut self, _device: &Device, width: u32, height: u32) {
        let extent = extent(width, height);
        if self.extent != extent {
            self.extent = extent;
            self.targets = None;
            self.last_time = None;
        }
    }

    /// Encode one frame. Submit this encoder before calling again on the same renderer.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        device: &Device,
        queue: &Queue,
        encoder: &mut CommandEncoder,
        output: &TextureView,
        canvas: &Canvas,
        theme: &Theme,
        seconds: f32,
    ) {
        if self.atlas_needs_upload {
            queue.write_texture(
                self.atlas.as_image_copy(),
                &font::atlas(),
                TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(font::ATLAS_WIDTH as u32),
                    rows_per_image: None,
                },
                extent(font::ATLAS_WIDTH as u32, font::ATLAS_HEIGHT as u32),
            );
            self.atlas_needs_upload = false;
        }
        let frame_extent = [self.extent.width as f32, self.extent.height as f32];
        let logical_extent = canvas.extent.map(|value| value as f32);
        let scale = (frame_extent[0] / logical_extent[0]).min(frame_extent[1] / logical_extent[1]);
        let offset =
            std::array::from_fn(|axis| (frame_extent[axis] - logical_extent[axis] * scale) * 0.5);
        queue.write_buffer(
            &self.viewport,
            0,
            bytes_of(&Viewport {
                extent: frame_extent,
                scale,
                offset,
                ..Viewport::zeroed()
            }),
        );

        let vertices = cast_slice(&canvas.vertices);
        if !vertices.is_empty() {
            if vertices.len() > self.vertex_capacity {
                self.vertex_capacity = vertices.len().next_power_of_two();
                self.vertices = buffer(
                    device,
                    "terminal vertices",
                    self.vertex_capacity,
                    BufferUsages::VERTEX,
                );
            }
            queue.write_buffer(&self.vertices, 0, vertices);
        }

        let effects = theme.effects;
        let optical_pass = effects != Effects::clean() || canvas.signal_loss > 0.0;
        if optical_pass && self.targets.is_none() {
            self.targets = Some(ScreenTargets::new(
                device,
                self.extent,
                &self.screen_layout,
                &self.screen_sampler,
                &self.screen,
            ));
        }
        let targets = self.targets.as_ref().filter(|_| optical_pass);
        let (view, pipeline) = targets.map_or((output, &self.geometry_screen), |targets| {
            (&targets.scene, &self.geometry_scene)
        });
        {
            let attachments = [Some(attachment(view, theme.background.clear()))];
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("terminal geometry"),
                color_attachments: &attachments,
                ..Default::default()
            });
            if !vertices.is_empty() {
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &self.geometry_bind_group, &[]);
                pass.set_vertex_buffer(0, self.vertices.slice(..vertices.len() as u64));
                pass.draw(0..canvas.vertex_count() as u32, 0..1);
            }
        }

        let Some(targets) = targets else {
            self.last_time = None;
            return;
        };
        let seconds = if seconds.is_finite() { seconds } else { 0.0 };
        let use_history = effects.persistence > 0.0;
        let decay = self
            .last_time
            .filter(|&last| seconds >= last && use_history)
            .map_or(0.0, |last| {
                let elapsed = (seconds - last).max(1.0 / 300.0);
                (-elapsed / (0.018 + 0.16 * effects.persistence)).exp()
            });
        self.last_time = use_history.then_some(seconds);
        let screen = Screen {
            extent: frame_extent,
            seconds,
            decay,
            background: theme.background.0,
            tint: theme.phosphor.0,
            scanlines: effects.scanlines,
            glow: effects.glow,
            bloom: effects.bloom,
            curvature: effects.curvature,
            vignette: effects.vignette,
            flicker: effects.flicker,
            grain: effects.grain,
            fringing: effects.fringing,
            roll: effects.roll,
            signal_loss: canvas.signal_loss,
            use_history: f32::from(use_history),
            padding: 0.0,
        };
        queue.write_buffer(&self.screen, 0, bytes_of(&screen));

        if use_history {
            let next = 1 - self.history_index;
            fullscreen(
                encoder,
                "phosphor persistence",
                &targets.history[next],
                &self.persistence,
                &targets.bind_groups[self.history_index],
            );
            self.history_index = next;
        }
        fullscreen(
            encoder,
            "CRT composite",
            output,
            &self.composite,
            &targets.bind_groups[self.history_index],
        );
    }
}

fn fullscreen(
    encoder: &mut CommandEncoder,
    label: &str,
    target: &TextureView,
    pipeline: &RenderPipeline,
    bind_group: &BindGroup,
) {
    let attachments = [Some(attachment(target, wgpu::Color::BLACK))];
    let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
        label: Some(label),
        color_attachments: &attachments,
        ..Default::default()
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind_group, &[]);
    pass.draw(0..3, 0..1);
}

fn attachment(view: &TextureView, color: wgpu::Color) -> RenderPassColorAttachment<'_> {
    RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: Operations {
            load: LoadOp::Clear(color),
            store: StoreOp::Store,
        },
    }
}

fn extent(width: u32, height: u32) -> Extent3d {
    Extent3d {
        width: width.max(1),
        height: height.max(1),
        depth_or_array_layers: 1,
    }
}

fn texture(
    device: &Device,
    label: &str,
    size: Extent3d,
    format: TextureFormat,
    usage: TextureUsages,
) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    })
}

fn buffer(device: &Device, label: &str, size: usize, usage: BufferUsages) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some(label),
        size: size as u64,
        usage: usage | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn uniform(binding: u32, visibility: ShaderStages) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility,
        ty: BindingType::Buffer {
            ty: BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn sampled_texture(binding: u32) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::FRAGMENT,
        ty: BindingType::Texture {
            sample_type: TextureSampleType::Float { filterable: true },
            view_dimension: TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn sampler(binding: u32, kind: SamplerBindingType) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::FRAGMENT,
        ty: BindingType::Sampler(kind),
        count: None,
    }
}

fn entry(binding: u32, resource: BindingResource<'_>) -> BindGroupEntry<'_> {
    BindGroupEntry { binding, resource }
}

fn pipeline_layout(device: &Device, layout: &BindGroupLayout) -> PipelineLayout {
    device.create_pipeline_layout(&PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    })
}

fn shader(device: &Device, label: &str, source: &'static str) -> ShaderModule {
    device.create_shader_module(ShaderModuleDescriptor {
        label: Some(label),
        source: ShaderSource::Wgsl(source.into()),
    })
}

#[allow(clippy::too_many_arguments)]
fn pipeline(
    device: &Device,
    layout: &PipelineLayout,
    shader: &ShaderModule,
    vertex_entry: &str,
    fragment_entry: &str,
    format: TextureFormat,
    buffers: &[Option<VertexBufferLayout<'_>>],
    blend: Option<BlendState>,
) -> RenderPipeline {
    device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some(fragment_entry),
        layout: Some(layout),
        vertex: VertexState {
            module: shader,
            entry_point: Some(vertex_entry),
            compilation_options: Default::default(),
            buffers,
        },
        fragment: Some(FragmentState {
            module: shader,
            entry_point: Some(fragment_entry),
            compilation_options: Default::default(),
            targets: &[Some(ColorTargetState {
                format,
                blend,
                write_mask: ColorWrites::ALL,
            })],
        }),
        primitive: PrimitiveState::default(),
        depth_stencil: None,
        multisample: MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}
