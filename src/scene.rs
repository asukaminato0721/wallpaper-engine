use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use image::{DynamicImage, ImageReader, RgbaImage};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value as JsonValue;

static GST_INIT: OnceLock<Result<(), String>> = OnceLock::new();

#[derive(Debug, Parser)]
#[command(
    author,
    version,
    about = "Animated Wayland wallpaper engine for KDE Plasma"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    #[command(flatten)]
    pub run: RunArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    NewScene(NewSceneArgs),
}

#[derive(Debug, Args, Clone)]
pub struct RunArgs {
    #[arg(long)]
    pub scene: Option<PathBuf>,
    #[arg(long)]
    pub we_project: Option<String>,
    #[arg(long, value_enum)]
    pub preset: Option<Preset>,
    #[arg(long)]
    pub image: Option<PathBuf>,
    #[arg(long)]
    pub video: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct NewSceneArgs {
    #[arg(long)]
    pub path: PathBuf,
    #[arg(long, value_enum, default_value_t = TemplateKind::Preset)]
    pub kind: TemplateKind,
    #[arg(long)]
    pub source: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = Preset::Aurora)]
    pub preset: Preset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    Aurora,
    Plasma,
    Ripple,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TemplateKind {
    Preset,
    Image,
    Video,
}

#[derive(Debug, Clone, Copy)]
pub struct PointerState {
    pub x: f32,
    pub y: f32,
    pub buttons_down: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Color {
    r: f32,
    g: f32,
    b: f32,
}

impl Color {
    pub const fn new(r: f32, g: f32, b: f32) -> Self {
        Self { r, g, b }
    }

    fn from_rgb8(r: u8, g: u8, b: u8) -> Self {
        Self::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
    }

    fn as_rgb(self) -> [f32; 3] {
        [self.r, self.g, self.b]
    }

    fn to_hex(self) -> String {
        format!(
            "#{:02x}{:02x}{:02x}",
            (self.r * 255.0).round() as u8,
            (self.g * 255.0).round() as u8,
            (self.b * 255.0).round() as u8
        )
    }
}

impl Default for Color {
    fn default() -> Self {
        Self::new(0.04, 0.08, 0.14)
    }
}

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Color {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let value = value.trim();
        let hex = value.strip_prefix('#').unwrap_or(value);
        if hex.len() != 6 {
            bail!("expected a 6-digit hex color, got {value}");
        }

        let r = u8::from_str_radix(&hex[0..2], 16)
            .with_context(|| format!("invalid red channel in {value}"))?;
        let g = u8::from_str_radix(&hex[2..4], 16)
            .with_context(|| format!("invalid green channel in {value}"))?;
        let b = u8::from_str_radix(&hex[4..6], 16)
            .with_context(|| format!("invalid blue channel in {value}"))?;
        Ok(Self::from_rgb8(r, g, b))
    }
}

impl Serialize for Color {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Color::from_str(&value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug)]
pub struct SceneRuntime {
    source: SourceRuntime,
    idle_preset: Option<Preset>,
    frame_interval: Duration,
    idle_timeout: Option<Duration>,
    speed: f32,
    saturation: f32,
    interactive: bool,
    accent: Color,
    accent_secondary: Color,
    background: Color,
    tint_strength: f32,
    pause_when_fullscreen: bool,
    muted: bool,
    paused: bool,
}

impl SceneRuntime {
    pub fn from_run_args(args: &RunArgs) -> Result<Self> {
        let source_inputs = [
            args.scene.is_some(),
            args.we_project.is_some(),
            args.preset.is_some(),
            args.image.is_some(),
            args.video.is_some(),
        ]
        .into_iter()
        .filter(|present| *present)
        .count();

        if source_inputs > 1 {
            bail!("choose only one of --scene, --we-project, --preset, --image, or --video");
        }

        if let Some(path) = args.scene.as_ref() {
            return Self::from_scene_file(path);
        }
        if let Some(selector) = args.we_project.as_deref() {
            return Self::from_we_project_selector(selector);
        }

        Ok(Self::from_source(load_source_from_cli(args)?))
    }

    fn from_source(source: SourceRuntime) -> Self {
        Self {
            source,
            idle_preset: None,
            frame_interval: Duration::from_secs_f64(1.0 / 60.0),
            idle_timeout: None,
            speed: 1.0,
            saturation: 1.0,
            interactive: false,
            accent: Color::from_str("#6be3ff").expect("valid built-in color"),
            accent_secondary: Color::from_str("#8b5cf6").expect("valid built-in color"),
            background: Color::from_str("#07111e").expect("valid built-in color"),
            tint_strength: 0.0,
            pause_when_fullscreen: false,
            muted: false,
            paused: false,
        }
    }

    fn from_scene_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read scene file {}", path.display()))?;
        let file: SceneFile = toml::from_str(&text)
            .with_context(|| format!("invalid scene file {}", path.display()))?;
        let scene_dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        let source = match file.kind {
            SceneKind::Preset => {
                let preset = file.preset.unwrap_or(Preset::Aurora);
                SourceRuntime::Preset(PresetSource { preset })
            }
            SceneKind::Image => {
                let path = file
                    .source
                    .clone()
                    .context("scene kind=image requires source")?;
                SourceRuntime::Image(ImageSource::load(resolve_scene_path(path, &scene_dir))?)
            }
            SceneKind::Video => {
                let path = file
                    .source
                    .clone()
                    .context("scene kind=video requires source")?;
                SourceRuntime::Video(VideoSource::load(resolve_scene_path(path, &scene_dir))?)
            }
        };

        let fps = file.fps.unwrap_or(60);
        if fps == 0 {
            bail!("scene fps must be greater than zero");
        }

        Ok(Self {
            source,
            idle_preset: file.idle_preset,
            frame_interval: Duration::from_secs_f64(1.0 / f64::from(fps)),
            idle_timeout: file.idle_timeout_secs.map(Duration::from_secs),
            speed: file.speed.unwrap_or(1.0),
            saturation: file.saturation.unwrap_or(1.0),
            interactive: file.interactive.unwrap_or(false),
            accent: file
                .accent
                .unwrap_or(Color::from_str("#6be3ff").expect("valid built-in color")),
            accent_secondary: file
                .accent_secondary
                .unwrap_or(Color::from_str("#8b5cf6").expect("valid built-in color")),
            background: file
                .background
                .unwrap_or(Color::from_str("#07111e").expect("valid built-in color")),
            tint_strength: file.tint_strength.unwrap_or(0.0).clamp(0.0, 1.0),
            pause_when_fullscreen: file.pause_when_fullscreen.unwrap_or(false),
            muted: false,
            paused: false,
        })
    }

    fn from_we_project(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!("failed to read Wallpaper Engine project {}", path.display())
        })?;
        let project: WeProject = serde_json::from_str(&text)
            .with_context(|| format!("invalid Wallpaper Engine project {}", path.display()))?;
        let project_dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        let kind = project.kind.to_ascii_lowercase();
        let source = match kind.as_str() {
            "video" => {
                let file = project
                    .file
                    .clone()
                    .context("Wallpaper Engine video project is missing its file field")?;
                SourceRuntime::Video(VideoSource::load(resolve_scene_path(
                    PathBuf::from(file),
                    &project_dir,
                ))?)
            }
            "web" => {
                let file = project
                    .file
                    .clone()
                    .context("Wallpaper Engine web project is missing its file field")?;
                eprintln!(
                    "web Wallpaper Engine project detected; rendering a compatibility placeholder for {} until embedded HTML runtime support is implemented",
                    file
                );
                SourceRuntime::Web(WebSource::new(
                    resolve_scene_path(PathBuf::from(file), &project_dir),
                    project
                        .general
                        .as_ref()
                        .and_then(|general| general.properties.clone()),
                    project
                        .title
                        .clone()
                        .unwrap_or_else(|| "Wallpaper Engine Web Project".into()),
                ))
            }
            "scene" => bail!(
                "Wallpaper Engine scene projects use packaged scene assets and are not supported directly; import video/web projects or convert the scene first"
            ),
            "application" => bail!(
                "Wallpaper Engine application projects are external executables and are not supported by this engine"
            ),
            other => bail!("unsupported Wallpaper Engine project type: {other}"),
        };

        let mut runtime = Self {
            source,
            idle_preset: Some(Preset::Aurora),
            frame_interval: Duration::from_secs_f64(1.0 / 60.0),
            idle_timeout: Some(Duration::from_secs(300)),
            speed: 1.0,
            saturation: 1.0,
            interactive: kind == "web",
            accent: Color::from_str("#6be3ff")?,
            accent_secondary: Color::from_str("#8b5cf6")?,
            background: Color::from_str("#07111e")?,
            tint_strength: if kind == "video" { 0.08 } else { 0.15 },
            pause_when_fullscreen: true,
            muted: false,
            paused: false,
        };

        if let Some(fps) = project.fps
            && fps > 0 {
                runtime.frame_interval = Duration::from_secs_f64(1.0 / f64::from(fps));
            }
        if let Some(general) = project.general.as_ref() {
            runtime.apply_we_general(general);
        }

        Ok(runtime)
    }

    fn from_we_project_selector(selector: &str) -> Result<Self> {
        let path = resolve_we_project_selector(selector)?;
        Self::from_we_project(&path)
    }

    pub fn frame_interval(&self) -> Duration {
        self.frame_interval
    }

    pub fn pause_when_fullscreen(&self) -> bool {
        self.pause_when_fullscreen
    }

    pub fn set_pause_when_fullscreen(&mut self, enabled: bool) {
        self.pause_when_fullscreen = enabled;
    }

    pub fn interactive(&self) -> bool {
        self.interactive
    }

    pub fn set_interactive(&mut self, enabled: bool) {
        self.interactive = enabled;
    }

    pub fn idle_preset(&self) -> Option<Preset> {
        self.idle_preset
    }

    pub fn set_idle_preset(&mut self, preset: Option<Preset>) {
        self.idle_preset = preset;
        if preset.is_some() && self.idle_timeout.is_none() {
            self.idle_timeout = Some(Duration::from_secs(300));
        }
    }

    pub fn current_preset(&self) -> Option<Preset> {
        match &self.source {
            SourceRuntime::Preset(source) => Some(source.preset),
            _ => None,
        }
    }

    pub fn set_preset(&mut self, preset: Preset) {
        self.source = SourceRuntime::Preset(PresetSource { preset });
    }

    pub fn muted(&self) -> bool {
        self.muted
    }

    pub fn set_muted(&mut self, muted: bool) {
        if self.muted == muted {
            return;
        }
        self.muted = muted;
        self.source.set_muted(muted);
    }

    pub fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        self.source.set_paused(paused);
    }

    fn apply_we_general(&mut self, general: &WeGeneral) {
        if let Some(properties) = general.properties.as_ref() {
            if let Some(color) =
                extract_color_property(properties, &["schemecolor", "primarycolor", "accent"])
            {
                self.accent = color;
            }
            if let Some(color) = extract_color_property(
                properties,
                &["secondarycolor", "secondary", "highlightcolor"],
            ) {
                self.accent_secondary = color;
            }
            if let Some(color) =
                extract_color_property(properties, &["background", "backgroundcolor"])
            {
                self.background = color;
            }
        }
    }

    pub fn idle_active(&self, idle_for: Duration) -> bool {
        self.idle_timeout
            .map(|timeout| idle_for >= timeout)
            .unwrap_or(false)
    }

    pub fn update(&mut self) {
        self.source.update();
    }

    pub fn render(
        &mut self,
        pixels: &mut [u32],
        width: u32,
        height: u32,
        elapsed: f32,
        pointer: Option<PointerState>,
        idle: bool,
    ) {
        let palette = Palette {
            accent: self.accent,
            accent_secondary: self.accent_secondary,
            background: self.background,
        };
        let request = RenderRequest {
            width,
            height,
            time: elapsed * self.speed,
            palette,
            saturation: self.saturation,
            tint_strength: self.tint_strength,
            pointer: if self.interactive { pointer } else { None },
        };

        if idle && let Some(preset) = self.idle_preset {
            render_preset(&PresetSource { preset }, pixels, &request, true);
            return;
        }

        self.source.render(pixels, &request);
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct SceneFile {
    kind: SceneKind,
    source: Option<PathBuf>,
    preset: Option<Preset>,
    fps: Option<u32>,
    speed: Option<f32>,
    saturation: Option<f32>,
    interactive: Option<bool>,
    accent: Option<Color>,
    accent_secondary: Option<Color>,
    background: Option<Color>,
    tint_strength: Option<f32>,
    pause_when_fullscreen: Option<bool>,
    idle_timeout_secs: Option<u64>,
    idle_preset: Option<Preset>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SceneKind {
    Preset,
    Image,
    Video,
}

#[derive(Debug, Deserialize)]
struct WeProject {
    #[serde(rename = "type")]
    kind: String,
    file: Option<String>,
    title: Option<String>,
    fps: Option<u32>,
    general: Option<WeGeneral>,
}

#[derive(Debug, Deserialize)]
struct WeGeneral {
    properties: Option<JsonValue>,
}

#[derive(Debug, Clone)]
struct WeCandidate {
    workshop_id: String,
    project_path: PathBuf,
    title: String,
    search_text: String,
}

fn load_source_from_cli(args: &RunArgs) -> Result<SourceRuntime> {
    let mut chosen = 0u8;
    if args.preset.is_some() {
        chosen += 1;
    }
    if args.image.is_some() {
        chosen += 1;
    }
    if args.video.is_some() {
        chosen += 1;
    }
    if chosen > 1 {
        bail!("choose only one of --preset, --image, or --video");
    }

    if let Some(path) = args.image.as_ref() {
        return Ok(SourceRuntime::Image(ImageSource::load(path)?));
    }
    if let Some(path) = args.video.as_ref() {
        return Ok(SourceRuntime::Video(VideoSource::load(path)?));
    }

    Ok(SourceRuntime::Preset(PresetSource {
        preset: args.preset.unwrap_or(Preset::Aurora),
    }))
}

fn resolve_scene_path(path: PathBuf, base_dir: &Path) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base_dir.join(path)
    }
}

pub fn write_scene_template(args: &NewSceneArgs) -> Result<()> {
    let body = match args.kind {
        TemplateKind::Preset => format!(
            "kind = \"preset\"\n\
             preset = \"{}\"\n\
             fps = 60\n\
             speed = 1.0\n\
             saturation = 1.0\n\
             interactive = true\n\
             accent = \"#6be3ff\"\n\
             accent_secondary = \"#8b5cf6\"\n\
             background = \"#07111e\"\n\
             pause_when_fullscreen = true\n\
             idle_timeout_secs = 300\n\
             idle_preset = \"plasma\"\n",
            preset_name(args.preset)
        ),
        TemplateKind::Image => format!(
            "kind = \"image\"\n\
             source = \"{}\"\n\
             fps = 60\n\
             speed = 1.0\n\
             saturation = 1.0\n\
             interactive = true\n\
             accent = \"#6be3ff\"\n\
             accent_secondary = \"#8b5cf6\"\n\
             background = \"#07111e\"\n\
             tint_strength = 0.15\n\
             pause_when_fullscreen = true\n\
             idle_timeout_secs = 300\n\
             idle_preset = \"aurora\"\n",
            args.source
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "assets/wallpaper.png".to_string())
        ),
        TemplateKind::Video => format!(
            "kind = \"video\"\n\
             source = \"{}\"\n\
             fps = 60\n\
             speed = 1.0\n\
             saturation = 1.0\n\
             interactive = false\n\
             accent = \"#6be3ff\"\n\
             accent_secondary = \"#8b5cf6\"\n\
             background = \"#07111e\"\n\
             tint_strength = 0.08\n\
             pause_when_fullscreen = true\n\
             idle_timeout_secs = 300\n\
             idle_preset = \"aurora\"\n",
            args.source
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "assets/wallpaper.mp4".to_string())
        ),
    };

    if let Some(parent) = args.path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::write(&args.path, body)
        .with_context(|| format!("failed to write {}", args.path.display()))?;
    Ok(())
}

fn preset_name(preset: Preset) -> &'static str {
    match preset {
        Preset::Aurora => "aurora",
        Preset::Plasma => "plasma",
        Preset::Ripple => "ripple",
    }
}

#[derive(Debug)]
enum SourceRuntime {
    Preset(PresetSource),
    Image(ImageSource),
    Video(VideoSource),
    Web(WebSource),
}

impl SourceRuntime {
    fn update(&mut self) {
        if let SourceRuntime::Video(video) = self {
            video.update();
        }
    }

    fn set_muted(&mut self, muted: bool) {
        if let SourceRuntime::Video(video) = self {
            video.set_muted(muted);
        }
    }

    fn set_paused(&mut self, paused: bool) {
        if let SourceRuntime::Video(video) = self {
            video.set_paused(paused);
        }
    }

    fn render(&mut self, pixels: &mut [u32], request: &RenderRequest) {
        match self {
            SourceRuntime::Preset(source) => render_preset(source, pixels, request, false),
            SourceRuntime::Image(source) => source.render(pixels, request),
            SourceRuntime::Video(source) => source.render(pixels, request),
            SourceRuntime::Web(source) => source.render(pixels, request),
        }
    }
}

#[derive(Debug)]
struct PresetSource {
    preset: Preset,
}

#[derive(Debug)]
struct ImageSource {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl ImageSource {
    fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let image = ImageReader::open(path)
            .with_context(|| format!("failed to open image {}", path.display()))?
            .decode()
            .with_context(|| format!("failed to decode image {}", path.display()))?;
        let rgba = to_rgba(image);
        Ok(Self {
            width: rgba.width(),
            height: rgba.height(),
            pixels: rgba.into_raw(),
        })
    }

    fn render(&self, target: &mut [u32], request: &RenderRequest) {
        let zoom = 1.02 + 0.025 * (request.time * 0.15).sin();
        let drift_x = 0.02 * (request.time * 0.11).sin();
        let drift_y = 0.02 * (request.time * 0.09).cos();
        let (pointer_x, pointer_y, pressed) = pointer_components(request.pointer);
        let parallax = if request.pointer.is_some() {
            0.08 + 0.04 * pressed
        } else {
            0.0
        };
        let sample = CoverSample::for_cover(
            self.width as f32 / self.height.max(1) as f32,
            request.width as f32 / request.height.max(1) as f32,
            zoom,
            drift_x + pointer_x * parallax,
            drift_y + pointer_y * parallax,
        );

        for y in 0..request.height {
            let v = y as f32 / request.height.max(1) as f32;
            for x in 0..request.width {
                let u = x as f32 / request.width.max(1) as f32;
                let (sx, sy) = sample.sample_coords(u, v);
                let rgb = sample_rgba(&self.pixels, self.width, self.height, sx, sy);
                target[(y * request.width + x) as usize] = tint_and_pack(
                    rgb,
                    request.palette,
                    request.saturation,
                    request.tint_strength,
                );
            }
        }
    }
}

#[derive(Debug)]
struct VideoSource {
    pipeline: gst::Pipeline,
    bus: gst::Bus,
    sink: gst_app::AppSink,
    latest_frame: Option<VideoFrame>,
    failed: bool,
}

#[derive(Debug)]
struct WebSource {
    entry_path: PathBuf,
    title: String,
    properties: Option<JsonValue>,
}

impl WebSource {
    fn new(entry_path: PathBuf, properties: Option<JsonValue>, title: String) -> Self {
        Self {
            entry_path,
            title,
            properties,
        }
    }

    fn render(&self, target: &mut [u32], request: &RenderRequest) {
        let property_count = self
            .properties
            .as_ref()
            .and_then(|value| value.as_object().map(|map| map.len()))
            .unwrap_or(0) as f32;
        let title_factor = (self.title.len() as f32 / 24.0).clamp(0.2, 2.0);
        let path_factor = (self.entry_path.to_string_lossy().len() as f32 / 32.0).clamp(0.5, 3.0);
        let [bg_r, bg_g, bg_b] = request.palette.background.as_rgb();
        let [accent_r, accent_g, accent_b] = request.palette.accent.as_rgb();
        let [secondary_r, secondary_g, secondary_b] = request.palette.accent_secondary.as_rgb();
        let (pointer_x, pointer_y, pressed) = pointer_components(request.pointer);
        let width = request.width.max(1);
        let height = request.height.max(1);

        for y in 0..request.height {
            let v = y as f32 / height as f32;
            for x in 0..request.width {
                let u = x as f32 / width as f32;
                let wave = ((u * (8.0 + property_count)) + request.time * 0.35 + pointer_x * 2.0)
                    .sin()
                    * 0.5
                    + 0.5;
                let scan = ((v * (10.0 + title_factor)) - request.time * 0.2 + pointer_y * 2.0)
                    .cos()
                    * 0.5
                    + 0.5;
                let grid = ((((u + v) * (12.0 + path_factor)) + request.time * 0.15).sin() * 0.5
                    + 0.5)
                    * (0.75 + 0.25 * pressed);
                let base = [bg_r * 0.85 + 0.04, bg_g * 0.9 + 0.05, bg_b * 1.1 + 0.07];
                let overlay = [
                    accent_r * (0.55 + 0.35 * wave) + secondary_r * 0.15 * scan,
                    accent_g * (0.45 + 0.35 * scan) + secondary_g * 0.10 * wave,
                    accent_b * 0.3 + secondary_b * (0.4 + 0.45 * grid),
                ];
                let rgb = mix(base, overlay, 0.3 + 0.45 * grid);
                target[(y * request.width + x) as usize] =
                    pack_argb(saturate(rgb, request.saturation));
            }
        }
    }
}

impl VideoSource {
    fn load(path: impl AsRef<Path>) -> Result<Self> {
        ensure_gstreamer()?;
        let path = path.as_ref();
        let uri = gst::glib::filename_to_uri(path, None)
            .map_err(|_| anyhow!("failed to build URI for {}", path.display()))?;
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "BGRA")
            .build();
        let sink = gst_app::AppSink::builder()
            .caps(&caps)
            .max_buffers(1)
            .drop(true)
            .sync(false)
            .build();
        let pipeline = gst::ElementFactory::make("playbin")
            .property("uri", uri.as_str())
            .property("video-sink", &sink)
            .build()?
            .dynamic_cast::<gst::Pipeline>()
            .map_err(|_| anyhow!("playbin is not a pipeline"))?;
        let bus = pipeline.bus().context("gstreamer pipeline has no bus")?;
        pipeline
            .set_state(gst::State::Playing)
            .context("failed to start video pipeline")?;

        Ok(Self {
            pipeline,
            bus,
            sink,
            latest_frame: None,
            failed: false,
        })
    }

    fn set_muted(&self, muted: bool) {
        self.pipeline.set_property("mute", muted);
    }

    fn set_paused(&self, paused: bool) {
        let state = if paused {
            gst::State::Paused
        } else {
            gst::State::Playing
        };
        let _ = self.pipeline.set_state(state);
    }

    fn update(&mut self) {
        if self.failed {
            return;
        }

        while let Some(message) = self.bus.pop() {
            use gst::MessageView;

            match message.view() {
                MessageView::Eos(..) => {
                    let _ = self.pipeline.seek_simple(
                        gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                        gst::ClockTime::ZERO,
                    );
                }
                MessageView::Error(err) => {
                    eprintln!(
                        "video pipeline error from {:?}: {}",
                        err.src().map(|src| src.path_string()),
                        err.error()
                    );
                    self.failed = true;
                }
                _ => {}
            }
        }

        while let Some(sample) = self.sink.try_pull_sample(gst::ClockTime::ZERO) {
            match VideoFrame::from_sample(&sample) {
                Ok(frame) => self.latest_frame = Some(frame),
                Err(error) => {
                    eprintln!("failed to read video sample: {error:#}");
                    self.failed = true;
                    break;
                }
            }
        }
    }

    fn render(&self, target: &mut [u32], request: &RenderRequest) {
        if let Some(frame) = self.latest_frame.as_ref() {
            let (pointer_x, pointer_y, pressed) = pointer_components(request.pointer);
            let sample = CoverSample::for_cover(
                frame.width as f32 / frame.height.max(1) as f32,
                request.width as f32 / request.height.max(1) as f32,
                1.0,
                pointer_x * 0.02 * (1.0 + pressed),
                pointer_y * 0.02 * (1.0 + pressed),
            );

            for y in 0..request.height {
                let v = y as f32 / request.height.max(1) as f32;
                for x in 0..request.width {
                    let u = x as f32 / request.width.max(1) as f32;
                    let (sx, sy) = sample.sample_coords(u, v);
                    let rgb = sample_bgra(frame, sx, sy);
                    target[(y * request.width + x) as usize] = tint_and_pack(
                        rgb,
                        request.palette,
                        request.saturation,
                        request.tint_strength,
                    );
                }
            }
            return;
        }

        fill_background(target, request.palette.background);
    }
}

impl Drop for VideoSource {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[derive(Debug)]
struct VideoFrame {
    width: u32,
    height: u32,
    stride: usize,
    pixels: Vec<u8>,
}

impl VideoFrame {
    fn from_sample(sample: &gst::Sample) -> Result<Self> {
        let caps = sample.caps().context("video sample has no caps")?;
        let info = gst_video::VideoInfo::from_caps(caps).context("failed to parse video caps")?;
        let buffer = sample.buffer().context("video sample has no buffer")?;
        let map = buffer
            .map_readable()
            .context("failed to map video buffer")?;

        Ok(Self {
            width: info.width(),
            height: info.height(),
            stride: info.stride()[0] as usize,
            pixels: map.as_slice().to_vec(),
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct Palette {
    accent: Color,
    accent_secondary: Color,
    background: Color,
}

#[derive(Debug, Clone, Copy)]
struct RenderRequest {
    width: u32,
    height: u32,
    time: f32,
    palette: Palette,
    saturation: f32,
    tint_strength: f32,
    pointer: Option<PointerState>,
}

#[derive(Debug, Clone, Copy)]
struct CoverSample {
    visible_width: f32,
    visible_height: f32,
    center_x: f32,
    center_y: f32,
}

impl CoverSample {
    fn for_cover(
        source_aspect: f32,
        target_aspect: f32,
        zoom: f32,
        offset_x: f32,
        offset_y: f32,
    ) -> Self {
        let (visible_width, visible_height) = if target_aspect > source_aspect {
            (1.0, source_aspect / target_aspect)
        } else {
            (target_aspect / source_aspect, 1.0)
        };

        let visible_width = (visible_width / zoom).clamp(0.05, 1.0);
        let visible_height = (visible_height / zoom).clamp(0.05, 1.0);
        let max_offset_x = (1.0 - visible_width) * 0.5;
        let max_offset_y = (1.0 - visible_height) * 0.5;

        Self {
            visible_width,
            visible_height,
            center_x: (0.5 + offset_x * max_offset_x * 2.0)
                .clamp(0.5 - max_offset_x, 0.5 + max_offset_x),
            center_y: (0.5 + offset_y * max_offset_y * 2.0)
                .clamp(0.5 - max_offset_y, 0.5 + max_offset_y),
        }
    }

    fn sample_coords(self, u: f32, v: f32) -> (f32, f32) {
        (
            (self.center_x + (u - 0.5) * self.visible_width).clamp(0.0, 1.0),
            (self.center_y + (v - 0.5) * self.visible_height).clamp(0.0, 1.0),
        )
    }
}

fn render_preset(source: &PresetSource, target: &mut [u32], request: &RenderRequest, idle: bool) {
    let [bg_r, bg_g, bg_b] = request.palette.background.as_rgb();
    let [accent_r, accent_g, accent_b] = request.palette.accent.as_rgb();
    let (pointer_x, pointer_y, pressed) = pointer_components(request.pointer);
    let pointer_energy = if idle { 0.0 } else { pressed * 0.35 + 0.08 };
    let width = request.width.max(1);
    let height = request.height.max(1);
    let aspect = width as f32 / height as f32;

    for y in 0..request.height {
        let v = y as f32 / height as f32;
        for x in 0..request.width {
            let u = x as f32 / width as f32;
            let centered_x = (u - 0.5 + pointer_x * 0.08) * aspect;
            let centered_y = v - 0.5 + pointer_y * 0.08;
            let rgb = match source.preset {
                Preset::Aurora => {
                    let sweep = ((centered_x * 6.5) + request.time * 0.9).sin() * 0.5 + 0.5;
                    let ribbon = (((centered_x * 2.8) - (request.time * 0.3) + centered_y * 10.0)
                        .sin()
                        * 0.5
                        + 0.5)
                        .powf(3.0);
                    let shimmer =
                        (((centered_x + centered_y) * 14.0) + request.time * 1.7).cos() * 0.5 + 0.5;
                    let base = mix(
                        [bg_r, bg_g, bg_b],
                        [bg_r * 0.8 + 0.06, bg_g * 1.2 + 0.06, bg_b * 1.4 + 0.08],
                        (centered_y + 0.5).clamp(0.0, 1.0),
                    );
                    let glow = [
                        accent_r * (0.6 + 0.35 * sweep),
                        accent_g * (0.6 + 0.35 * ribbon),
                        accent_b * (0.45 + 0.55 * shimmer),
                    ];
                    mix(
                        base,
                        glow,
                        0.25 + ribbon * 0.7 + pointer_energy * (1.0 - (centered_x.abs() * 0.3)),
                    )
                }
                Preset::Plasma => {
                    let wave_a = ((u * 10.0) + request.time * 1.4 + pointer_x * 3.0).sin();
                    let wave_b = ((v * 13.0) - request.time * 1.2 + pointer_y * 3.0).cos();
                    let wave_c = (((u + v) * 9.0) + request.time * 0.7).sin();
                    let phase = ((wave_a + wave_b + wave_c) / 3.0) * 0.5 + 0.5;
                    let cool = mix(
                        request.palette.background.as_rgb(),
                        request.palette.accent.as_rgb(),
                        phase,
                    );
                    let warm = mix(
                        request.palette.accent_secondary.as_rgb(),
                        [1.0, 0.76, 0.30],
                        phase,
                    );
                    mix(cool, warm, phase + pointer_energy * 0.2)
                }
                Preset::Ripple => {
                    let radius = (centered_x * centered_x + centered_y * centered_y).sqrt();
                    let angle = centered_y.atan2(centered_x);
                    let rings = ((radius * 18.0) - request.time * 3.0 + pointer_energy * 8.0).sin()
                        * 0.5
                        + 0.5;
                    let spiral = (angle * 4.0 + request.time * 0.8).cos() * 0.5 + 0.5;
                    let depth = (1.0 - radius * 1.6).clamp(0.0, 1.0);
                    let water = mix(
                        request.palette.background.as_rgb(),
                        request.palette.accent.as_rgb(),
                        rings,
                    );
                    let accent = mix(
                        request.palette.accent.as_rgb(),
                        request.palette.accent_secondary.as_rgb(),
                        spiral,
                    );
                    mix(water, accent, depth * (0.5 + pointer_energy))
                }
            };

            target[(y * request.width + x) as usize] = pack_argb(saturate(rgb, request.saturation));
        }
    }
}

fn pointer_components(pointer: Option<PointerState>) -> (f32, f32, f32) {
    match pointer {
        Some(pointer) => (
            (pointer.x - 0.5).clamp(-0.5, 0.5),
            (pointer.y - 0.5).clamp(-0.5, 0.5),
            if pointer.buttons_down > 0 { 1.0 } else { 0.0 },
        ),
        None => (0.0, 0.0, 0.0),
    }
}

fn tint_and_pack(
    rgb: [f32; 3],
    palette: Palette,
    saturation_amount: f32,
    tint_strength: f32,
) -> u32 {
    let luma = rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722;
    let tinted = mix(
        rgb,
        mix(palette.background.as_rgb(), palette.accent.as_rgb(), luma),
        tint_strength.clamp(0.0, 1.0),
    );
    pack_argb(saturate(tinted, saturation_amount))
}

fn fill_background(target: &mut [u32], color: Color) {
    target.fill(pack_argb(color.as_rgb()));
}

fn sample_rgba(bytes: &[u8], width: u32, height: u32, u: f32, v: f32) -> [f32; 3] {
    let x = (u.clamp(0.0, 1.0) * (width.saturating_sub(1)) as f32).round() as usize;
    let y = (v.clamp(0.0, 1.0) * (height.saturating_sub(1)) as f32).round() as usize;
    let index = (y * width as usize + x) * 4;
    [
        bytes[index] as f32 / 255.0,
        bytes[index + 1] as f32 / 255.0,
        bytes[index + 2] as f32 / 255.0,
    ]
}

fn sample_bgra(frame: &VideoFrame, u: f32, v: f32) -> [f32; 3] {
    let x = (u.clamp(0.0, 1.0) * (frame.width.saturating_sub(1)) as f32).round() as usize;
    let y = (v.clamp(0.0, 1.0) * (frame.height.saturating_sub(1)) as f32).round() as usize;
    let index = y * frame.stride + x * 4;
    [
        frame.pixels[index + 2] as f32 / 255.0,
        frame.pixels[index + 1] as f32 / 255.0,
        frame.pixels[index] as f32 / 255.0,
    ]
}

fn extract_color_property(properties: &JsonValue, keys: &[&str]) -> Option<Color> {
    let object = properties.as_object()?;
    for (name, value) in object {
        let normalized = name.to_ascii_lowercase();
        if !keys.iter().any(|key| normalized.contains(key)) {
            continue;
        }
        if let Some(color) = parse_we_color_value(value) {
            return Some(color);
        }
    }
    None
}

fn resolve_we_project_selector(selector: &str) -> Result<PathBuf> {
    let selector_path = Path::new(selector);
    if selector_path.exists() {
        if selector_path.is_dir() {
            let project = selector_path.join("project.json");
            if project.is_file() {
                return Ok(project);
            }
            bail!(
                "Wallpaper Engine project directory {} does not contain project.json",
                selector_path.display()
            );
        }
        return Ok(selector_path.to_path_buf());
    }

    let workshop_root = default_we_workshop_root();
    let candidates = scan_we_projects(&workshop_root)?;
    if candidates.is_empty() {
        bail!(
            "no Wallpaper Engine Workshop projects found under {}",
            workshop_root.display()
        );
    }

    let trimmed = selector.trim();
    if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        if let Some(candidate) = candidates.iter().find(|candidate| candidate.workshop_id == trimmed) {
            return Ok(candidate.project_path.clone());
        }
        bail!(
            "no Workshop project with id {} found under {}",
            trimmed,
            workshop_root.display()
        );
    }

    let needle = trimmed.to_ascii_lowercase();
    let matches: Vec<&WeCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.search_text.contains(&needle))
        .collect();
    match matches.as_slice() {
        [candidate] => Ok(candidate.project_path.clone()),
        [] => bail!(
            "no Wallpaper Engine project title matching {:?} found under {}",
            selector,
            workshop_root.display()
        ),
        many => {
            let preview = many
                .iter()
                .take(8)
                .map(|candidate| {
                    format!(
                        "{} | {} | {}",
                        candidate.workshop_id,
                        candidate.title,
                        candidate.project_path.display()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            bail!(
                "multiple Wallpaper Engine projects matched {:?}. Use a workshop id or exact path.\n{}",
                selector,
                preview
            );
        }
    }
}

fn scan_we_projects(root: &Path) -> Result<Vec<WeCandidate>> {
    let app_dir = root.join("431960");
    if !app_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut candidates = Vec::new();
    for entry in fs::read_dir(&app_dir)
        .with_context(|| format!("failed to read {}", app_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let workshop_id = entry.file_name().to_string_lossy().to_string();
        let project_path = path.join("project.json");
        if !project_path.is_file() {
            continue;
        }

        let (title, search_text) = read_we_project_metadata(&project_path)
            .unwrap_or_else(|_| (workshop_id.clone(), workshop_id.to_ascii_lowercase()));
        candidates.push(WeCandidate {
            workshop_id,
            project_path,
            title,
            search_text,
        });
    }

    candidates.sort_by(|a, b| a.title.to_ascii_lowercase().cmp(&b.title.to_ascii_lowercase()));
    Ok(candidates)
}

fn read_we_project_metadata(path: &Path) -> Result<(String, String)> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let project: WeProject = serde_json::from_str(&text)
        .with_context(|| format!("invalid Wallpaper Engine project {}", path.display()))?;
    let title = project
        .title
        .filter(|title| !title.trim().is_empty())
        .or_else(|| project.file.clone())
        .unwrap_or_else(|| {
            path.parent()
                .and_then(|parent| parent.file_name())
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| "unknown".into())
        });
    let search_text = format!("{} {}", title, project.file.unwrap_or_default()).to_ascii_lowercase();
    Ok((title, search_text))
}

fn default_we_workshop_root() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local/share/Steam/steamapps/workshop/content")
}

fn parse_we_color_value(value: &JsonValue) -> Option<Color> {
    if let Some(text) = value.as_str() {
        return parse_we_color_text(text);
    }

    if let Some(array) = value.as_array()
        && array.len() >= 3
    {
        return parse_we_color_numbers(array);
    }

    let object = value.as_object()?;
    if let Some(inner) = object.get("value")
        && let Some(color) = parse_we_color_value(inner) {
            return Some(color);
        }
    if let Some(text) = object.get("value").and_then(|inner| inner.as_str())
        && let Some(color) = parse_we_color_text(text)
    {
        return Some(color);
    }
    if let Some(array) = object.get("value").and_then(|inner| inner.as_array())
        && let Some(color) = parse_we_color_numbers(array)
    {
        return Some(color);
    }
    None
}

fn parse_we_color_text(text: &str) -> Option<Color> {
    if let Ok(color) = Color::from_str(text) {
        return Some(color);
    }

    let components: Vec<f32> = text
        .split_whitespace()
        .filter_map(|part| part.parse::<f32>().ok())
        .collect();
    if components.len() >= 3 {
        return Some(normalize_color_components(
            components[0],
            components[1],
            components[2],
        ));
    }

    None
}

fn parse_we_color_numbers(values: &[JsonValue]) -> Option<Color> {
    let r = values.first()?.as_f64()? as f32;
    let g = values.get(1)?.as_f64()? as f32;
    let b = values.get(2)?.as_f64()? as f32;
    Some(normalize_color_components(r, g, b))
}

fn normalize_color_components(r: f32, g: f32, b: f32) -> Color {
    if r > 1.0 || g > 1.0 || b > 1.0 {
        Color::new(
            (r / 255.0).clamp(0.0, 1.0),
            (g / 255.0).clamp(0.0, 1.0),
            (b / 255.0).clamp(0.0, 1.0),
        )
    } else {
        Color::new(r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0))
    }
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn saturate(rgb: [f32; 3], amount: f32) -> [f32; 3] {
    let luma = rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722;
    [
        (luma + (rgb[0] - luma) * amount).clamp(0.0, 1.0),
        (luma + (rgb[1] - luma) * amount).clamp(0.0, 1.0),
        (luma + (rgb[2] - luma) * amount).clamp(0.0, 1.0),
    ]
}

fn pack_argb(rgb: [f32; 3]) -> u32 {
    let r = (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u32;
    0xff00_0000 | (r << 16) | (g << 8) | b
}

fn to_rgba(image: DynamicImage) -> RgbaImage {
    image.to_rgba8()
}

fn ensure_gstreamer() -> Result<()> {
    let result = GST_INIT.get_or_init(|| gst::init().map_err(|error| error.to_string()));
    match result {
        Ok(()) => Ok(()),
        Err(error) => Err(anyhow!("failed to initialize gstreamer: {error}")),
    }
}
