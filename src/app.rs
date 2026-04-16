use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsFd;
use std::process::Command;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use image::{ImageBuffer, Rgba};
use memmap2::MmapMut;
use tempfile::tempfile;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_output::WlOutput,
    wl_pointer::{self, WlPointer},
    wl_registry,
    wl_seat::{self, WlSeat},
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::scene::{PointerState, SceneRuntime};
use crate::tray::{TrayCommand, TrayInitialState, TrayRuntime};

pub struct App {
    scene: SceneRuntime,
    qh: Option<QueueHandle<Self>>,
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    outputs: HashMap<u32, WlOutput>,
    wallpapers: HashMap<u32, WallpaperSurface>,
    seat: Option<WlSeat>,
    pointer: Option<WlPointer>,
    pointer_state: PointerTracker,
    pause_state: PauseState,
    tray_rx: Receiver<TrayCommand>,
    manual_paused: bool,
    should_exit: bool,
    start: Instant,
}

impl App {
    pub fn new(scene: SceneRuntime) -> Result<Self> {
        let tray = TrayRuntime::spawn(TrayInitialState {
            paused: false,
            muted: scene.muted(),
            interactive: scene.interactive(),
            pause_when_fullscreen: scene.pause_when_fullscreen(),
            current_preset: scene.current_preset(),
            idle_preset: scene.idle_preset(),
        })?;

        Ok(Self {
            pause_state: PauseState::new(scene.pause_when_fullscreen()),
            scene,
            qh: None,
            compositor: None,
            shm: None,
            layer_shell: None,
            outputs: HashMap::new(),
            wallpapers: HashMap::new(),
            seat: None,
            pointer: None,
            pointer_state: PointerTracker::new(),
            tray_rx: tray.receiver,
            manual_paused: false,
            should_exit: false,
            start: Instant::now(),
        })
    }

    pub fn run(&mut self) -> Result<()> {
        let connection =
            Connection::connect_to_env().context("failed to connect to Wayland compositor")?;
        let (globals, mut event_queue) = registry_queue_init::<Self>(&connection)
            .context("failed to initialize Wayland registry")?;
        let qh = event_queue.handle();

        self.qh = Some(qh.clone());
        self.compositor = Some(
            globals
                .bind::<WlCompositor, _, _>(&qh, 5..=5, ())
                .context("wl_compositor not available")?,
        );
        self.shm = Some(
            globals
                .bind::<WlShm, _, _>(&qh, 1..=1, ())
                .context("wl_shm not available")?,
        );
        self.layer_shell = Some(
            globals
                .bind::<ZwlrLayerShellV1, _, _>(&qh, 1..=4, ())
                .context("zwlr_layer_shell_v1 not available")?,
        );

        self.bind_existing_globals(&globals, &qh);

        if self.outputs.is_empty() {
            bail!("no Wayland outputs were advertised");
        }

        let output_ids: Vec<u32> = self.outputs.keys().copied().collect();
        for output_id in output_ids {
            self.ensure_wallpaper(output_id)?;
        }

        while !self.should_exit {
            event_queue
                .blocking_dispatch(self)
                .context("Wayland event loop failed")?;
            self.handle_tray_commands()?;
        }

        Ok(())
    }

    fn bind_existing_globals(&mut self, globals: &GlobalList, qh: &QueueHandle<Self>) {
        for global in globals.contents().clone_list() {
            match &global.interface[..] {
                "wl_output" => {
                    let output = globals.registry().bind::<WlOutput, _, _>(
                        global.name,
                        global.version.min(4),
                        qh,
                        global.name,
                    );
                    self.outputs.insert(global.name, output);
                }
                "wl_seat" if self.seat.is_none() => {
                    let seat = globals.registry().bind::<WlSeat, _, _>(
                        global.name,
                        global.version.min(7),
                        qh,
                        global.name,
                    );
                    self.seat = Some(seat);
                }
                _ => {}
            }
        }
    }

    fn ensure_wallpaper(&mut self, output_id: u32) -> Result<()> {
        if self.wallpapers.contains_key(&output_id) {
            return Ok(());
        }

        let compositor = self.compositor.as_ref().context("missing compositor")?;
        let layer_shell = self.layer_shell.as_ref().context("missing layer shell")?;
        let output = self
            .outputs
            .get(&output_id)
            .cloned()
            .with_context(|| format!("missing output {output_id}"))?;
        let qh = self.qh.as_ref().context("missing queue handle")?;

        let surface = compositor.create_surface(qh, ());
        let layer = layer_shell.get_layer_surface(
            &surface,
            Some(&output),
            Layer::Background,
            String::from("rust-wallpaper-engine"),
            qh,
            output_id,
        );

        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        surface.commit();

        self.wallpapers.insert(
            output_id,
            WallpaperSurface {
                output_id,
                surface,
                layer,
                width: 0,
                height: 0,
                buffers: [None, None],
                configured: false,
                awaiting_frame: false,
                last_render: None,
            },
        );

        Ok(())
    }

    fn destroy_wallpaper(&mut self, output_id: u32) {
        if let Some(mut wallpaper) = self.wallpapers.remove(&output_id) {
            wallpaper.destroy();
        }
        if self.pointer_state.active_output == Some(output_id) {
            self.pointer_state.active_output = None;
        }
    }

    fn redraw(&mut self, output_id: u32) -> Result<()> {
        let now = Instant::now();
        self.handle_tray_commands()?;
        self.scene.update();
        let paused = self.effective_paused(now);
        let qh = self.qh.clone().context("missing queue handle")?;
        let shm = self.shm.clone().context("missing shm")?;
        let wallpaper = self
            .wallpapers
            .get_mut(&output_id)
            .with_context(|| format!("missing wallpaper for output {output_id}"))?;

        if !wallpaper.configured || wallpaper.width == 0 || wallpaper.height == 0 {
            return Ok(());
        }

        let interval = if paused {
            Duration::from_secs(1)
        } else {
            self.scene.frame_interval()
        };

        if let Some(last_render) = wallpaper.last_render
            && now.duration_since(last_render) < interval
        {
            wallpaper.request_frame(&qh);
            wallpaper.surface.commit();
            return Ok(());
        }

        if paused && wallpaper.last_render.is_some() {
            wallpaper.request_frame(&qh);
            wallpaper.surface.commit();
            wallpaper.last_render = Some(now);
            return Ok(());
        }

        wallpaper.ensure_buffers(&shm, &qh)?;
        let Some(slot) = wallpaper.next_buffer_slot() else {
            wallpaper.request_frame(&qh);
            wallpaper.surface.commit();
            return Ok(());
        };

        let width = wallpaper.width;
        let height = wallpaper.height;
        let pointer = self.pointer_state.for_output(output_id);
        let idle = self
            .scene
            .idle_active(self.pointer_state.last_input.elapsed());
        let surface = wallpaper.surface.clone();

        {
            let buffer = wallpaper.buffers[slot]
                .as_mut()
                .context("selected buffer slot was empty")?;
            self.scene.render(
                buffer.pixels_mut(),
                width,
                height,
                (now - self.start).as_secs_f32(),
                pointer,
                idle,
            );
            surface.attach(Some(&buffer.buffer), 0, 0);
            buffer.busy = true;
        }

        surface.damage_buffer(0, 0, width as i32, height as i32);
        wallpaper.request_frame(&qh);
        surface.commit();
        wallpaper.last_render = Some(now);

        Ok(())
    }

    fn handle_tray_commands(&mut self) -> Result<()> {
        while let Ok(command) = self.tray_rx.try_recv() {
            match command {
                TrayCommand::SetPreset(preset) => {
                    self.scene.set_preset(preset);
                    self.render_now();
                }
                TrayCommand::SetScreensaver(preset) => {
                    self.scene.set_idle_preset(preset);
                    self.render_now();
                }
                TrayCommand::TogglePause(paused) => {
                    self.manual_paused = paused;
                    let effective_paused = self.effective_paused(Instant::now());
                    self.scene.set_paused(effective_paused);
                }
                TrayCommand::ToggleMute(muted) => {
                    self.scene.set_muted(muted);
                }
                TrayCommand::ToggleInteractive(interactive) => {
                    self.scene.set_interactive(interactive);
                    self.render_now();
                }
                TrayCommand::TogglePauseWhenFullscreen(enabled) => {
                    self.scene.set_pause_when_fullscreen(enabled);
                    self.pause_state.set_enabled(enabled);
                }
                TrayCommand::TakeScreenshot => {
                    self.take_screenshot()?;
                }
                TrayCommand::Quit => {
                    self.should_exit = true;
                    break;
                }
            }
        }

        Ok(())
    }

    fn effective_paused(&mut self, now: Instant) -> bool {
        let paused = self.manual_paused || self.pause_state.poll(now);
        self.scene.set_paused(paused);
        paused
    }

    fn render_now(&mut self) {
        for wallpaper in self.wallpapers.values_mut() {
            wallpaper.last_render = None;
        }
    }

    fn take_screenshot(&mut self) -> Result<()> {
        let time = Instant::now();
        let idle = self
            .scene
            .idle_active(self.pointer_state.last_input.elapsed());
        let output_ids: Vec<u32> = self.wallpapers.keys().copied().collect();
        let base_dir = screenshot_dir();

        for output_id in output_ids {
            let Some(wallpaper) = self.wallpapers.get(&output_id) else {
                continue;
            };
            if wallpaper.width == 0 || wallpaper.height == 0 {
                continue;
            }

            let width = wallpaper.width;
            let height = wallpaper.height;
            let pointer = self.pointer_state.for_output(output_id);
            let mut pixels = vec![0u32; (width as usize) * (height as usize)];
            self.scene.render(
                &mut pixels,
                width,
                height,
                (time - self.start).as_secs_f32(),
                pointer,
                idle,
            );
            write_png(&base_dir, output_id, width, height, &pixels)?;
        }

        Ok(())
    }

    fn output_for_surface(&self, surface: &WlSurface) -> Option<u32> {
        self.wallpapers.iter().find_map(|(output_id, wallpaper)| {
            (wallpaper.surface.id() == surface.id()).then_some(*output_id)
        })
    }

    fn update_pointer_position(&mut self, output_id: u32, x: f64, y: f64) {
        if let Some(wallpaper) = self.wallpapers.get(&output_id) {
            let width = wallpaper.width.max(1) as f32;
            let height = wallpaper.height.max(1) as f32;
            self.pointer_state.active_output = Some(output_id);
            self.pointer_state.x = (x as f32 / width).clamp(0.0, 1.0);
            self.pointer_state.y = (y as f32 / height).clamp(0.0, 1.0);
            self.pointer_state.last_input = Instant::now();
        }
    }
}

struct PointerTracker {
    active_output: Option<u32>,
    x: f32,
    y: f32,
    buttons_down: u32,
    last_input: Instant,
}

impl PointerTracker {
    fn new() -> Self {
        Self {
            active_output: None,
            x: 0.5,
            y: 0.5,
            buttons_down: 0,
            last_input: Instant::now(),
        }
    }

    fn for_output(&self, output_id: u32) -> Option<PointerState> {
        (self.active_output == Some(output_id)).then_some(PointerState {
            x: self.x,
            y: self.y,
            buttons_down: self.buttons_down,
        })
    }
}

struct PauseState {
    enabled: bool,
    last_check: Option<Instant>,
    cached: bool,
    disabled_due_to_errors: bool,
}

impl PauseState {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last_check: None,
            cached: false,
            disabled_due_to_errors: false,
        }
    }

    fn poll(&mut self, now: Instant) -> bool {
        if !self.enabled || self.disabled_due_to_errors {
            return false;
        }

        if let Some(last_check) = self.last_check
            && now.duration_since(last_check) < Duration::from_secs(1)
        {
            return self.cached;
        }

        self.last_check = Some(now);
        match Self::query_kwin_fullscreen() {
            Ok(active) => {
                self.cached = active;
            }
            Err(error) => {
                eprintln!("disabling fullscreen pause: {error:#}");
                self.disabled_due_to_errors = true;
                self.cached = false;
            }
        }
        self.cached
    }

    fn query_kwin_fullscreen() -> Result<bool> {
        let output = Command::new("qdbus6")
            .args(["org.kde.KWin", "/KWin", "queryWindowInfo"])
            .output()
            .context("failed to execute qdbus6")?;

        if !output.status.success() {
            bail!(
                "qdbus6 returned {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let stdout = String::from_utf8(output.stdout).context("invalid qdbus6 output")?;
        Ok(stdout.contains("fullscreen: true"))
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.cached = false;
        self.last_check = None;
    }
}

fn screenshot_dir() -> std::path::PathBuf {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    home.join("Pictures")
}

fn write_png(
    base_dir: &std::path::Path,
    output_id: u32,
    width: u32,
    height: u32,
    pixels: &[u32],
) -> Result<()> {
    std::fs::create_dir_all(base_dir)
        .with_context(|| format!("failed to create {}", base_dir.display()))?;

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before unix epoch")?
        .as_secs();
    let path = base_dir.join(format!("wallpaper-engine-{timestamp}-{output_id}.png"));
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for pixel in pixels {
        let bytes = pixel.to_be_bytes();
        rgba.extend_from_slice(&[bytes[1], bytes[2], bytes[3], bytes[0]]);
    }

    let image = ImageBuffer::<Rgba<u8>, _>::from_raw(width, height, rgba)
        .ok_or_else(|| anyhow::anyhow!("failed to assemble screenshot buffer"))?;
    image
        .save(&path)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

struct WallpaperSurface {
    output_id: u32,
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    width: u32,
    height: u32,
    buffers: [Option<ShmBuffer>; 2],
    configured: bool,
    awaiting_frame: bool,
    last_render: Option<Instant>,
}

impl WallpaperSurface {
    fn destroy(&mut self) {
        self.layer.destroy();
        self.surface.destroy();
        for buffer in &mut self.buffers {
            if let Some(buffer) = buffer.take() {
                buffer.buffer.destroy();
            }
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        if self.width == width && self.height == height {
            return;
        }

        self.width = width;
        self.height = height;
        self.last_render = None;
        self.awaiting_frame = false;

        for entry in &mut self.buffers {
            if let Some(buffer) = entry.take() {
                buffer.buffer.destroy();
            }
        }
    }

    fn ensure_buffers(&mut self, shm: &WlShm, qh: &QueueHandle<App>) -> Result<()> {
        let width = self.width;
        let height = self.height;

        for (slot, entry) in self.buffers.iter_mut().enumerate() {
            let needs_new = entry
                .as_ref()
                .map(|buffer| buffer.width != width || buffer.height != height)
                .unwrap_or(true);

            if needs_new {
                *entry = Some(ShmBuffer::new(
                    shm,
                    qh,
                    self.output_id,
                    slot,
                    width,
                    height,
                )?);
            }
        }

        Ok(())
    }

    fn next_buffer_slot(&self) -> Option<usize> {
        for (slot, entry) in self.buffers.iter().enumerate() {
            if let Some(buffer) = entry.as_ref()
                && !buffer.busy
            {
                return Some(slot);
            }
        }
        None
    }

    fn request_frame(&mut self, qh: &QueueHandle<App>) {
        if self.awaiting_frame {
            return;
        }

        self.awaiting_frame = true;
        self.surface.frame(qh, self.output_id);
    }
}

struct ShmBuffer {
    buffer: WlBuffer,
    _pool: WlShmPool,
    _file: File,
    map: MmapMut,
    width: u32,
    height: u32,
    busy: bool,
}

impl ShmBuffer {
    fn new(
        shm: &WlShm,
        qh: &QueueHandle<App>,
        output_id: u32,
        slot: usize,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let stride = width.checked_mul(4).context("buffer stride overflow")?;
        let size = stride.checked_mul(height).context("buffer size overflow")?;

        let file = tempfile().context("failed to create shared memory backing file")?;
        file.set_len(u64::from(size))
            .context("failed to size shared memory file")?;
        let map = unsafe { MmapMut::map_mut(&file).context("failed to map shared memory")? };
        let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            Format::Argb8888,
            qh,
            (output_id, slot),
        );

        Ok(Self {
            buffer,
            _pool: pool,
            _file: file,
            map,
            width,
            height,
            busy: false,
        })
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        let pixel_count = (self.width as usize) * (self.height as usize);
        unsafe { std::slice::from_raw_parts_mut(self.map.as_mut_ptr() as *mut u32, pixel_count) }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match &interface[..] {
                "wl_output" => {
                    let output = registry.bind::<WlOutput, _, _>(name, version.min(4), qh, name);
                    state.outputs.insert(name, output);
                    let _ = state.ensure_wallpaper(name);
                }
                "wl_seat" if state.seat.is_none() => {
                    let seat = registry.bind::<WlSeat, _, _>(name, version.min(7), qh, name);
                    state.seat = Some(seat);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if state.outputs.remove(&name).is_some() {
                    state.destroy_wallpaper(name);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for App {
    fn event(
        _state: &mut Self,
        _proxy: &WlOutput,
        _event: <WlOutput as Proxy>::Event,
        _data: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, u32> for App {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _data: &u32,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            } else if !capabilities.contains(wl_seat::Capability::Pointer)
                && let Some(pointer) = state.pointer.take()
            {
                pointer.release();
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for App {
    fn event(
        state: &mut Self,
        _pointer: &WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(output_id) = state.output_for_surface(&surface) {
                    state.update_pointer_position(output_id, surface_x, surface_y);
                }
            }
            wl_pointer::Event::Leave { surface, .. } => {
                if let Some(output_id) = state.output_for_surface(&surface)
                    && state.pointer_state.active_output == Some(output_id)
                {
                    state.pointer_state.active_output = None;
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(output_id) = state.pointer_state.active_output {
                    state.update_pointer_position(output_id, surface_x, surface_y);
                }
            }
            wl_pointer::Event::Button {
                state: button_state,
                ..
            } => {
                state.pointer_state.last_input = Instant::now();
                match button_state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => {
                        state.pointer_state.buttons_down =
                            state.pointer_state.buttons_down.saturating_add(1);
                    }
                    WEnum::Value(wl_pointer::ButtonState::Released) => {
                        state.pointer_state.buttons_down =
                            state.pointer_state.buttons_down.saturating_sub(1);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, (u32, usize)> for App {
    fn event(
        state: &mut Self,
        _proxy: &WlBuffer,
        event: wl_buffer::Event,
        data: &(u32, usize),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(wallpaper) = state.wallpapers.get_mut(&data.0)
            && let Some(Some(buffer)) = wallpaper.buffers.get_mut(data.1)
        {
            buffer.busy = false;
        }
    }
}

impl Dispatch<WlCallback, u32> for App {
    fn event(
        state: &mut Self,
        _proxy: &WlCallback,
        event: wl_callback::Event,
        output_id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            if let Some(wallpaper) = state.wallpapers.get_mut(output_id) {
                wallpaper.awaiting_frame = false;
            }
            let _ = state.redraw(*output_id);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for App {
    fn event(
        state: &mut Self,
        proxy: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        output_id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                proxy.ack_configure(serial);
                if let Some(wallpaper) = state.wallpapers.get_mut(output_id) {
                    wallpaper.configured = true;
                    wallpaper.resize(width, height);
                }
                let _ = state.redraw(*output_id);
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.destroy_wallpaper(*output_id);
            }
            _ => {}
        }
    }
}

delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore WlShm);
delegate_noop!(App: ignore WlShmPool);
delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore ZwlrLayerShellV1);
