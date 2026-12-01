use home_ui::{Canvas, Color, Effects, Rect, Renderer, Theme, ThemePreset};
use wgpu::*;

#[test]
#[ignore = "requires a native GPU adapter"]
fn renders_glyphs_and_expires_phosphor_history() {
    let instance = Instance::new(InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&RequestAdapterOptions {
        power_preference: PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("GPU adapter");
    let adapter_info = adapter.get_info();
    println!(
        "CRT readback on {} ({:?})",
        adapter_info.name, adapter_info.backend
    );
    let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor::default()))
        .expect("GPU device");
    let format = TextureFormat::Rgba8UnormSrgb;
    let extent = Extent3d {
        width: 64,
        height: 32,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&TextureDescriptor {
        label: Some("terminal test framebuffer"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&TextureViewDescriptor::default());
    let row_bytes = extent.width * 4;
    let readback = device.create_buffer(&BufferDescriptor {
        label: Some("terminal pixel readback"),
        size: u64::from(row_bytes * extent.height),
        usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut renderer = Renderer::new(&device, format, extent.width, extent.height);
    let mut canvas = Canvas::new(extent.width, extent.height);
    let mut theme = Theme::preset(ThemePreset::Clean);
    theme.background = Color::rgb(0.0, 0.0, 0.0);
    let frame = |renderer: &mut Renderer, canvas: &Canvas, theme: &Theme, seconds: f32| {
        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        renderer.render(&device, &queue, &mut encoder, &view, canvas, theme, seconds);
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            TexelCopyBufferInfo {
                buffer: &readback,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row_bytes),
                    rows_per_image: None,
                },
            },
            extent,
        );
        queue.submit([encoder.finish()]);
        let (sender, receiver) = std::sync::mpsc::channel();
        readback.map_async(MapMode::Read, .., move |result| {
            sender.send(result).unwrap()
        });
        device.poll(PollType::wait_indefinitely()).unwrap();
        receiver.recv().unwrap().unwrap();
        let pixels = readback.get_mapped_range(..).unwrap().to_vec();
        readback.unmap();
        pixels
    };
    let pixel = |pixels: &[u8], x: usize, y: usize| pixels[y * row_bytes as usize + x * 4];
    let white = Color::rgb(1.0, 1.0, 1.0);
    canvas.text([2.0, 2.0], "A", 1.0, white);
    let clean = frame(&mut renderer, &canvas, &theme, 0.0);
    assert_eq!(pixel(&clean, 2, 2), 0);
    assert_eq!(pixel(&clean, 3, 2), 255);

    theme.effects = Effects {
        persistence: 1.0,
        ..Effects::clean()
    };
    canvas.fill(Rect::new(16.0, 8.0, 12.0, 12.0), white);
    let bright = frame(&mut renderer, &canvas, &theme, 1.0);
    canvas.reset(extent.width, extent.height);
    let trail = frame(&mut renderer, &canvas, &theme, 1.1);
    let dark = frame(&mut renderer, &canvas, &theme, 3.0);
    assert_eq!(pixel(&bright, 20, 10), 255);
    assert!((100..=240).contains(&pixel(&trail, 20, 10)));
    assert_eq!(pixel(&dark, 20, 10), 0);

    theme.effects = Effects::default();
    canvas.set_signal_loss(1.0);
    let static_frame = frame(&mut renderer, &canvas, &theme, 4.0);
    assert_ne!(dark, static_frame);
}
